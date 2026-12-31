//! The activity lock: builds and tests share it, and a bench holds it alone.
//! A run of the tests also takes one of a set number of places, so that only
//! that many run at once, and holds its target directory alone. A record
//! beside the places says who held each, and for how long.

use crate::json::{self, Json, quoted};
use crate::{Problem, Verdict, guest, limit, refresh, testrun, workspace};
use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SendError, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Set to the lock directory on a command that runs under a hold, so a nested
/// `xtask` doesn't wait behind a pending bench for a lock its parent has.
const INHERITED: &str = "XTASK_ACTIVITY_HELD";
/// Set to the lock directory on a command that runs in a place, so a nested
/// `xtask` doesn't wait for a second one.
const PLACE_INHERITED: &str = "XTASK_PLACE_HELD";
/// How many runs of the tests share the machine at once. On 16 CPUs, gates
/// three at a time failed their tests in 13 of 18 runs, and two at a time in
/// none of 6.
const PLACES: usize = 2;
/// Replaces the number of places, so that a test needs few holders.
const PLACES_OVERRIDE: &str = "XTASK_PLACES";
/// Kept by the merge slot's holder while it waits for a place, which every
/// other run lets it have first.
const AHEAD: &str = "ahead.lock";
/// Kept by the nightly job, or the refresh's gate of `main`, while it waits for
/// a place, which the queue lets it have first.
const NIGHTLY: &str = "nightly-place.lock";
/// Kept shared by each merge from its wait for the merge slot to its end, and
/// through its turn. Other runs leave the last place free while it is kept,
/// so the proof under the slot has a place as soon as it asks.
const RESERVED: &str = "reserved.lock";
/// Kept by a bench while it waits, and passed through by each holder, as
/// `take_shared` says.
const TURNSTILE: &str = "turnstile.lock";
/// Kept by a merge while the xtask of `main` that it runs takes the slot
/// again, which every other merge lets it have first.
const TURN: &str = "turn.lock";
/// Where the waiters for the merge slot keep their numbers, as `Ticket` says.
const QUEUE: &str = "merge-queue";
/// Set to the lock directory on a merge that runs during a turn its parent
/// keeps, so that it takes the slot ahead, as the xtask of `main` does.
const TURN_INHERITED: &str = "XTASK_TURN_HELD";
/// How long a bench waits for a command that `give_way` watches, before the
/// command pauses for it. A bench phase takes about a minute, and merges come
/// about every 15 minutes, so a long command that stopped would rarely finish.
const GIVE_WAY_SECONDS: u64 = 300;
/// Replaces `GIVE_WAY_SECONDS`, so that a test needn't wait.
const GIVE_WAY_OVERRIDE: &str = "XTASK_GIVE_WAY_SECONDS";
/// How long a bench asks for the activity lock before it needs it, at most. A
/// proof asks as its journey starts, and the journey and the bench's builds
/// take about 2 minutes. So a journey that runs long holds up other runs for
/// no longer than this, and no command gives way to a bench that only asks,
/// because this is less than `GIVE_WAY_SECONDS`.
const ASK_SECONDS: u64 = 240;

/// Whom a run waits for a place behind, and whether it gives one up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rank {
    /// Behind everyone who came before it. It gives its place up to a merge.
    Queued,
    /// Ahead of the queue. The nightly job has one limit for the whole night,
    /// so it can't wait behind the queue, and keeps the place it gets. The
    /// refresh's gate of `main` has this rank too.
    Nightly,
    /// Ahead of all. The merge slot's holder keeps its place too.
    Slot,
}

impl Rank {
    /// What a run of this rank keeps while it waits for a place.
    fn turn(self) -> &'static str {
        match self {
            Rank::Queued => "places.lock",
            Rank::Nightly => NIGHTLY,
            Rank::Slot => AHEAD,
        }
    }

    /// The turns of the runs that get a place before one of this rank.
    fn behind(self) -> &'static [&'static str] {
        match self {
            Rank::Queued => &[AHEAD, NIGHTLY],
            Rank::Nightly => &[AHEAD],
            Rank::Slot => &[],
        }
    }
}

/// What a take waits for, when it can't have its lock at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    Target,
    Place,
    Activity,
}

/// Hears each wait of this process for its target directory, a place, or the
/// activity lock: what it
/// waits for as the wait starts, and `None` once the take has what it waited
/// for.
pub type Watcher = Box<dyn Fn(Option<Wait>) + Send + Sync>;

static WATCHER: OnceLock<Watcher> = OnceLock::new();

/// Lets this process hear its waits. Only the first watcher counts.
pub fn watch(watcher: Watcher) {
    let _ = WATCHER.set(watcher);
}

fn tell(wait: Option<Wait>) {
    if let Some(watcher) = WATCHER.get() {
        watcher(wait);
    }
}

/// A wait that started, which ends as this drops.
struct Waiting;

impl Waiting {
    /// Starts a wait for `what`, unless the take already waits.
    fn start(waiting: &mut Option<Waiting>, what: Wait) {
        if waiting.is_none() {
            tell(Some(what));
            *waiting = Some(Waiting);
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        tell(None);
    }
}

/// Locks `file`, shared or alone, if the lock is free, and says whether it
/// did.
fn try_take(file: &File, shared: bool) -> io::Result<bool> {
    let tried = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    match tried {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Locks `file`, shared or alone, and starts a wait for `what` if it has to.
fn take(file: &File, shared: bool, what: Wait, waiting: &mut Option<Waiting>) -> io::Result<()> {
    if try_take(file, shared)? {
        return Ok(());
    }
    Waiting::start(waiting, what);
    if shared {
        file.lock_shared()
    } else {
        file.lock()
    }
}

/// `take`, which gives up with `None` at `until`. `flock` has no time limit,
/// so this waits in a thread. One that gets the lock later finds nobody to
/// hand it to, and lets it go at once, as `Unlocking` says.
fn take_by(
    file: File,
    shared: bool,
    what: Wait,
    waiting: &mut Option<Waiting>,
    until: Option<Instant>,
) -> io::Result<Option<File>> {
    if until.is_none() {
        take(&file, shared, what, waiting)?;
        return Ok(Some(file));
    }
    if try_take(&file, shared)? {
        return Ok(Some(file));
    }
    Waiting::start(waiting, what);
    let (taken, first) = sync_channel(0);
    thread::spawn(move || {
        let locked = if shared {
            file.lock_shared()
        } else {
            file.lock()
        };
        if let Err(SendError(Ok(file))) = taken.send(locked.map(|()| file)) {
            drop(Unlocking(file));
        }
    });
    receive_by(&first, until)
        .map_err(io::Error::other)?
        .transpose()
}

/// What `first` receives, or `None` at `until`.
fn receive_by<T>(
    first: &Receiver<T>,
    until: Option<Instant>,
) -> Result<Option<T>, RecvTimeoutError> {
    let Some(until) = until else {
        return first.recv().map(Some).map_err(RecvTimeoutError::from);
    };
    match first.recv_timeout(until.saturating_duration_since(Instant::now())) {
        Err(RecvTimeoutError::Timeout) => Ok(None),
        received => received.map(Some),
    }
}

/// How this process holds one of the locks: not at all, through a parent that
/// passed it down, or by a file of its own. The kernel drops a lock when its
/// file closes, including when the process is killed.
enum Held {
    No,
    Inherited,
    Own(File),
}

impl Held {
    fn any(&self) -> bool {
        !matches!(self, Held::No)
    }
}

pub struct Hold {
    directory: PathBuf,
    /// The target directory, which a place of this process's own comes with.
    target: Option<File>,
    /// The record's take of a place of this process's own. It drops before
    /// the place, so the record has the release before the place frees.
    taken: Option<Recorded>,
    place: Held,
    /// The place of this process's own is the last, which a merge reserves.
    last: bool,
    /// The activity lock, shared for a build or a run of the tests, and held
    /// alone by a bench. A file of this process's own stays the same while
    /// the lock is let go and taken back, so that a child given the file as
    /// its input, and `give_way`, keep the same lock.
    activity: Held,
    /// Kept while this process lets go of the activity lock and takes it
    /// back, so that `between` and `give_way` don't both do it at once.
    letting_go: Arc<Mutex<()>>,
    /// A bench's turnstile.
    turnstile: Option<Unlocking>,
    /// A merge's reservation of the last place, as `RESERVED` says.
    reservation: Option<Reservation>,
    /// A slot.
    files: Vec<File>,
    rank: Rank,
}

impl Hold {
    fn new(directory: &Path) -> Hold {
        Hold {
            directory: directory.to_path_buf(),
            target: None,
            taken: None,
            place: Held::No,
            last: false,
            activity: Held::No,
            letting_go: Arc::default(),
            turnstile: None,
            reservation: None,
            files: Vec::new(),
            rank: Rank::Queued,
        }
    }

    /// Lets a child process, and any `xtask` it starts, share this hold.
    pub fn pass_to(&self, command: &mut Command) {
        if self.activity.any() {
            command.env(INHERITED, &self.directory);
        }
        if self.place.any() {
            command.env(PLACE_INHERITED, &self.directory);
        }
    }

    /// Lets a merge that `command` runs have this turn, which the caller
    /// keeps until that merge ends.
    pub fn pass_turn_to(&self, command: &mut Command) {
        command.env(TURN_INHERITED, &self.directory);
    }

    pub fn has_place(&self) -> bool {
        self.place.any()
    }

    /// Adds a shared hold of the activity lock to a place. A place comes
    /// first, so a holder never waits for a place while a bench waits for it.
    pub fn share(mut self) -> Result<Hold, Problem> {
        self.activity = shared_activity(&self.directory)?;
        Ok(self)
    }

    /// Lets go of the activity lock, and keeps the place.
    pub fn keep_place(mut self) -> Hold {
        self.activity = Held::No;
        self
    }

    /// Between two parts of a run, such as two packages' tests, lets others
    /// go first. When the merge slot's holder waits for a place, it gets this
    /// one, and while a merge reserves the last place, a run that holds it
    /// lets it go. When a bench waits for the activity lock, it gets that.
    /// Then this takes back what it let go, in the usual order. The nightly
    /// job keeps its place, and lets only the activity lock go. Only a place
    /// of this process's own lets anything go, so the merge slot's holder,
    /// and a run whose parent passed its place down, go on. While `give_way`
    /// pauses for a bench, this waits for the pause to end.
    pub fn between(&mut self) -> Result<(), Problem> {
        let letting_go = Arc::clone(&self.letting_go);
        let _letting_go = letting_go.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(waiting) = self.waiting()? else {
            return Ok(());
        };
        if let Held::Own(activity) = &self.activity {
            activity.unlock().map_err(failed)?;
        }
        if waiting == Wait::Place {
            // The take drops with the closure, and the record has its release.
            let who = self.taken.take().map(|taken| taken.who.clone());
            self.place = Held::No;
            self.take_own(who.unwrap_or_default(), now(), None)?;
        }
        if let Held::Own(activity) = &self.activity {
            share(&self.directory, activity)?;
        }
        Ok(())
    }

    /// Watches for a bench that waits for the activity lock, until what this
    /// returns drops. Once one has waited `GIVE_WAY_SECONDS`, this holds every
    /// process that this one started still, lets go of the lock until the
    /// bench ends, and then lets them go on, and says each on stderr. Only a
    /// hold of this process's own gives way, and only on Linux, where a bench
    /// runs.
    pub fn give_way(&self) -> Result<GivingWay, Problem> {
        let seconds = limit::seconds(GIVE_WAY_OVERRIDE, GIVE_WAY_SECONDS)?;
        let (stop, stopped) = channel();
        let activity = match &self.activity {
            Held::Own(file) if cfg!(target_os = "linux") => file
                .try_clone()
                .map_err(|e| Problem(format!("couldn't share the lock: {e}")))?,
            _ => return Ok(GivingWay { stop, thread: None }),
        };
        let directory = self.directory.clone();
        let letting_go = Arc::clone(&self.letting_go);
        let thread = thread::spawn(move || {
            let mut since = None;
            while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(Duration::from_secs(1))
            {
                let Ok(_letting_go) = letting_go.try_lock() else {
                    since = None;
                    continue;
                };
                let waited = match bench_waits(&directory) {
                    Ok(true) => since.get_or_insert_with(Instant::now).elapsed(),
                    Ok(false) => {
                        since = None;
                        continue;
                    }
                    Err(Problem(message)) => {
                        eprintln!("note: stops giving way to a bench: {message}");
                        return;
                    }
                };
                if waited < Duration::from_secs(seconds) {
                    continue;
                }
                since = None;
                if let Err(Problem(message)) = pause_for_the_bench(&directory, &activity, waited) {
                    eprintln!("note: stops giving way to a bench: {message}");
                    return;
                }
            }
        });
        Ok(GivingWay {
            stop,
            thread: Some(thread),
        })
    }

    /// Takes a place of this process's own, which `who` asked for at
    /// `asked`, and records the take. Says whether it got one by `until`.
    fn take_own(&mut self, who: Who, asked: u64, until: Option<Instant>) -> Result<bool, Problem> {
        let count = places()?;
        let Some((place, at)) = take_place(&self.directory, count, self.rank, until)? else {
            return Ok(false);
        };
        self.taken = Some(Recorded::take(&self.directory, who, Some(at), asked));
        (self.place, self.last) = (Held::Own(place), count > 1 && at == count - 1);
        Ok(true)
    }

    /// Whether `between` would let something go now, or wait for a pause
    /// that `give_way` keeps.
    pub fn waits(&self) -> Result<bool, Problem> {
        Ok(self.letting_go.try_lock().is_err() || self.waiting()?.is_some())
    }

    /// What waiting work wants of this hold: the place, for the merge slot's
    /// holder or for a merge that reserves it, or the activity lock, for a
    /// bench.
    fn waiting(&self) -> Result<Option<Wait>, Problem> {
        if self.rank == Rank::Slot || !matches!(self.place, Held::Own(_)) {
            return Ok(None);
        }
        if self.rank == Rank::Queued
            && (kept(&self.directory, AHEAD)? || self.last && reserved(&self.directory)?)
        {
            return Ok(Some(Wait::Place));
        }
        if self.activity.any() && bench_waits(&self.directory)? {
            return Ok(Some(Wait::Activity));
        }
        Ok(None)
    }

    /// For a child that must keep this hold until it exits, even if this
    /// process dies first. The kernel ties a lock to the open file, which a
    /// child's stdin shares. A hold inherited from a parent has no file, and
    /// the parent keeps it.
    pub fn as_stdin(&self) -> Result<Stdio, Problem> {
        let file = match &self.activity {
            Held::Own(file) => file,
            _ => match self.files.first() {
                Some(file) => file,
                None => return Ok(Stdio::null()),
            },
        };
        let file = file
            .try_clone()
            .map_err(|e| Problem(format!("couldn't share the lock: {e}")))?;
        Ok(Stdio::from(file))
    }
}

pub fn shared(root: &Path) -> Result<Hold, Problem> {
    let directory = directory(root)?;
    let mut hold = Hold::new(&directory);
    hold.activity = shared_activity(&directory)?;
    Ok(hold)
}

/// Watches for a bench for `Hold::give_way` until it drops.
pub struct GivingWay {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for GivingWay {
    /// Waits for a pause to end first.
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Holds this process's children still, and lets go of `activity`, until the
/// bench that has `waited` ends. A child can end during the pause, as one that
/// is killed does, and this process can start another, so the pause holds
/// still what starts until the lock is back.
#[cfg(target_os = "linux")]
fn pause_for_the_bench(directory: &Path, activity: &File, waited: Duration) -> Result<(), Problem> {
    let mut paused = limit::Paused::start()?;
    eprintln!(
        "note: pauses the command, because a bench has waited {} for the activity lock. It goes on once the bench ends",
        refresh::took(waited)
    );
    let started = Instant::now();
    let (directory, retaking) = (
        directory.to_path_buf(),
        activity.try_clone().map_err(failed)?,
    );
    activity.unlock().map_err(failed)?;
    let (taken, retaken) = channel();
    thread::spawn(move || {
        let _ = taken.send(share(&directory, &retaking));
    });
    // A pause that can't hold still what starts still lasts until the lock is
    // back, so that nothing it held goes on while the bench measures.
    let mut holding = Ok(());
    let shared = loop {
        match retaken.recv_timeout(Duration::from_millis(100)) {
            Ok(shared) => break shared,
            Err(RecvTimeoutError::Timeout) if holding.is_ok() => holding = paused.hold_new(),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                break Err(Problem("couldn't take the activity lock back".to_string()));
            }
        }
    };
    drop(paused);
    shared.and(holding)?;
    eprintln!(
        "note: the command goes on, after a pause of {}. A time limit inside it may have run out during the pause",
        refresh::took(started.elapsed())
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn pause_for_the_bench(_: &Path, _: &File, _: Duration) -> Result<(), Problem> {
    Ok(())
}

fn shared_activity(directory: &Path) -> Result<Held, Problem> {
    if inherited(INHERITED, directory) {
        return Ok(Held::Inherited);
    }
    Ok(Held::Own(take_shared(directory)?))
}

/// For a run of the tests: a place, and then a shared hold.
pub fn testing(root: &Path) -> Result<Hold, Problem> {
    place(root, None)?.share()
}

/// `testing` for the nightly job, which waits for its place ahead of the queue,
/// and for `seconds` at most. `None` says that no place was free by then.
pub fn nightly(root: &Path, seconds: u64) -> Result<Option<Hold>, Problem> {
    let until = Instant::now() + Duration::from_secs(seconds);
    place_of(root, Rank::Nightly, Some(until))?
        .map(Hold::share)
        .transpose()
}

/// `testing` for the refresh's gate of `main`, which waits for its place ahead
/// of the queue, because the refresh merges nothing until that gate ends.
pub fn proving_main(root: &Path) -> Result<Hold, Problem> {
    wait_for_place(root, Rank::Nightly)?.share()
}

/// One of the places, which a caller then shares with `Hold::share`. A merge
/// waits for its place apart from the rest, so that the wait doesn't count
/// against its timeout. The holder of the merge slot, which it passes as
/// `slot`, gets its place ahead of every run that waits for one, and keeps
/// it to the end, because every merge waits for a proof under the slot. It
/// tries the last place first, which every merge reserves from its wait for
/// the slot, so it rarely waits.
///
/// The place comes with the target directory, held alone and taken first, so
/// a run never holds a place while it waits for the directory. A nested run
/// that inherits its parent's place inherits the directory too, and the
/// record has only the parent's take.
pub fn place(root: &Path, slot: Option<&Hold>) -> Result<Hold, Problem> {
    wait_for_place(root, slot.map_or(Rank::Queued, |_| Rank::Slot))
}

/// `place_of`, however long the wait takes.
fn wait_for_place(root: &Path, rank: Rank) -> Result<Hold, Problem> {
    place_of(root, rank, None)?
        .ok_or_else(|| Problem("couldn't take a place: the wait ended".to_string()))
}

/// `place` for a run of this rank, or `None` when it has none by `until`.
fn place_of(root: &Path, rank: Rank, until: Option<Instant>) -> Result<Option<Hold>, Problem> {
    let directory = directory(root)?;
    let mut hold = Hold::new(&directory);
    hold.rank = rank;
    if inherited(PLACE_INHERITED, &directory) {
        hold.place = Held::Inherited;
        return Ok(Some(hold));
    }
    if inherited(INHERITED, &directory) {
        return Err(Problem(
            "the tests can't wait for a place under a hold without one, because a pending bench would wait for them".to_string(),
        ));
    }
    let who = Who::of(root);
    let asked = now();
    hold.target = take_target(root, until)?;
    let taken = hold.target.is_some() && hold.take_own(who, asked, until)?;
    Ok(taken.then_some(hold))
}

/// Most tests keep their fixtures at a fixed path in `CARGO_TARGET_TMPDIR`,
/// and delete it before they start, so a second run with the same target
/// directory would delete what the first uses. Gives up with `None` at `until`.
fn take_target(root: &Path, until: Option<Instant>) -> Result<Option<File>, Problem> {
    let target = target(root);
    fs::create_dir_all(&target)
        .map_err(|e| Problem(format!("couldn't create {}: {e}", target.display())))?;
    let file = open(&target, "tests.lock")?;
    take_by(file, false, Wait::Target, &mut None, until)
        .map_err(|e| Problem(format!("couldn't take {}: {e}", target.display())))
}

/// The target directory that the tests in `root` build into. A relative
/// `CARGO_TARGET_DIR` is taken from `root`, where the tests run.
pub fn target(root: &Path) -> PathBuf {
    env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), |target| root.join(target))
}

pub fn places() -> Result<usize, Problem> {
    count(PLACES_OVERRIDE, PLACES)
}

/// A number above 0: `variable` if it is set, or else `default`.
pub fn count(variable: &str, default: usize) -> Result<usize, Problem> {
    let Some(value) = env::var_os(variable) else {
        return Ok(default);
    };
    value
        .to_str()
        .and_then(|text| text.parse().ok())
        .filter(|&count| count > 0)
        .ok_or_else(|| Problem(format!("{variable} must be a number above 0")))
}

fn inherited(name: &str, directory: &Path) -> bool {
    env::var_os(name).is_some_and(|held| Path::new(&held) == directory)
}

/// A bench's way to the activity lock: a shared hold for its builds, and then
/// the lock alone, for it to measure.
pub struct Bench {
    directory: PathBuf,
    /// Kept from the builds until the bench ends.
    turnstile: Option<Unlocking>,
    /// Keeps the turnstile from `ask` until the builds, for a while at most.
    asking: Option<Asking>,
}

/// A thread that keeps the turnstile until the bench takes it back, or lets
/// it go once the limit has passed. A bench that drops lets it go at once.
struct Asking {
    taking: Sender<()>,
    thread: JoinHandle<Option<Unlocking>>,
}

/// A bench can't run under `cargo xtask run`, because it would wait for its
/// own parent.
pub fn bench(root: &Path) -> Result<Bench, Problem> {
    let directory = directory(root)?;
    if inherited(INHERITED, &directory) {
        return Err(Problem(
            "a bench can't run under `cargo xtask run`, because it would wait for its own parent"
                .to_string(),
        ));
    }
    Ok(Bench {
        directory,
        turnstile: None,
        asking: None,
    })
}

impl Bench {
    /// Asks the runs that share the activity lock to let it go from now on,
    /// before the bench needs it, by keeping the turnstile as a pending bench
    /// does, for `ASK_SECONDS` at most. This process's own holds go on, and
    /// this never waits: while anything else keeps the turnstile, such as
    /// another bench that has asked already, this asks nothing.
    pub fn ask(&mut self) -> Result<(), Problem> {
        self.ask_for(Duration::from_secs(ASK_SECONDS))
    }

    fn ask_for(&mut self, limit: Duration) -> Result<(), Problem> {
        let turnstile = Unlocking(open(&self.directory, TURNSTILE)?);
        if !try_take(&turnstile.0, false).map_err(failed)? {
            return Ok(());
        }
        let (taking, taken) = channel();
        let thread = thread::spawn(move || match taken.recv_timeout(limit) {
            Err(RecvTimeoutError::Timeout) => None,
            Ok(()) | Err(RecvTimeoutError::Disconnected) => Some(turnstile),
        });
        self.asking = Some(Asking { taking, thread });
        Ok(())
    }

    /// Takes the turnstile back from an ask, unless its limit has passed.
    fn take_back(&mut self) {
        if let Some(asking) = self.asking.take() {
            let _ = asking.taking.send(());
            self.turnstile = asking.thread.join().ok().flatten();
        }
    }

    /// A shared hold for the bench's builds. A bench that still asks keeps the
    /// turnstile, so its builds don't pass through it.
    pub fn builds(&mut self) -> Result<Hold, Problem> {
        self.take_back();
        let mut hold = Hold::new(&self.directory);
        hold.activity = match self.turnstile {
            Some(_) => {
                let activity = open(&self.directory, "activity.lock")?;
                take(&activity, true, Wait::Activity, &mut None).map_err(failed)?;
                Held::Own(activity)
            }
            None => shared_activity(&self.directory)?,
        };
        Ok(hold)
    }

    /// Holds the lock alone, for the bench to measure, once every holder has
    /// let it go.
    pub fn measuring(mut self) -> Result<Hold, Problem> {
        self.take_back();
        take_exclusive(&self.directory, self.turnstile.take())
    }
}

impl Drop for Bench {
    /// Lets the turnstile go before this returns, as a proof that stops does.
    fn drop(&mut self) {
        self.take_back();
    }
}

/// Whether a bench waits for holders that share the activity lock: something
/// keeps the turnstile, and the lock is held, but only shared. So a process
/// that is only told a bench waits can see for itself that it does. A bench
/// that holds the lock, or waits behind another bench, doesn't count. Each
/// try lets go at once. `directory` is the lock directory.
pub fn bench_waits(directory: &Path) -> Result<bool, Problem> {
    let free = |file: &File, shared: bool| free(file, shared).map_err(failed);
    if free(&open(directory, TURNSTILE)?, false)? {
        return Ok(false);
    }
    let activity = open(directory, "activity.lock")?;
    Ok(!free(&activity, false)? && free(&activity, true)?)
}

/// Held while a claim reads and writes GitHub, so that two claims on this
/// machine can't interleave. Rules on the comments cover anything else. Says
/// on stderr when it has to wait.
pub fn claim_slot(root: &Path) -> Result<Hold, Problem> {
    slot(&directory(root)?, "claim.lock", || {
        eprintln!(
            "note: waiting for the claim slot, which another claim or status on this machine holds"
        );
    })
}

/// Held for a whole merge, so that only one runs at a time and each is tested
/// on top of the last. `waiting` runs before a wait, if another run holds it,
/// or waits for it first. Those that wait get it in the order they came, as
/// `Ticket` says, and the ticket says what `waiter` says. While a merge keeps
/// its turn, another that gets the slot lets it go, and waits for the turn to
/// end, and keeps its place in the queue. The merge whose turn it is passes no
/// `waiter`, and skips the queue. A merge reserves the last place from before
/// it waits, as `RESERVED` says.
pub fn merge_slot(
    root: &Path,
    waiter: Option<&Waiter>,
    waiting: impl FnOnce(),
) -> Result<Hold, Problem> {
    let directory = directory(root)?;
    let reserving = reserve(root, &directory)?;
    let mut waiting = Some(waiting);
    let mut wait = || waiting.take().map_or((), |waiting| waiting());
    // Given back once this holds the slot, so the next in the queue waits on
    // the slot itself.
    let ahead = waiter.is_none();
    let _ticket = match waiter {
        Some(waiter) => Some(Ticket::take(&directory, waiter, &mut wait)?),
        None => None,
    };
    loop {
        let mut slot = slot(&directory, "merge.lock", &mut wait)?;
        if ahead || !kept(&directory, TURN)? {
            slot.reservation = Some(reserving);
            return Ok(slot);
        }
        drop(slot);
        wait();
        open(&directory, TURN)?
            .lock_shared()
            .map_err(|e| Problem(format!("couldn't wait for {TURN}: {e}")))?;
    }
}

/// What a waiter's ticket says of it: the command it runs, its PR, and the
/// thread it passed with `--thread`, if any. So the merge that holds the slot
/// can read who waits, in order, as a batch does.
#[derive(Debug, PartialEq)]
pub struct Waiter {
    pub command: String,
    pub pr: u64,
    pub thread: Option<String>,
}

impl Waiter {
    /// A line for each field, and an empty one for no thread.
    fn written(&self) -> String {
        let thread = self.thread.as_deref().unwrap_or_default();
        format!("{}\n{}\n{thread}\n", self.command, self.pr)
    }

    fn read(text: &str) -> Option<Waiter> {
        let mut lines = text.lines();
        let command = lines.next()?.to_string();
        let pr = lines.next()?.parse().ok()?;
        let thread = lines.next().filter(|thread| !thread.is_empty());
        Some(Waiter {
            command,
            pr,
            thread: thread.map(str::to_string),
        })
    }
}

/// Who waits for the merge slot, in the order they came, by what their
/// tickets say. A ticket that says nothing that reads, as an older xtask's,
/// is left out.
pub fn waiters(root: &Path) -> Result<Vec<Waiter>, Problem> {
    let directory = directory(root)?;
    let couldnt = |e: io::Error| Problem(format!("couldn't read the queue for the slot: {e}"));
    let queue = directory.join(QUEUE);
    fs::create_dir_all(&queue).map_err(couldnt)?;
    // So that each ticket is whole.
    let numbering = open(&directory, NUMBERING)?;
    numbering.lock().map_err(couldnt)?;
    let mut waiters = Vec::new();
    for number in numbers(&queue)? {
        let name = ticket(number);
        if !kept(&queue, &name)? {
            continue;
        }
        // Gone as it was read, when its waiter took the slot.
        if let Ok(text) = fs::read_to_string(queue.join(&name)) {
            waiters.extend(Waiter::read(&text));
        }
    }
    Ok(waiters)
}

/// Held while a waiter takes a number and writes its ticket, and while
/// `waiters` reads the tickets.
const NUMBERING: &str = "merge-queue.lock";

/// A place in the queue for the merge slot: a numbered file in `QUEUE`,
/// which its waiter keeps locked, and which says what its `Waiter` says. A
/// waiter takes the number after the highest, and waits until no lower number
/// is kept. `flock` wakes waiters in no set order, so only the first in the
/// queue waits on the slot itself. The kernel frees a killed waiter's lock, so
/// it holds no one up, and the next to take a number removes its file.
struct Ticket {
    path: PathBuf,
    _file: File,
}

impl Ticket {
    fn take(directory: &Path, waiter: &Waiter, wait: &mut impl FnMut()) -> Result<Ticket, Problem> {
        let couldnt = |e: io::Error| Problem(format!("couldn't join the queue for the slot: {e}"));
        let queue = directory.join(QUEUE);
        fs::create_dir_all(&queue).map_err(couldnt)?;
        // So that no other waiter takes the same number, or removes a new
        // file before its waiter locks it.
        let numbering = open(directory, NUMBERING)?;
        numbering.lock().map_err(couldnt)?;
        let existing = numbers(&queue)?;
        for &number in &existing {
            if !kept(&queue, &ticket(number))? {
                let _ = fs::remove_file(queue.join(ticket(number)));
            }
        }
        let number = existing.last().map_or(0, |last| last + 1);
        let path = queue.join(ticket(number));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .map_err(couldnt)?;
        file.write_all(waiter.written().as_bytes())
            .map_err(couldnt)?;
        file.lock().map_err(couldnt)?;
        drop(numbering);
        let taken = Ticket { path, _file: file };
        loop {
            let mut before = None;
            for earlier in numbers(&queue)?.into_iter().take_while(|&n| n < number) {
                if kept(&queue, &ticket(earlier))? {
                    before = Some(earlier);
                }
            }
            let Some(before) = before else {
                return Ok(taken);
            };
            wait();
            match File::open(queue.join(ticket(before))) {
                Ok(file) => file.lock_shared().map_err(couldnt)?,
                // Gone as it was read, when its waiter took the slot.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(couldnt(e)),
            }
        }
    }
}

impl Drop for Ticket {
    /// Removed while it is still locked, so nobody takes it for a dead one.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn ticket(number: u64) -> String {
    format!("{number}.lock")
}

/// The numbers in the queue, lowest first.
fn numbers(queue: &Path) -> Result<Vec<u64>, Problem> {
    let entries = fs::read_dir(queue)
        .map_err(|e| Problem(format!("couldn't read {}: {e}", queue.display())))?;
    let mut numbers: Vec<u64> = entries
        .filter_map(|entry| {
            let name = entry.ok()?.file_name();
            name.to_str()?.strip_suffix(".lock")?.parse().ok()
        })
        .collect();
    numbers.sort_unstable();
    Ok(numbers)
}

/// Kept by a merge from the slot to its proof, while the xtask of `main` that
/// it runs takes the slot again, so that no other merge takes it in between.
/// The merge holds the slot while it takes this, and no merge waits for this
/// while it holds the slot. A refresh keeps it from a PR's proof to its squash.
/// The turn reserves the last place too, while no merge holds the slot.
pub fn merge_turn(root: &Path) -> Result<Hold, Problem> {
    let directory = directory(root)?;
    let mut turn = slot(&directory, TURN, || {})?;
    turn.reservation = Some(reserve(root, &directory)?);
    Ok(turn)
}

/// A merge's reservation of the last place, which the record has as a hold
/// of that place.
struct Reservation {
    /// Drops first, so the record has the release before the lock frees.
    _taken: Recorded,
    _file: Unlocking,
}

/// Reserves the last place until what it returns drops, as `RESERVED` says.
fn reserve(root: &Path, directory: &Path) -> Result<Reservation, Problem> {
    let who = Who::of(root);
    let asked = now();
    let file = open(directory, RESERVED)?;
    file.lock_shared().map_err(|e| couldnt_take(RESERVED, e))?;
    Ok(Reservation {
        _taken: Recorded::take(directory, who, None, asked),
        _file: Unlocking(file),
    })
}

/// Whether a merge reserves the last place. To tell, this takes the lock alone
/// for a moment, and a merge that reserves the place in that moment waits.
fn reserved(directory: &Path) -> Result<bool, Problem> {
    free(&open(directory, RESERVED)?, false)
        .map(|free| !free)
        .map_err(|e| couldnt_take(RESERVED, e))
}

/// Whether this merge runs in a turn that its parent keeps.
pub fn has_turn(root: &Path) -> Result<bool, Problem> {
    Ok(inherited(TURN_INHERITED, &directory(root)?))
}

/// Keeps a turn that this process was passed from what `command` runs, which
/// has no turn of its own.
pub fn keep_turn_from(command: &mut Command) {
    command.env_remove(TURN_INHERITED);
}

/// Held for a whole refresh, so that one that starts while another runs
/// proves nothing. `None` if another run holds it.
pub fn refresh_slot(root: &Path) -> Result<Option<Hold>, Problem> {
    Ok(try_slot(&directory(root)?, "refresh.lock")?.ok())
}

/// Held for a whole response to a failing gate, so that two can't share the
/// tree its bisect checks commits out in, or file the same issue.
pub fn response_slot(root: &Path) -> Result<Hold, Problem> {
    slot(&directory(root)?, "nightly.lock", || {})
}

fn slot(directory: &Path, name: &str, waiting: impl FnOnce()) -> Result<Hold, Problem> {
    match try_slot(directory, name)? {
        Ok(hold) => Ok(hold),
        Err(file) => {
            waiting();
            file.lock().map_err(|e| couldnt_take(name, e))?;
            Ok(holding(directory, file))
        }
    }
}

/// The lock on `name` if it is free, or else its file, to wait on.
fn try_slot(directory: &Path, name: &str) -> Result<Result<Hold, File>, Problem> {
    let file = open(directory, name)?;
    if try_take(&file, false).map_err(|e| couldnt_take(name, e))? {
        Ok(Ok(holding(directory, file)))
    } else {
        Ok(Err(file))
    }
}

fn holding(directory: &Path, file: File) -> Hold {
    let mut hold = Hold::new(directory);
    hold.files.push(file);
    hold
}

fn couldnt_take(name: &str, error: io::Error) -> Problem {
    Problem(format!("couldn't take {name}: {error}"))
}

/// Looks at the command before it waits, so a command that can't run ends at
/// once, however long the wait would be. On Linux, nothing that the command
/// starts can gain privileges, as with `sudo`, because a command meant for a
/// sandbox can run here. The gate's tests start without this, because some
/// check that `ap` sets the same flag itself.
pub fn run(command: &[&str]) -> Result<Verdict, Problem> {
    let (program, arguments) = command
        .split_first()
        .ok_or_else(|| Problem("`run` needs a command to run".to_string()))?;
    let path = find(program)
        .ok_or_else(|| Problem(format!("couldn't run `{program}`: no such executable")))?;
    if let Some(interpreter) = missing_interpreter(&path) {
        return Err(Problem(format!(
            "couldn't run `{program}`: no such interpreter `{interpreter}`"
        )));
    }
    let root = workspace::root()?;
    let hold = testing_heard(&root)?;
    let mut child = if cfg!(target_os = "linux") {
        let unprivileged = [&["--no-new-privs", "--"], command].concat();
        limit::scope("setpriv", &unprivileged, None)?
    } else {
        limit::scope(program, arguments, None)?
    };
    hold.pass_to(&mut child);
    testrun::scratch_home(&root, &mut child)?;
    let _giving_way = hold.give_way()?;
    if cfg!(target_os = "macos") && guest::is_built_by(&root, command)? {
        let Some(guest) = guest::build(&root, command)? else {
            return Ok(Verdict::Fail);
        };
        child.env(guest::VARIABLE, guest);
    }
    let status = child
        .status()
        .map_err(|e| limit::couldnt_start(&child, e))?;
    Ok(if status.success() {
        Verdict::Pass
    } else {
        Verdict::Fail
    })
}

/// `testing`, which says on stderr what it waits for as each wait starts, and
/// how long it waited once it has its hold. So a wait doesn't look like a slow
/// build.
fn testing_heard(root: &Path) -> Result<Hold, Problem> {
    let started = Instant::now();
    let waited = Arc::new(AtomicBool::new(false));
    let heard = Arc::clone(&waited);
    // A pause for a bench says why it waits itself.
    let has_hold = Arc::new(AtomicBool::new(false));
    let held = Arc::clone(&has_hold);
    watch(Box::new(move |wait| {
        if held.load(Ordering::Relaxed) {
            return;
        }
        let what = match wait {
            Some(Wait::Target) => "the target directory, because another run of the tests uses it",
            Some(Wait::Place) => "a place, because other runs hold every one",
            Some(Wait::Activity) => "the activity lock, because a bench holds it or waits for it",
            None => return,
        };
        heard.store(true, Ordering::Relaxed);
        eprintln!("note: waiting for {what}");
    }));
    let hold = testing(root)?;
    has_hold.store(true, Ordering::Relaxed);
    if waited.load(Ordering::Relaxed) {
        eprintln!(
            "note: waited {}, and starts the command",
            refresh::took(started.elapsed())
        );
    }
    Ok(hold)
}

/// `systemd-run` exits 1 for a program it can't start, which would look like a
/// failed check. A name without a slash is looked up on `PATH`, as `exec` does.
fn find(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let path = PathBuf::from(program);
        return is_executable(&path).then_some(path);
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|directory| directory.join(program))
        .find(|path| is_executable(path))
}

/// The interpreter a script's `#!` line names, if it can't be run. The kernel
/// reads the first 256 bytes, and takes the first word as a path, with no
/// `PATH` lookup. A word cut off by that limit doesn't run as a script at all,
/// so it is left to `exec`.
fn missing_interpreter(script: &Path) -> Option<String> {
    const LIMIT: usize = 256;
    let mut start = Vec::with_capacity(LIMIT);
    File::open(script)
        .and_then(|f| f.take(LIMIT as u64).read_to_end(&mut start))
        .ok()?;
    let line = start.strip_prefix(b"#!")?;
    let blank = |b: &u8| matches!(b, b' ' | b'\t');
    let begin = line.iter().position(|b| !blank(b))?;
    let word = &line[begin..];
    let length = word.iter().position(|b| blank(b) || matches!(b, b'\n' | 0));
    if length.is_none() && start.len() == LIMIT {
        return None;
    }
    let word = &word[..length.unwrap_or(word.len())];
    let path = Path::new(OsStr::from_bytes(word));
    (!word.is_empty() && !is_executable(path)).then(|| path.display().to_string())
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Every holder passes through the turnstile, which a pending bench keeps, so
/// a bench isn't starved by a stream of new holders.
fn take_shared(directory: &Path) -> Result<File, Problem> {
    let activity = open(directory, "activity.lock")?;
    share(directory, &activity)?;
    Ok(activity)
}

/// Shares the activity lock through `activity`, its file.
fn share(directory: &Path, activity: &File) -> Result<(), Problem> {
    let mut waiting = None;
    let turnstile = Unlocking(open(directory, TURNSTILE)?);
    take(&turnstile.0, false, Wait::Activity, &mut waiting).map_err(failed)?;
    take(activity, true, Wait::Activity, &mut waiting).map_err(failed)
}

/// Takes the turnstile, unless the caller keeps it already, and then the
/// activity lock alone.
fn take_exclusive(directory: &Path, kept: Option<Unlocking>) -> Result<Hold, Problem> {
    let mut waiting = None;
    let turnstile = match kept {
        Some(turnstile) => turnstile,
        None => {
            let turnstile = Unlocking(open(directory, TURNSTILE)?);
            take(&turnstile.0, false, Wait::Activity, &mut waiting).map_err(failed)?;
            turnstile
        }
    };
    let activity = open(directory, "activity.lock")?;
    take(&activity, false, Wait::Activity, &mut waiting).map_err(failed)?;
    let mut hold = Hold::new(directory);
    hold.activity = Held::Own(activity);
    hold.turnstile = Some(turnstile);
    Ok(hold)
}

/// A file whose lock frees as it drops. A child that another thread starts
/// shares each open file until it runs its program, and a lock lasts until
/// every copy closes, so this unlocks, and doesn't wait for the close.
struct Unlocking(File);

impl Drop for Unlocking {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Waiters queue for a place one at a time, behind the merge slot's holder and
/// then a run of the `Nightly` rank. Each of those waits apart from the queue,
/// and keeps the file of its rank while it does. `flock` wakes waiters in no set order, so a
/// waiter that gets a place while one it is `behind` waits gives it up, and
/// waits until that one has a place.
/// While a merge reserves the last place, a waiter takes only the others, and
/// gives the last up if a merge reserved it as the waiter took it. The holder
/// tries the last first. Says which place it took, from 0, or `None` when it
/// has none by `until`.
fn take_place(
    directory: &Path,
    count: usize,
    rank: Rank,
    until: Option<Instant>,
) -> Result<Option<(File, usize)>, Problem> {
    let couldnt = |e: std::io::Error| Problem(format!("couldn't take a place: {e}"));
    let mut waiting = None;
    let ahead = rank == Rank::Slot;
    let turn = open(directory, rank.turn())?;
    let turn = take_by(turn, false, Wait::Place, &mut waiting, until).map_err(couldnt)?;
    let Some(_turn) = turn.map(Unlocking) else {
        return Ok(None);
    };
    let last = |at: usize| count > 1 && at == count - 1;
    loop {
        let reserving = !ahead && count > 1 && reserved(directory)?;
        let mut order: Vec<usize> = (0..count).filter(|&at| !reserving || !last(at)).collect();
        if ahead {
            order.reverse();
        }
        let free = free_place(directory, &order, reserving, &mut waiting, until)?;
        let Some((place, at)) = free else {
            if until.is_some_and(|until| Instant::now() >= until) {
                return Ok(None);
            }
            continue;
        };
        if ahead {
            return Ok(Some((place, at)));
        }
        let mut behind = None;
        for turn in rank.behind() {
            if kept(directory, turn)? {
                behind = Some(turn);
                break;
            }
        }
        if behind.is_none() && (!last(at) || !reserved(directory)?) {
            return Ok(Some((place, at)));
        }
        drop(Unlocking(place));
        if let Some(turn) = behind {
            let behind = open(directory, turn)?;
            let behind = take_by(behind, true, Wait::Place, &mut waiting, until);
            if behind.map_err(couldnt)?.map(Unlocking).is_none() {
                return Ok(None);
            }
        }
    }
}

/// The first of the places at `order` that is free, or that frees, and where
/// it is. `flock` can't wait for any one of several files, so this waits on
/// each place in a thread of its own, and keeps the first it gets. A thread
/// that gets one later finds nobody to hand it to, and frees it at once, as
/// `Unlocking` says. With `until_unreserved`, this also ends with `None` once
/// no merge reserves the last place, so the caller can look again. It ends
/// with `None` at `until` too.
fn free_place(
    directory: &Path,
    order: &[usize],
    until_unreserved: bool,
    waiting: &mut Option<Waiting>,
    until: Option<Instant>,
) -> Result<Option<(File, usize)>, Problem> {
    let couldnt = |e: std::io::Error| Problem(format!("couldn't take a place: {e}"));
    let name = |at: usize| format!("place-{at}.lock");
    for &at in order {
        let file = open(directory, &name(at))?;
        if try_take(&file, false).map_err(couldnt)? {
            return Ok(Some((file, at)));
        }
    }
    Waiting::start(waiting, Wait::Place);
    let (taken, first) = sync_channel(0);
    let mut files: Vec<(File, Option<usize>)> = Vec::new();
    for &at in order {
        files.push((open(directory, &name(at))?, Some(at)));
    }
    if until_unreserved {
        files.push((open(directory, RESERVED)?, None));
    }
    for (file, at) in files {
        let taken = taken.clone();
        thread::spawn(move || {
            if file.lock().is_err() {
                return;
            }
            let Some(at) = at else {
                drop(Unlocking(file));
                let _ = taken.send(None);
                return;
            };
            if let Err(SendError(Some((file, _)))) = taken.send(Some((file, at))) {
                drop(Unlocking(file));
            }
        });
    }
    drop(taken);
    receive_by(&first, until)
        .map(Option::flatten)
        .map_err(|_| Problem("couldn't take a place: every wait failed".to_string()))
}

/// Whether something keeps the lock on `name`: the merge slot's holder, which
/// waits for a place, a merge that keeps its turn, or a waiter for the slot.
/// A file that is gone is kept by nobody.
fn kept(directory: &Path, name: &str) -> Result<bool, Problem> {
    let file = match File::open(directory.join(name)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Problem(format!("couldn't open {name}: {e}"))),
    };
    free(&file, true)
        .map(|free| !free)
        .map_err(|e| Problem(format!("couldn't read {name}: {e}")))
}

/// Whether the lock on `file` is free, to share or to hold alone. A lock this
/// takes, it lets go before it returns, as `Unlocking` says.
fn free(file: &File, shared: bool) -> io::Result<bool> {
    let free = try_take(file, shared)?;
    if free {
        file.unlock()?;
    }
    Ok(free)
}

fn failed(error: std::io::Error) -> Problem {
    Problem(format!("couldn't take the activity lock: {error}"))
}

fn open(directory: &Path, name: &str) -> Result<File, Problem> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(name))
        .map_err(|e| Problem(format!("couldn't open {name}: {e}")))
}

/// Where the shared `xtask` directory lives for `root`, without creating it.
/// Every worktree of a repository shares one directory under the common git
/// directory; a workspace that isn't a repository uses its target directory.
pub fn directory_path(root: &Path) -> Result<PathBuf, Problem> {
    let base = if root.join(".git").exists() {
        let output = Command::new("git")
            .args(["rev-parse", "--git-common-dir"])
            .current_dir(root)
            .output()
            .map_err(|e| Problem(format!("couldn't run `git`: {e}")))?;
        if !output.status.success() {
            return Err(Problem(format!(
                "`git rev-parse --git-common-dir` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        root.join(String::from_utf8_lossy(&output.stdout).trim())
    } else {
        root.join("target")
    };
    Ok(base.join("xtask"))
}

/// The shared git directory, so that every worktree of a repository uses the
/// same lock. A workspace that isn't a repository uses its target directory.
pub fn directory(root: &Path) -> Result<PathBuf, Problem> {
    let directory = directory_path(root)?;
    fs::create_dir_all(&directory)
        .map_err(|e| Problem(format!("couldn't create {}: {e}", directory.display())))?;
    fs::canonicalize(&directory)
        .map_err(|e| Problem(format!("couldn't resolve {}: {e}", directory.display())))
}

/// Writes `text` to the file `name` in `directory`, the shared one, so that a
/// reader sees the old text or the new, and never a part. A failure leaves no
/// temporary file.
pub fn replace(directory: &Path, name: &str, text: &str) -> io::Result<()> {
    let new = directory.join(format!("{name}.{}", process::id()));
    let replaced = fs::write(&new, text).and_then(|()| fs::rename(&new, directory.join(name)));
    if replaced.is_err() {
        let _ = fs::remove_file(&new);
    }
    replaced
}

/// The record of the places, beside them: a line of JSON as a run takes a
/// place of its own, or a merge reserves the last place, and another as it
/// lets it go. HARNESS.md says what each line holds.
const RECORD: &str = "places.log";
/// Held alone while a line goes into the record, and shared while `places`
/// reads it, so that a write never meets another, or a read.
const RECORDING: &str = "places-log.lock";
const HOUR: u64 = 3_600_000;
const DAY: u64 = 24 * HOUR;
/// How long the record keeps a line.
const KEPT: u64 = 7 * DAY;

/// Milliseconds since 1970, as the record writes a time.
fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

/// Who takes a place, as the record names them: the command line after the
/// program, the worktree, and its branch.
#[derive(Clone, Default)]
struct Who {
    command: Vec<String>,
    worktree: PathBuf,
    branch: Option<String>,
}

impl Who {
    /// A worktree that isn't a repository has no branch, as `directory` says.
    fn of(root: &Path) -> Who {
        let branch = root.join(".git").exists().then(|| {
            Command::new("git")
                .args(["symbolic-ref", "--short", "-q", "HEAD"])
                .current_dir(root)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        });
        Who {
            command: (env::args_os().skip(1))
                .map(|word| word.to_string_lossy().into_owned())
                .collect(),
            worktree: root.to_path_buf(),
            branch: branch.flatten(),
        }
    }
}

/// A take that the record has, whose release it writes as it drops. Each take
/// in a process has a number of its own, which its release names.
struct Recorded {
    directory: PathBuf,
    who: Who,
    number: u64,
}

impl Recorded {
    /// Records that `who`, which asked at `asked`, got `place` now, or the
    /// merge's reservation of the last place, for `None`.
    fn take(directory: &Path, who: Who, place: Option<usize>, asked: u64) -> Recorded {
        static TAKES: AtomicU64 = AtomicU64::new(0);
        let number = TAKES.fetch_add(1, Ordering::Relaxed);
        let got = now();
        let command: Vec<String> = who.command.iter().map(|word| quoted(word)).collect();
        let line = format!(
            "{{\"take\":{number},\"pid\":{},\"place\":{},\"command\":[{}],\"worktree\":{},\"branch\":{},\"asked\":{asked},\"got\":{got}}}",
            process::id(),
            place.map_or_else(|| quoted("reserved"), |at| at.to_string()),
            command.join(","),
            quoted(&who.worktree.to_string_lossy()),
            who.branch
                .as_deref()
                .map_or_else(|| "null".to_string(), quoted),
        );
        append(directory, &line, got);
        Recorded {
            directory: directory.to_path_buf(),
            who,
            number,
        }
    }
}

impl Drop for Recorded {
    fn drop(&mut self) {
        let released = now();
        let line = format!(
            "{{\"release\":{},\"pid\":{},\"released\":{released}}}",
            self.number,
            process::id()
        );
        append(&self.directory, &line, released);
    }
}

/// Adds `line`, written at `time`, to the record. Once the first line is a
/// day older than the record keeps, this drops each line older than that,
/// and a new file takes the record's place whole, so a run that stops partway
/// loses nothing. A failure is said on stderr, and the run goes on.
fn append(directory: &Path, line: &str, time: u64) {
    if let Err(e) = append_to(directory, line, time) {
        eprintln!(
            "note: couldn't write to the record of the places, {}: {e}",
            directory.join(RECORD).display()
        );
    }
}

fn append_to(directory: &Path, line: &str, time: u64) -> io::Result<()> {
    let recording = open(directory, RECORDING).map_err(|Problem(e)| io::Error::other(e))?;
    let recording = Unlocking(recording);
    recording.0.lock()?;
    let path = directory.join(RECORD);
    let mut record = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)?;
    let mut first = Vec::new();
    BufReader::new(&record).read_until(b'\n', &mut first)?;
    record.write_all(format!("{line}\n").as_bytes())?;
    let first = String::from_utf8_lossy(&first);
    let stale = !first.is_empty()
        && written(&first).is_none_or(|first| time.saturating_sub(first) > KEPT + DAY);
    if stale {
        let kept: String = (String::from_utf8_lossy(&fs::read(&path)?).lines())
            .filter(|line| written(line).is_some_and(|at| time.saturating_sub(at) <= KEPT))
            .map(|line| format!("{line}\n"))
            .collect();
        replace(directory, RECORD, &kept)?;
    }
    Ok(())
}

/// When `line` of the record was written: as its take got the place, or as
/// its release let it go.
fn written(line: &str) -> Option<u64> {
    let line = json::parse(line.trim_end()).ok()?;
    line.get("got").or_else(|| line.get("released"))?.as_u64()
}

/// A take of a place, or a merge's reservation, as the record has it.
struct Taken {
    pid: u32,
    /// The place, from 0, or `None` for a merge's reservation of the last.
    place: Option<u64>,
    command: Vec<String>,
    worktree: String,
    branch: Option<String>,
    asked: u64,
    got: u64,
    released: Option<u64>,
    /// It has no release, and its process still runs.
    open: bool,
}

impl Taken {
    fn read(line: &Json) -> Option<Taken> {
        let words = line.get("command")?.as_arr()?;
        let place = match line.get("place")? {
            Json::Str(reserved) if reserved == "reserved" => None,
            place => Some(place.as_u64()?),
        };
        Some(Taken {
            pid: u32::try_from(line.get("pid")?.as_u64()?).ok()?,
            place,
            command: (words.iter())
                .map(|word| word.as_str().map(str::to_string))
                .collect::<Option<_>>()?,
            worktree: line.get("worktree")?.as_str()?.to_string(),
            branch: line
                .get("branch")
                .and_then(Json::as_str)
                .map(str::to_string),
            asked: line.get("asked")?.as_u64()?,
            got: line.get("got")?.as_u64()?,
            released: None,
            open: false,
        })
    }

    /// The command that `places` counts this take under: `xtask` and its
    /// command, and for `run`, the command that runs. A merge's reservations
    /// count apart from the places that its proofs take.
    fn counted_as(&self) -> String {
        let words = match self.command.first().map(String::as_str) {
            Some("run") => &self.command[..],
            _ => &self.command[..self.command.len().min(1)],
        };
        let mut command = shown(words);
        if self.place.is_none() {
            command.push_str(", reserving the last place");
        }
        command
    }
}

/// `words` as a command line after `xtask`. A word that is empty, or holds a
/// space, a control character, or a quote, is quoted as JSON writes it.
fn shown(words: &[String]) -> String {
    let mut line = "xtask".to_string();
    for word in words {
        let plain = !word.is_empty()
            && !word.contains(|c: char| c.is_whitespace() || c.is_control() || c == '"');
        line.push(' ');
        line.push_str(&if plain { word.clone() } else { quoted(word) });
    }
    line
}

/// The takes in `text`, the record, in the order they were written. A release
/// ends the latest take that has its PID and number, and no release, so a
/// process that has the PID of one that died ends only its own. A line that
/// can't be read is left out.
fn takes(text: &str) -> Vec<Taken> {
    let mut takes: Vec<Taken> = Vec::new();
    let mut unreleased: HashMap<(u64, u64), usize> = HashMap::new();
    for line in text.lines() {
        let Ok(line) = json::parse(line) else {
            continue;
        };
        let number = |key| line.get(key).and_then(Json::as_u64);
        if let (Some(release), Some(pid), Some(released)) =
            (number("release"), number("pid"), number("released"))
        {
            if let Some(at) = unreleased.remove(&(pid, release)) {
                takes[at].released = Some(released);
            }
        } else if let (Some(take), Some(taken)) = (number("take"), Taken::read(&line)) {
            unreleased.insert((u64::from(taken.pid), take), takes.len());
            takes.push(taken);
        }
    }
    takes
}

/// Whether the process `pid` runs, and isn't a zombie. Only Linux lists the
/// processes in `/proc`.
fn runs(pid: u32) -> bool {
    let state = if cfg!(target_os = "linux") {
        limit::state(pid)
    } else {
        Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .chars()
                    .next()
            })
    };
    state.is_some_and(|state| state != 'Z')
}

/// Prints, from the record, each command's use of the places over the last
/// `since` hours, or 24, and then each take that is still open.
pub fn run_places(since: Option<&str>) -> Result<Verdict, Problem> {
    let hours = match since {
        None => 24,
        Some(text) => text
            .parse()
            .ok()
            .filter(|&hours| hours > 0)
            .ok_or_else(|| {
                Problem(format!(
                    "`--since` takes a whole number of hours above 0, but got `{text}`"
                ))
            })?,
    };
    let directory = directory(&workspace::root()?)?;
    let path = directory.join(RECORD);
    let couldnt = |e: io::Error| Problem(format!("couldn't read {}: {e}", path.display()));
    let recording = Unlocking(open(&directory, RECORDING)?);
    recording.0.lock_shared().map_err(couldnt)?;
    let text = match fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(couldnt(e)),
    };
    drop(recording);
    let mut takes = takes(&String::from_utf8_lossy(&text));
    for taken in takes.iter_mut().filter(|taken| taken.released.is_none()) {
        taken.open = runs(taken.pid);
    }
    print!("{}", summary(&takes, now(), hours));
    Ok(Verdict::Pass)
}

/// What `places` says of a command's holds. A length is in milliseconds.
#[derive(Default)]
struct Use {
    holds: usize,
    unreleased: usize,
    held: u64,
    longest: u64,
    waited: u64,
}

impl Use {
    fn add(&mut self, length: u64) {
        self.holds += 1;
        self.held = self.held.saturating_add(length);
        self.longest = self.longest.max(length);
    }
}

/// For the takes that got their place in the `hours` before `now`, each
/// command's use of the places, most held first, and then each take that is
/// still open. An open take counts up to `now`. A take that ended without a
/// release counts, but its length isn't known, so it adds nothing to how long
/// the command held a place.
fn summary(takes: &[Taken], now: u64, hours: u64) -> String {
    let since = now.saturating_sub(hours.saturating_mul(HOUR));
    let mut uses: HashMap<String, Use> = HashMap::new();
    // A merge reserves the last place again as it takes the slot, and its
    // turn, and as the xtask of `main` takes the slot, so a command's
    // reservations that overlap count as one.
    let mut reserved: HashMap<String, Vec<(u64, u64)>> = HashMap::new();
    for taken in takes.iter().filter(|taken| taken.got >= since) {
        let command = taken.counted_as();
        let counted = uses.entry(command.clone()).or_default();
        let waited = taken.got.saturating_sub(taken.asked);
        counted.waited = counted.waited.saturating_add(waited);
        match taken.released.or(taken.open.then_some(now)) {
            None => {
                counted.holds += 1;
                counted.unreleased += 1;
            }
            Some(end) if taken.place.is_none() => {
                let span = (taken.got, end.max(taken.got));
                reserved.entry(command).or_default().push(span);
            }
            Some(end) => counted.add(end.saturating_sub(taken.got)),
        }
    }
    for (command, mut spans) in reserved {
        spans.sort_unstable();
        let counted = uses.entry(command).or_default();
        let mut joined: Option<(u64, u64)> = None;
        for (from, to) in spans {
            joined = match joined {
                Some((start, end)) if from <= end => Some((start, end.max(to))),
                _ => {
                    if let Some((start, end)) = joined {
                        counted.add(end.saturating_sub(start));
                    }
                    Some((from, to))
                }
            };
        }
        if let Some((start, end)) = joined {
            counted.add(end.saturating_sub(start));
        }
    }
    let mut uses: Vec<(String, Use)> = uses.into_iter().collect();
    uses.sort_by(|(a, x), (b, y)| y.held.cmp(&x.held).then_with(|| a.cmp(b)));
    let took = |length: u64| refresh::took(Duration::from_millis(length));
    let hours = match hours {
        1 => "hour".to_string(),
        hours => format!("{hours} hours"),
    };
    let mut said = if uses.is_empty() {
        format!("No run took a place in the last {hours}.\n")
    } else {
        format!("What took a place in the last {hours}, most held first:\n\n")
    };
    let header = (
        ["holds", "unreleased", "held", "longest", "waited"].map(str::to_string),
        "command",
    );
    let rows: Vec<([String; 5], &str)> = (uses.iter())
        .map(|(command, counted)| {
            let lengths = [counted.held, counted.longest, counted.waited].map(took);
            let [held, longest, waited] = lengths;
            let counts = [counted.holds, counted.unreleased].map(|count| count.to_string());
            let [holds, unreleased] = counts;
            ([holds, unreleased, held, longest, waited], command.as_str())
        })
        .collect();
    let widths: [usize; 5] = std::array::from_fn(|at| {
        (rows.iter().chain([&header]))
            .map(|(cells, _)| cells[at].len())
            .max()
            .unwrap_or(0)
    });
    for (cells, command) in (!rows.is_empty())
        .then_some(&header)
        .into_iter()
        .chain(&rows)
    {
        for (cell, width) in cells.iter().zip(widths) {
            said.push_str(&format!("{cell:>width$}  "));
        }
        said.push_str(command);
        said.push('\n');
    }
    let open: Vec<&Taken> = takes.iter().filter(|taken| taken.open).collect();
    if open.is_empty() {
        said.push_str("\nNothing holds a place now.\n");
        return said;
    }
    said.push_str("\nHeld now:\n\n");
    for taken in open {
        let what = match taken.place {
            Some(at) => format!("holds place {at}"),
            None => "reserves the last place".to_string(),
        };
        said.push_str(&format!(
            "pid {} {what}, for {}: {}, in {}",
            taken.pid,
            took(now.saturating_sub(taken.got)),
            shown(&taken.command),
            taken.worktree,
        ));
        if let Some(branch) = &taken.branch {
            said.push_str(&format!(", on {branch}"));
        }
        said.push('\n');
    }
    said
}

#[cfg(test)]
mod tests {
    use super::{
        Bench, Held, Hold, QUEUE, Rank, Ticket, Unlocking, Waiter, Who, bench_waits, free,
        merge_slot, merge_turn, now, open, places, replace, reserved, take_exclusive, take_place,
        take_shared, ticket, waiters,
    };
    use crate::json::{self, Json};
    use std::fs::{self, TryLockError};
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{Receiver, channel};
    use std::thread;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_millis(300);

    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("xtask-lock-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn a_file_that_cant_be_replaced_leaves_no_temporary_file() {
        let path = directory("replace");
        let names = || -> Vec<_> {
            let entries = fs::read_dir(&path).unwrap();
            entries.map(|entry| entry.unwrap().file_name()).collect()
        };
        replace(&path, "small", "old").unwrap();
        replace(&path, "small", "new").unwrap();
        assert_eq!(fs::read_to_string(path.join("small")).unwrap(), "new");
        assert_eq!(names(), ["small"]);

        // A file can't take the place of a directory.
        fs::remove_file(path.join("small")).unwrap();
        fs::create_dir(path.join("small")).unwrap();
        replace(&path, "small", "newer").unwrap_err();
        assert_eq!(names(), ["small"]);
        fs::remove_dir_all(&path).unwrap();
    }

    /// Takes a hold on another thread. The receiver gets a sender when the
    /// hold is taken, and the hold ends when that sender is used.
    fn holder<H: Send + 'static>(
        take: impl FnOnce() -> H + Send + 'static,
    ) -> Receiver<std::sync::mpsc::Sender<()>> {
        let (taken, receiver) = channel();
        thread::spawn(move || {
            let hold = take();
            let (release, released) = channel();
            taken.send(release).unwrap();
            released.recv().unwrap();
            drop(hold);
        });
        receiver
    }

    /// Returns once something holds the turnstile.
    fn wait_for_turnstile(path: &Path) {
        wait_for(path, "turnstile.lock");
    }

    /// Returns once something holds the lock on `name`.
    fn wait_for(path: &Path, name: &str) {
        let probe = open(path, name).map_err(|e| e.0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match probe.try_lock() {
                Err(TryLockError::WouldBlock) => return,
                Ok(()) => probe.unlock().unwrap(),
                Err(error) => panic!("{error}"),
            }
            assert!(Instant::now() < deadline, "nothing took {name}");
            thread::yield_now();
        }
    }

    #[test]
    fn a_bench_waits_for_holders_and_new_holders_wait_for_the_bench() {
        let path = directory("priority");
        let first = take_shared(&path).map_err(|e| e.0).unwrap();

        let p = path.clone();
        let bench = holder(move || take_exclusive(&p, None).map_err(|e| e.0).unwrap());
        wait_for_turnstile(&path);
        assert!(bench.recv_timeout(WAIT).is_err(), "the bench didn't wait");

        let p = path.clone();
        let later = holder(move || take_shared(&p).map_err(|e| e.0).unwrap());
        assert!(
            later.recv_timeout(WAIT).is_err(),
            "it went ahead of the bench"
        );

        drop(first);
        let bench_release = bench.recv().unwrap();
        assert!(later.recv_timeout(WAIT).is_err(), "it ran during the bench");

        bench_release.send(()).unwrap();
        later.recv().unwrap().send(()).unwrap();
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn a_bench_waits_only_while_the_turnstile_is_kept_and_the_lock_is_shared() {
        let path = directory("bench-waits");
        let waits = || bench_waits(&path).map_err(|e| e.0).unwrap();
        assert!(!waits(), "nothing holds the lock");
        let shared = take_shared(&path).map_err(|e| e.0).unwrap();
        assert!(!waits(), "no bench keeps the turnstile");
        let turnstile = open(&path, "turnstile.lock").map_err(|e| e.0).unwrap();
        turnstile.lock().unwrap();
        assert!(waits(), "a bench waits for a holder that shares the lock");
        drop((shared, turnstile));
        let bench = take_exclusive(&path, None).map_err(|e| e.0).unwrap();
        assert!(!waits(), "the bench holds the lock");
        drop(bench);
        fs::remove_dir_all(&path).unwrap();
    }

    fn bench(path: &Path) -> Bench {
        Bench {
            directory: path.to_path_buf(),
            turnstile: None,
            asking: None,
        }
    }

    /// A proof asks as its journey starts, and its journey and its bench's
    /// builds go on under holds of its own. Other runs let the lock go, and a
    /// new run waits until the bench ends.
    #[test]
    fn an_ask_keeps_the_turnstile_until_the_bench_ends() {
        let path = directory("ask");
        let waits = || bench_waits(&path).map_err(|e| e.0).unwrap();
        let other = take_shared(&path).map_err(|e| e.0).unwrap();
        let journey = take_shared(&path).map_err(|e| e.0).unwrap();
        let mut bench = bench(&path);
        bench.ask().map_err(|e| e.0).unwrap();
        assert!(waits(), "the other run doesn't see a bench that waits");
        let p = path.clone();
        let later = holder(move || take_shared(&p).map_err(|e| e.0).unwrap());
        assert!(
            later.recv_timeout(WAIT).is_err(),
            "it went ahead of the bench"
        );
        let builds = bench.builds().map_err(|e| e.0).unwrap();
        drop((journey, builds));
        let measuring = holder(move || bench.measuring().map_err(|e| e.0).unwrap());
        assert!(
            measuring.recv_timeout(WAIT).is_err(),
            "the bench didn't wait for the other run"
        );
        drop(other);
        let release = measuring.recv().unwrap();
        assert!(later.recv_timeout(WAIT).is_err(), "it ran during the bench");
        release.send(()).unwrap();
        later.recv().unwrap().send(()).unwrap();
        fs::remove_dir_all(&path).unwrap();
    }

    /// A bench that keeps the turnstile has asked already, so an ask doesn't
    /// wait for it.
    #[test]
    fn an_ask_does_not_wait_for_another_bench() {
        let path = directory("ask-behind");
        let first = take_shared(&path).map_err(|e| e.0).unwrap();
        let p = path.clone();
        let other = holder(move || take_exclusive(&p, None).map_err(|e| e.0).unwrap());
        wait_for_turnstile(&path);
        let mut bench = bench(&path);
        bench.ask().map_err(|e| e.0).unwrap();
        assert!(bench.asking.is_none(), "it took a kept turnstile");
        drop(first);
        other.recv().unwrap().send(()).unwrap();
        drop(bench.builds().map_err(|e| e.0).unwrap());
        drop(bench.measuring().map_err(|e| e.0).unwrap());
        fs::remove_dir_all(&path).unwrap();
    }

    /// A journey that runs long holds no one up past the limit, and the bench
    /// then waits for the lock as one that didn't ask.
    #[test]
    fn an_ask_lets_the_turnstile_go_at_its_limit() {
        let path = directory("ask-limit");
        let waits = || bench_waits(&path).map_err(|e| e.0).unwrap();
        let journey = take_shared(&path).map_err(|e| e.0).unwrap();
        let mut bench = bench(&path);
        bench.ask_for(Duration::ZERO).map_err(|e| e.0).unwrap();
        assert!(bench.asking.is_some(), "nothing asked");
        let deadline = Instant::now() + Duration::from_secs(30);
        while waits() {
            assert!(Instant::now() < deadline, "the ask outlasted its limit");
            thread::yield_now();
        }
        drop((journey, bench.builds().map_err(|e| e.0).unwrap()));
        drop(bench.measuring().map_err(|e| e.0).unwrap());
        fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn a_bench_that_stops_after_it_asked_lets_the_turnstile_go() {
        let path = directory("ask-stops");
        let waits = || bench_waits(&path).map_err(|e| e.0).unwrap();
        let shared = take_shared(&path).map_err(|e| e.0).unwrap();
        let mut bench = bench(&path);
        bench.ask().map_err(|e| e.0).unwrap();
        assert!(waits(), "nothing asked");
        drop(bench);
        assert!(!waits(), "the turnstile is still kept");
        drop(shared);
        fs::remove_dir_all(&path).unwrap();
    }

    /// A child that another thread starts keeps a copy of each open file
    /// until it runs its program, as this one does until its input closes.
    /// The turnstile frees as it drops all the same, so no bench seems to
    /// wait.
    #[test]
    fn the_turnstile_frees_while_a_child_keeps_it_open() {
        let path = directory("forked");
        let waits = || bench_waits(&path).map_err(|e| e.0).unwrap();
        let shared = take_shared(&path).map_err(|e| e.0).unwrap();
        let turnstile = Unlocking(open(&path, "turnstile.lock").map_err(|e| e.0).unwrap());
        turnstile.0.lock().unwrap();
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(turnstile.0.try_clone().unwrap())
            .spawn()
            .unwrap();
        assert!(waits(), "a bench waits for a holder that shares the lock");
        drop(turnstile);
        assert!(!waits(), "no bench keeps the turnstile");
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        drop(shared);
        fs::remove_dir_all(&path).unwrap();
    }

    /// Takes the lock on `name` once it frees. A process that another test
    /// starts keeps a copy of each open file until it runs its program, so a
    /// lock can stay taken for a moment after its holder lets it go.
    #[cfg(target_os = "linux")]
    fn take_when_free(path: &Path, name: &str) -> fs::File {
        let file = open(path, name).map_err(|e| e.0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match file.try_lock() {
                Ok(()) => return file,
                Err(TryLockError::WouldBlock) => {}
                Err(error) => panic!("{error}"),
            }
            assert!(Instant::now() < deadline, "the queue kept {name}");
            thread::yield_now();
        }
    }

    /// Returns once something in this process waits to share the lock on
    /// `name`. Only Linux lists the requests that wait, in `/proc/locks`.
    #[cfg(target_os = "linux")]
    fn wait_for_a_sharer(path: &Path, name: &str) {
        let inode = fs::metadata(path.join(name)).unwrap().ino();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let locks = fs::read_to_string("/proc/locks").unwrap();
            if waits_to_share(&locks, std::process::id(), inode) {
                return;
            }
            assert!(Instant::now() < deadline, "nothing waited to share {name}");
            thread::yield_now();
        }
    }

    /// Whether `locks`, read from `/proc/locks`, lists a blocked request by
    /// process `pid` to share the file with inode `inode`.
    fn waits_to_share(locks: &str, pid: u32, inode: u64) -> bool {
        let (pid, inode) = (pid.to_string(), format!(":{inode}"));
        locks.lines().any(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            matches!(words[..], [_, "->", _, _, "READ", by, file, ..]
                if by == pid && file.ends_with(&inode))
        })
    }

    /// Another process that waits to share a file with the same inode number
    /// isn't this test's. Btrfs lists each of its subvolumes under the one
    /// device in `/proc/locks`, and subvolumes reuse inode numbers.
    #[test]
    fn a_sharer_in_another_process_is_not_this_ones() {
        let locks = "\
            3: FLOCK  ADVISORY  WRITE 100 00:25:191426148 0 EOF\n\
            3: -> FLOCK  ADVISORY  READ 200 00:25:191426148 0 EOF\n";
        assert!(waits_to_share(locks, 200, 191426148), "its own wait");
        assert!(!waits_to_share(locks, 100, 191426148), "another's wait");
        assert!(!waits_to_share(locks, 200, 1426148), "another inode");
    }

    fn placed(path: &Path, count: usize, rank: Rank) -> (fs::File, usize) {
        take_place(path, count, rank, None)
            .map_err(|e| e.0)
            .unwrap()
            .unwrap()
    }

    /// The test keeps the turn of `first`, as a run of that rank does while it
    /// waits for a place. The one place frees while a run of rank `then` waits
    /// for it, and that run gets it, gives it up, and waits for the turn. The
    /// test must see that wait before it takes the place, and only Linux shows
    /// a lock that a process waits for, so its callers run there only.
    #[cfg(target_os = "linux")]
    fn gets_the_next_place(name: &str, first: Rank, then: Rank) {
        let path = directory(name);
        let held = placed(&path, 1, Rank::Queued);
        let p = path.clone();
        let waits = holder(move || placed(&p, 1, then));
        wait_for(&path, then.turn());
        let turn = open(&path, first.turn()).map_err(|e| e.0).unwrap();
        turn.lock().unwrap();

        drop(held);
        wait_for_a_sharer(&path, first.turn());
        let next = take_when_free(&path, "place-0.lock");
        assert!(waits.try_recv().is_err(), "both have the one place");

        drop((turn, next));
        waits.recv().unwrap().send(()).unwrap();
        fs::remove_dir_all(&path).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_in_the_queue_lets_the_merge_slots_holder_have_the_next_place() {
        gets_the_next_place("ahead", Rank::Slot, Rank::Queued);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_in_the_queue_lets_the_nightly_job_have_the_next_place() {
        gets_the_next_place("nightly-ahead", Rank::Nightly, Rank::Queued);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_nightly_job_lets_the_merge_slots_holder_have_the_next_place() {
        gets_the_next_place("nightly-behind", Rank::Slot, Rank::Nightly);
    }

    /// The job's wait ends while the merge slot's holder waits, while a run
    /// has the one place, and while another job waits. Each time, the job has
    /// let go of its turn, so the queue goes on, and once the place frees,
    /// nothing of the job's keeps it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_wait_that_ends_without_a_place_keeps_nothing() {
        let path = directory("nightly-gives-up");
        let ends = |why: &str| {
            let place = take_place(&path, 1, Rank::Nightly, Some(Instant::now()));
            assert!(place.map_err(|e| e.0).unwrap().is_none(), "{why}");
        };
        let turn = |rank: Rank| take_when_free(&path, rank.turn());
        let ahead = turn(Rank::Slot);
        ends("the merge slot's holder waits");
        drop((turn(Rank::Nightly), ahead));
        let held = placed(&path, 1, Rank::Queued);
        ends("a run has the place");
        let job = turn(Rank::Nightly);
        ends("another job waits");
        drop((job, held));
        drop(turn(Rank::Nightly));
        drop(take_when_free(&path, "place-0.lock"));
        fs::remove_dir_all(&path).unwrap();
    }

    /// The merge slot's holder goes before the nightly job, and a merge's
    /// reservation keeps the last place from it. Once it has a place, it keeps
    /// that through its checks, even the last. It still lets a bench go.
    #[test]
    fn the_nightly_job_keeps_its_place_and_lets_a_bench_go() {
        let path = directory("nightly-keeps");
        let lock = |name: &str| {
            let file = open(&path, name).map_err(|e| e.0).unwrap();
            file.lock().unwrap();
            file
        };
        let reservation = lock("reserved.lock");
        let (place, at) = placed(&path, 2, Rank::Nightly);
        assert_eq!(at, 0, "the job took the place that a merge reserves");
        let mut job = Hold::new(&path);
        job.rank = Rank::Nightly;
        job.place = Held::Own(place);
        job.last = true;
        job.activity = Held::Own(take_shared(&path).map_err(|e| e.0).unwrap());
        let ahead = lock("ahead.lock");
        let waits = || job.waits().map_err(|e| e.0).unwrap();
        assert!(!waits(), "the job gives its place to a merge");
        let turnstile = lock("turnstile.lock");
        assert!(waits(), "the job keeps the activity lock from a bench");
        drop((turnstile, ahead, reservation, job));
        fs::remove_dir_all(&path).unwrap();
    }

    /// A merge reserves the last place as it waits for the merge slot, and
    /// while it holds the slot or keeps its turn. The slot's holder tries the
    /// last place first. A run in another place keeps it between packages.
    #[test]
    fn a_merge_reserves_the_last_place_for_the_proof_under_the_slot() {
        let root = directory("reserve");
        let path = super::directory(&root).map_err(|e| e.0).unwrap();
        let reserved = || reserved(&path).map_err(|e| e.0).unwrap();
        assert!(!reserved(), "no merge runs");
        let other = open(&path, "merge.lock").map_err(|e| e.0).unwrap();
        other.lock().unwrap();
        let (told, heard) = channel();
        let r = root.clone();
        let merge = thread::spawn(move || {
            merge_slot(&r, Some(&merge_9()), move || told.send(()).unwrap())
                .map_err(|e| e.0)
                .unwrap()
        });
        heard.recv().unwrap();
        assert!(reserved(), "a merge waits for the slot");
        drop(other);
        let slot = merge.join().unwrap();
        assert!(reserved(), "a merge holds the slot");
        let turn = merge_turn(&root).map_err(|e| e.0).unwrap();
        drop(slot);
        assert!(reserved(), "a merge keeps its turn");

        let (proof, at) = placed(&path, 2, Rank::Slot);
        assert_eq!(at, 1, "the proof took another place");
        let (place, at) = placed(&path, 2, Rank::Queued);
        assert_eq!(at, 0, "a run took the last place");
        let mut run = Hold::new(&path);
        run.place = Held::Own(place);
        assert!(
            !run.waits().map_err(|e| e.0).unwrap(),
            "a run let its place go"
        );

        drop((proof, turn));
        assert!(!reserved(), "the merge ended");
        drop(run);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A child that another test starts keeps a copy of each open file until
    /// it runs its program, as this one does until its input closes. A
    /// merge's reservation ends as its slot and turn drop all the same.
    #[test]
    fn a_reservation_ends_while_a_child_keeps_it_open() {
        let root = directory("reserve-forked");
        let path = super::directory(&root).map_err(|e| e.0).unwrap();
        let reserved = || reserved(&path).map_err(|e| e.0).unwrap();
        let slot = merge_slot(&root, None, || {}).map_err(|e| e.0).unwrap();
        let turn = merge_turn(&root).map_err(|e| e.0).unwrap();
        let reservation = |hold: &Hold| {
            let reservation = hold.reservation.as_ref().unwrap();
            reservation._file.0.try_clone().unwrap()
        };
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(reservation(&slot))
            .stderr(reservation(&turn))
            .spawn()
            .unwrap();
        assert!(reserved(), "a merge holds the slot");
        drop((slot, turn));
        assert!(!reserved(), "the merge ended");
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        fs::remove_dir_all(&root).unwrap();
    }

    /// The record has a merge's reservation of the last place as a take of
    /// it, from before the merge waits for the slot, and then the place that
    /// its proof takes under the slot. Each has its release once it ends.
    #[test]
    fn the_record_has_a_merges_reservation_and_the_place_of_its_proof() {
        let root = directory("record-merge");
        let path = super::directory(&root).map_err(|e| e.0).unwrap();
        let slot = merge_slot(&root, Some(&merge_9()), || {})
            .map_err(|e| e.0)
            .unwrap();
        let mut proof = Hold::new(&path);
        proof.rank = Rank::Slot;
        proof
            .take_own(Who::default(), now(), None)
            .map_err(|e| e.0)
            .unwrap();
        let last = u64::try_from(places().map_err(|e| e.0).unwrap() - 1).unwrap();
        drop(proof);
        drop(slot);
        let record = fs::read_to_string(path.join("places.log")).unwrap();
        let lines: Vec<Json> = (record.lines())
            .map(|line| json::parse(line).unwrap())
            .collect();
        let field = |at: usize, key: &str| lines.get(at).and_then(|line| line.get(key)).cloned();
        assert_eq!(lines.len(), 4, "{record}");
        let reserved = Some(Json::Str("reserved".to_string()));
        assert_eq!(field(0, "place"), reserved, "{record}");
        let place = field(1, "place").as_ref().and_then(Json::as_u64);
        assert_eq!(place, Some(last), "{record}");
        assert_eq!(field(2, "release"), field(1, "take"), "{record}");
        assert_eq!(field(3, "release"), field(0, "take"), "{record}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// A child that another test starts keeps a copy of each open file until
    /// it runs its program, as this one does until its input closes. A look
    /// at a lock, to share it or to hold it alone, lets it go all the same,
    /// so the next look finds it free.
    #[test]
    fn a_look_lets_the_lock_go_while_a_child_keeps_it_open() {
        let path = directory("look-forked");
        for shared in [false, true] {
            let probe = open(&path, "probe.lock").map_err(|e| e.0).unwrap();
            let mut child = Command::new("cat")
                .stdin(Stdio::piped())
                .stdout(probe.try_clone().unwrap())
                .spawn()
                .unwrap();
            assert!(free(&probe, shared).unwrap(), "nothing holds the lock");
            drop(probe);
            let next = open(&path, "probe.lock").map_err(|e| e.0).unwrap();
            assert!(
                free(&next, false).unwrap(),
                "a look that shares: {shared}, kept the lock"
            );
            drop(next);
            drop(child.stdin.take());
            assert!(child.wait().unwrap().success());
        }
        fs::remove_dir_all(&path).unwrap();
    }

    /// A number that no waiter keeps, as a killed waiter leaves, holds no one
    /// up, and the next waiter removes it.
    #[test]
    fn a_number_nobody_keeps_is_removed() {
        let path = directory("queue");
        let queue = path.join("merge-queue");
        fs::create_dir_all(&queue).unwrap();
        fs::write(queue.join("4.lock"), "").unwrap();
        let names = || {
            let mut names: Vec<String> = fs::read_dir(&queue)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let ticket = Ticket::take(&path, &merge_9(), &mut || panic!("it waited"))
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(names(), ["5.lock"]);
        drop(ticket);
        assert!(names().is_empty(), "{:?}", names());
        fs::remove_dir_all(&path).unwrap();
    }

    /// A waiter for the merge slot, as `merge 9` takes a ticket.
    fn merge_9() -> Waiter {
        Waiter {
            command: "merge".to_string(),
            pr: 9,
            thread: None,
        }
    }

    /// The queue says who waits, by what each live ticket says, in the order
    /// they came. A ticket that an older xtask left empty says nothing, and a
    /// killed waiter's is no one's.
    #[test]
    fn the_queue_says_who_waits_in_order() {
        let root = directory("waiters");
        let path = super::directory(&root).map_err(|e| e.0).unwrap();
        let queue = path.join(QUEUE);
        fs::create_dir_all(&queue).unwrap();
        let merge = Waiter {
            command: "merge".to_string(),
            pr: 10,
            thread: Some("a thread".to_string()),
        };
        let refresh = Waiter {
            command: "refresh".to_string(),
            pr: 11,
            thread: None,
        };
        let keep = |number: u64, said: &str| {
            let file = queue.join(ticket(number));
            fs::write(&file, said).unwrap();
            let kept = fs::File::open(&file).unwrap();
            kept.lock().unwrap();
            kept
        };
        let _kept = [
            keep(12, &refresh.written()),
            keep(3, &merge.written()),
            keep(7, ""),
        ];
        fs::write(queue.join(ticket(5)), merge_9().written()).unwrap();
        let waiters = waiters(&root).map_err(|e| e.0).unwrap();
        assert_eq!(waiters, [merge, refresh]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn holders_share_the_lock() {
        let path = directory("shared");
        let first = take_shared(&path).map_err(|e| e.0).unwrap();
        let second = take_shared(&path).map_err(|e| e.0).unwrap();
        drop((first, second));
        fs::remove_dir_all(&path).unwrap();
    }
}
