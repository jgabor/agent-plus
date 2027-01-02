//! `ap build [--strict] [--replace] [--approve=file] [--exe[=path]] [-t name]
//! [dir]`, from SPEC.md's Build section. It checks the Agentfile against the host, asks
//! you to approve its grants as `ap::approval` says, turns each `ADD` and the
//! harness configuration into a layer, and records the agent in the store. A
//! layer whose key an agent already recorded is a hit, and isn't built again.
//!
//! The agent's bottom layers are the layers of its tier's OS image that
//! `Agentfile.lock` pins, or else the ones `ap` pins, as
//! [`ap::lock::Lock::image`] says, each downloaded only if the store doesn't
//! have it. The harness layer
//! comes from the file that `Agentfile.lock` pins. After approval, a lock that
//! doesn't resolve `AGENT` resolves again, and the file is downloaded into the
//! download cache unless it holds it, as `ap::lock::settle` says. A changed
//! lock is written before the layers are planned for the last time, because a
//! layer can capture the lockfile, and a build that fails puts back the OS
//! image it recorded. Each
//! `REPO` the lock doesn't pin resolves then too, as `ap::source` says, and
//! its layer fetches the commit, unless the store has the layer or the
//! download cache has the commit. Each of those fetches without credentials
//! first. When the remote asks for them, the build asks you to approve your
//! git credentials for the source, as for any grant that widens, and fetches
//! again with them. The lock marks the source, so a later build lists the
//! grant before it fetches anything, except `ap update`, which forgets the
//! mark with the commit. Each `SKILL` is a layer that puts its skills in the
//! harness's skills directory, as `ap::add` says for a local source, and
//! `ap::source` for a remote one, and two skills with one name fail. A
//! remote `SKILL` resolves as a `REPO` does, and its commit is fetched into
//! the download cache unless the cache holds it, because its skills are read
//! from there, on every build, to find two with one name. When a `REPO`'s
//! layer finds that its source needs your credentials, a `SKILL` or a
//! `PLUGIN` from the same repository is fetched again with them, and the
//! layers are planned again. They are too when a line names a directory that
//! holds the lockfile, which now marks the source. Each `MCP` with a local
//! source is a layer that captures its directory, as `ap::add` says, and the
//! harness configuration holds the servers of every `MCP` line, in the file the
//! adapter manages. Each
//! `PLUGIN` is a layer that puts its plugins, each in the harness's own
//! format, where the adapter keeps them, as `ap::add` says, and the harness
//! configuration turns them on for a harness that reads that from a file. A
//! remote one resolves, is fetched, and is read from the download cache as a
//! remote `SKILL` is. So is each other repository that the entry of a plugin
//! it picks from a marketplace names, once the marketplace can be read, and
//! your git credentials for it are a grant of their own. Two components that
//! the harness shows by one name, from any `PLUGIN`, `SKILL`, or `MCP` lines,
//! fail. A `REPO` with a local source reads its `HEAD` on every build, and
//! `ap::source` clones the commit into its layer without `git`. Each `SEAL` is
//! a layer that holds its value's ciphertext, as `ap::seal` says, which no
//! guest sees. The values are read once you approved the `SEAL` lines. The build
//! lists the hosts in the URLs of the servers the harness registers, each with
//! a rule for it if `NETWORK` denies it.
//!
//! With `--exe`, the build then exports the agent, as `ap::export` says. It
//! finds out before it asks for approval whether it can.
//!
//! `ap update` builds the same way, once `ap::lock::Lock::forget` has
//! forgotten what it resolves again, with the OS image `ap` pins for the
//! tier.
//!
//! [`read`] does what the build does before it asks for approval, fetches,
//! or writes, and returns each error and warning it finds as a value. So a
//! command that checks an agent without building it finds them as the build
//! does, and reads outside the build context only what you approved.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::run::ShareTarget;
use agentfile::{
    Agent, Auth, Error, Files, Grants, GuestPath, Harness, Instruction, Mcp, Network, Policy,
    Secrets, Settings, ShareMode, Source, Sources, State, Text,
};
use ap::adapter::plugin::{AGENT_PLUGINS_VARIABLES, CLAUDE_VARIABLES, replaced};
use ap::add;
use ap::export;
use ap::fetch::{self, Arch, Client, Pin};
use ap::lock::{self, Lock, Locked};
use ap::network::Asked;
use ap::output;
use ap::paths::{self, HostPath};
use ap::source::{self, Credentials, Upstream};
use extensions::mcp::{Server, Transport};
use extensions::plugin::Kind;
use graviola::hashing::sha2::Sha256Context;
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

/// Where an `MCP` line with a source is captured, as `<MCP_SOURCES>/<id>`,
/// with the `<id>` that [`source_id`] gives [`whole_source`]. No other line
/// changes it, so the line's layer stays a hit when one before it goes. It is
/// outside the agent's home, so a rebuild's files reach a persisted home, and
/// `ADD` can't land in it.
const MCP_SOURCES: &str = "/usr/local/lib/ap/mcp";

/// Where the plugin data directory of an `MCP` line with a source is, as
/// `<MCP_DATA>/<id>`, from SPEC.md's MCP section: `<id>` is what [`source_id`]
/// gives a local source as written, or what [`remote_directory`] gives for a
/// remote one, so the directory stays with the source when its line or its
/// commit moves. It is in the agent's home, so `PERSIST home` keeps it through
/// a rebuild.
const MCP_DATA: &str = "/home/agent/.local/share/ap/mcp";

/// Where the prompt goes in the harness configuration layer. The harness gets
/// it at run time, so it has no file of its own in the harness's directory.
pub const PROMPT: &str = "/etc/ap/prompt";

/// The zstd level the store keeps the OS and harness layers at, which
/// `COMPRESSION` doesn't change, so that every agent shares them.
const BASE_LEVEL: i8 = 3;

/// The arguments of `ap build`.
pub struct Args {
    /// Whether this is `ap update`.
    update: bool,
    strict: bool,
    /// Whether the build may take the name over from another directory.
    replace: bool,
    /// The file from `--approve=<file>`.
    approve: Option<PathBuf>,
    /// Where `--exe` exports the agent to.
    exe: Option<Exe>,
    /// The name from `-t`.
    name: Option<String>,
    /// The directory, or `None` for the current one.
    dir: Option<PathBuf>,
}

/// Where an export goes.
enum Exe {
    /// The current directory, under the agent's name.
    Named,
    At(PathBuf),
}

/// Reads `ap build`'s arguments: `--strict`, `--replace`, `--approve=<file>`,
/// `--exe` or `--exe=<path>`, `-t <name>`, and a directory, each at most once,
/// in any order. Any other flag is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let mut strict = false;
    let mut replace = false;
    let mut approve = None;
    let mut exe = None;
    let mut name = None;
    let mut dir = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--strict" && !strict {
            strict = true;
        } else if arg == "--replace" && !replace {
            replace = true;
        } else if let Some(file) = ap::approval::file_flag(arg)
            && approve.is_none()
        {
            approve = Some(file.to_owned());
        } else if arg == "--exe" && exe.is_none() {
            exe = Some(Exe::Named);
        } else if let Some(path) = arg.as_bytes().strip_prefix(b"--exe=")
            && !path.is_empty()
            && exe.is_none()
        {
            exe = Some(Exe::At(PathBuf::from(OsStr::from_bytes(path))));
        } else if arg == "-t" && name.is_none() {
            name = Some(args.next()?.to_str()?.to_string());
        } else if arg.as_encoded_bytes().starts_with(b"-") || dir.is_some() {
            return None;
        } else {
            dir = Some(PathBuf::from(arg));
        }
    }
    Some(Args {
        update: false,
        strict,
        replace,
        approve,
        exe,
        name,
        dir,
    })
}

/// Reads `ap update`'s arguments, which are `ap build`'s without `--exe`.
pub fn parse_update(args: &[OsString]) -> Option<Args> {
    let mut args = parse(args).filter(|args| args.exe.is_none())?;
    args.update = true;
    Some(args)
}

/// Builds the agent, and returns the exit status. What each layer did, and
/// the hosts its servers name, go to standard output, and warnings and
/// errors to standard error. The agent is stored before any of it is written,
/// so a write that fails is an error that keeps the agent.
pub fn run(args: &Args) -> u8 {
    let printed = build(args).and_then(|(name, mut lines)| {
        lines.push(format!("agent {name}\n"));
        output::write(lines.join("\n")).map_err(|error| format!("ap: {error}"))
    });
    match printed {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(message);
            1
        }
    }
}

/// Builds the agent in `dir` for `ap run <path>`, named `name` or else
/// after the directory, and approved by the file `approve` or else on your
/// terminal, as `ap build` does, and returns its name. What `ap build`
/// prints on standard output, it leaves out.
pub fn rebuild(
    dir: PathBuf,
    name: Option<String>,
    approve: Option<PathBuf>,
) -> Result<String, String> {
    let args = Args {
        update: false,
        strict: false,
        replace: false,
        approve,
        exe: None,
        name,
        dir: Some(dir),
    };
    build(&args).map(|(name, _)| name)
}

/// One layer the agent needs.
struct Planned {
    /// The line of the instruction the layer comes from.
    line: usize,
    /// What `ap build` calls the layer when it reports on it.
    label: String,
    key: String,
    /// The zstd level the store keeps the layer at.
    level: i8,
    content: Content,
}

enum Content {
    /// An `ADD`, an `MCP`, or a `SKILL`, from what it read on the host, or a
    /// `PLUGIN`, from there or from its fetch in the download cache.
    Add(add::Layer),
    /// A `SKILL` with a remote source, from its fetch in the download cache.
    Skills(source::Skills),
    /// The harness configuration's image, or a `SEAL`'s ciphertext.
    Image(Vec<u8>),
    /// An OS image's layer, to download unless the store has it.
    Fetch(lock::Image),
    /// The locked harness, from its files in the download cache.
    Harness(Locked, PathBuf),
    /// A `REPO`, from its fetch in the download cache.
    Repo(source::Repo, PathBuf),
}

/// An Agentfile, as `ap build` finds it.
pub struct Located {
    /// The Agentfile, at its canonical path, which its approval is kept
    /// with.
    pub agentfile: HostPath,
    /// The Agentfile's path, which errors show escaped.
    pub path: PathBuf,
    /// The build context: the canonical directory that holds the Agentfile.
    pub context: PathBuf,
    /// What [`ap::paths::directory_id`] gave for the build context that the
    /// Agentfile was read in.
    pub context_id: String,
    /// The Agentfile's text.
    pub source: String,
}

/// An error of `ap build` that is about no line, and holds a path. It is one
/// line, escaped as approval prompts are, so that nothing in the path can
/// drive your terminal or pass for a line of its own.
fn failed(message: impl fmt::Display) -> String {
    format!("ap: {}", agentfile::printable(&message.to_string()))
}

/// What `ap build` prints for `errors` in the Agentfile that it shows as
/// `shown`, one on each line.
fn report(shown: &str, errors: &[Error]) -> String {
    let lines: Vec<String> = (errors.iter())
        .map(|error| ap::format_agentfile_error(shown, error))
        .collect();
    lines.join("\n")
}

/// Finds the Agentfile in `dir`, or else in the current directory, and
/// reads it. It returns the error `ap build` prints when it can't.
pub fn locate(dir: Option<&Path>) -> Result<Located, String> {
    locate_inner(dir, lock::MAX_BUILD_TEXT)?.map_err(|path| failed(lock::past_limit(&path)))
}

/// As [`locate`], except that it reads at most `limit + 1` bytes of the
/// Agentfile and returns `Ok(None)` when the file is longer than `limit`.
pub fn locate_limited(dir: Option<&Path>, limit: usize) -> Result<Option<Located>, String> {
    Ok(locate_inner(dir, limit)?.ok())
}

/// The Agentfile that [`locate`] and [`locate_limited`] find, or the path of
/// one longer than `limit`.
fn locate_inner(dir: Option<&Path>, limit: usize) -> Result<Result<Located, PathBuf>, String> {
    let (path, context) = match dir {
        Some(dir) => {
            if !fs::metadata(dir).is_ok_and(|metadata| metadata.is_dir()) {
                return Err(failed(format_args!("{} isn't a directory", dir.display())));
            }
            (dir.join("Agentfile"), dir.to_path_buf())
        }
        None => (PathBuf::from("Agentfile"), PathBuf::from(".")),
    };
    // The approval is kept with the canonical path, so the Agentfile is read
    // from there, and not through a symlink swapped in since.
    let missing = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => match dir {
            Some(dir) => failed(format_args!("no Agentfile in {}", dir.display())),
            None => "ap: no Agentfile in the current directory".to_string(),
        },
        _ => failed(error),
    };
    let agentfile = HostPath::resolve("Agentfile", &context, Path::new("/")).map_err(missing)?;
    let given = context
        .canonicalize()
        .map_err(|error| failed(format_args!("{}: {error}", context.display())))?;
    // A linked Agentfile builds from the directory of the file it links to,
    // which its approval belongs to, so no file from the link's directory
    // reaches the agent. Errors and the approval prompt name that file.
    let (path, context) = match agentfile.path().parent() {
        Some(dir) if agentfile.path() != given.join("Agentfile") => {
            // That directory's own Agentfile must lead to the same file, or
            // two Agentfiles would share its agent and lockfile.
            let own = HostPath::resolve("Agentfile", dir, Path::new("/")).ok();
            if own.as_ref().map(HostPath::path) != Some(agentfile.path()) {
                return Err(failed(format_args!(
                    "{} links to {}, but {} has no Agentfile that leads there, so copy it instead",
                    path.display(),
                    agentfile.path().display(),
                    dir.display()
                )));
            }
            (agentfile.path().to_path_buf(), dir.to_path_buf())
        }
        _ => (path, given),
    };
    let shown = path.display();
    // From the directory that the Agentfile is read in, so that one that takes
    // its place is never recorded as the one that the agent was built from.
    let (context_id, bytes) = agentfile
        .open_with_parent()
        .and_then(|(dir, file)| Ok((paths::directory_id(&dir)?, add::read_bounded(file, limit)?)))
        .map_err(|error| failed(format_args!("{shown}: {error}")))?;
    if bytes.len() > limit {
        return Ok(Err(path));
    }
    let source =
        String::from_utf8(bytes).map_err(|_| failed(format_args!("{shown} isn't UTF-8 text")))?;
    Ok(Ok(Located {
        agentfile,
        path,
        context,
        context_id,
        source,
    }))
}

/// Where `ap` keeps what it keeps for you, from `HOME` and the XDG
/// variables.
pub struct Places {
    pub home: PathBuf,
    /// The store's root.
    pub root: PathBuf,
    /// The download cache, if there is a place for it.
    pub cache: Option<PathBuf>,
}

impl Places {
    /// Reads the places from the environment. It returns the error `ap
    /// build` prints when there's no place for the store.
    pub fn read() -> Result<Places, String> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let root = ap::store::default_root(
            std::env::var_os("XDG_DATA_HOME").as_deref(),
            home.as_deref().map(Path::as_os_str),
        )
        .ok_or("ap: HOME isn't an absolute path, so there's no place for the store")?;
        let home = home.unwrap_or_default();
        let cache = lock::cache(
            std::env::var_os("XDG_CACHE_HOME").as_deref(),
            Some(home.as_os_str()),
        );
        Ok(Places { home, root, cache })
    }

    /// The download cache, or the error `ap build` prints when it needs it
    /// and there's no place for it.
    pub fn cache(&self) -> Result<&Path, &'static str> {
        (self.cache.as_deref())
            .ok_or("ap: HOME isn't an absolute path, so there's no download cache")
    }
}

/// An error or a warning about a line of the Agentfile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub level: Level,
    /// What it says, as `ap build` says it, before it escapes it to print it.
    pub message: String,
}

/// Whether a finding fails `ap build`, or is a warning, which fails it only
/// with `--strict`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Error,
    Warning,
}

/// How far [`read`] reads beyond the build context.
pub enum Reach {
    /// As `ap build` reads before it asks you to approve the grants: every
    /// host path, and each source that your git credentials fetched.
    All,
    /// Only what the grants you approved for the Agentfile cover, if you
    /// approved any: a host path outside the build context, by its canonical
    /// path, and what your git credentials fetched, by its repository. Every
    /// file is read only up to [`lint::MAX_FILE`] bytes; a `SKILL.md` past
    /// that size produces no contract finding but the warning that it is too
    /// long for the harness, and is kept in [`Reading::texts`] if it isn't.
    Approved(Option<Box<Grants>>),
}

impl Reach {
    /// Whether it reads the host path `host`.
    fn path(&self, host: &HostPath) -> bool {
        match self {
            Reach::All => true,
            Reach::Approved(approved) => {
                let mut paths = approved.iter().flat_map(|grants| &grants.paths);
                !host.outside() || paths.any(|grant| Path::new(&grant.path) == host.path())
            }
        }
    }

    /// Whether it reads what your git credentials fetched from
    /// `repository`.
    fn credentials(&self, repository: &str) -> bool {
        match self {
            Reach::All => true,
            Reach::Approved(approved) => (approved.iter())
                .flat_map(|grants| &grants.credentials)
                .any(|approved| approved == repository),
        }
    }

    /// The most bytes of a file to read: unlimited as `ap build` reads, and
    /// [`lint::MAX_FILE`] as `ap lint` reads.
    fn limit(&self) -> Option<usize> {
        match self {
            Reach::All => None,
            Reach::Approved(_) => Some(lint::MAX_FILE),
        }
    }

    /// Reads the regular file at `host`, which is the lockfile or holds text,
    /// through the handle that its checked path opens. One over the limit is
    /// an error as `ap build` reads, and gives a byte more than the limit as
    /// `ap lint` reads.
    fn read(&self, host: &HostPath) -> io::Result<Vec<u8>> {
        let limit = self.limit().unwrap_or(lock::MAX_BUILD_TEXT);
        let bytes = add::read_bounded(host.open_file()?, limit)
            .map_err(|error| paths::with_path(host.path(), error))?;
        if matches!(self, Reach::All) && bytes.len() > limit {
            return Err(io::Error::other(lock::past_limit(host.path())));
        }
        Ok(bytes)
    }
}

/// What [`read`] finds.
pub struct Reading {
    /// Each error and warning in line order: those `ap build` gives before
    /// it asks you to approve the grants, fetches, or writes, and a `not
    /// checked` warning for each thing it didn't read. Once it finds an
    /// error, it gives none of `ap build`'s warnings, as `ap build` prints
    /// none, but it still gives the `not checked` warnings for what it got
    /// as far as reading.
    pub findings: Vec<Finding>,
    /// The `not checked` warnings among the findings.
    pub unread: Vec<Finding>,
    /// What `ap lint`'s rules read.
    pub texts: Texts,
    /// What `ap build` goes on to build from, or `None` when a finding is an
    /// error.
    checked: Option<Checked>,
}

/// What `ap lint`'s rules read, as [`read`] read it, whatever else it found.
#[derive(Default)]
pub struct Texts {
    /// The harness that `AGENT` names, when `Settings::read` succeeded.
    pub harness: Option<Harness>,
    /// The line of `AGENT`, or 1 when there is none.
    pub agent_line: usize,
    /// The harness's exact version from `Agentfile.lock`, or from `AGENT`
    /// when `AGENT` names an exact version.
    pub harness_version: Option<String>,
    /// Whether `Agentfile.lock` wasn't read (so its `not checked` warning is
    /// already in [`Reading::unread`]).
    pub lock_unread: bool,
    /// Each `SYSTEM` value, in file order, or none when one of them wasn't
    /// read.
    pub system: Vec<SystemText>,
    /// Each skill that the harness takes, from the `SKILL` and `PLUGIN`
    /// sources that were read, by the name the harness shows.
    pub skills: Vec<SkillText>,
    /// Each error that stopped the reading of what a rule reads: an error
    /// in a `SYSTEM` file, or in a `SKILL` or `PLUGIN` source. One in the
    /// Agentfile itself is in [`text_errors`].
    pub errors: Vec<Finding>,
    /// Whether a `SYSTEM` value wasn't read.
    system_unread: bool,
    /// Additional context parts and errors collected for `ap lint --cost`.
    pub cost: CostData,
}

/// What `ap lint --cost` reads, populated alongside [`Texts`] when reading
/// under [`Reach::Approved`].
#[derive(Default)]
pub struct CostData {
    /// The OS tier that `OS` names.
    pub os: agentfile::Os,
    /// Whether `POLICY` allows calling any agent.
    pub calls: bool,
    /// Line of the first `SYSTEM` instruction, if any.
    pub system_line: Option<usize>,
    /// Whether any `SYSTEM` file was not checked (unapproved).
    pub system_not_checked: bool,
    /// The `PROMPT` instruction, if present and non-empty (or oversized / not
    /// checked).
    pub prompt: Option<PromptText>,
    /// Each command that the harness takes.
    pub commands: Vec<CostComponent>,
    /// Each subagent that the harness takes.
    pub subagents: Vec<CostComponent>,
    /// Each MCP server that the harness registers, with the name it shows.
    pub mcp_servers: Vec<CostServer>,
    /// Each `SKILL`, `MCP`, or `PLUGIN` source that was not checked.
    pub not_checked: Vec<NotCheckedSource>,
    /// Additional errors that stop `ap lint --cost` (such as `POLICY`,
    /// `PROMPT`, or `MCP` read errors), without changing plain `ap lint`.
    pub errors: Vec<Finding>,
}

/// A `PROMPT` instruction as `ap lint --cost` reads it.
pub struct PromptText {
    pub line: usize,
    pub state: PromptState,
}

/// Whether `PROMPT` was read, past [`lint::MAX_FILE`], or not checked.
pub enum PromptState {
    Read(Vec<u8>),
    OverLimit,
    NotChecked,
}

/// A plugin command or subagent that the harness takes, as `ap lint` accounts
/// for it.
pub struct CostComponent {
    pub line: usize,
    pub name: String,
    pub description: Option<String>,
    pub body: ComponentBody,
}

/// Measured body size of a plugin command or subagent.
pub enum ComponentBody {
    /// Body byte length after front matter.
    Bytes(usize),
    /// The file, a `SKILL.md`, exceeded [`lint::MAX_FILE`].
    OverLimit,
    /// The file could not be read.
    Unreadable,
}

/// An MCP server that the harness registers, as `ap lint --cost` accounts for
/// it.
pub struct CostServer {
    pub line: usize,
    pub name: String,
}

/// A `SKILL`, `MCP`, or `PLUGIN` source that `ap lint` did not check.
pub struct NotCheckedSource {
    pub line: usize,
    pub kind: &'static str,
    pub source: String,
}

/// A `SYSTEM` value.
pub struct SystemText {
    /// The line of its `SYSTEM`.
    pub line: usize,
    /// The file that a bare path names, as written, or `None` for text in
    /// the Agentfile.
    pub file: Option<String>,
    /// Its bytes: a file's as far as `ap lint` reads it.
    pub text: Vec<u8>,
}

/// A skill, with as much of its `SKILL.md` as `ap lint` reads.
pub struct SkillText {
    /// The line of the instruction that brought it in.
    pub line: usize,
    pub name: String,
    pub text: Vec<u8>,
}

/// What `ap build` builds from, once [`read`] found no error.
struct Checked {
    instructions: Vec<Instruction>,
    /// The lock the layers were planned with, which for `ap update` has
    /// forgotten what it resolves again.
    lock: Lock,
    /// Whether `Agentfile.lock` on disk lacked a `LOCK 1` header and should
    /// be converted to `LOCK 1` on a successful build.
    legacy_lock: bool,
    /// The lock that `Agentfile.lock` on disk holds, with what `ap update`
    /// forgets, and a `MODEL` line that isn't the Agentfile's.
    on_disk: Lock,
    /// The layers of the OS image the layers are built with, lowest first.
    image: Vec<lock::Image>,
    resolved: Resolved,
    plan: Plan,
}

/// Reads the agent that `located` holds as `ap build` reads it before it
/// asks you to approve the grants, fetches, or writes, as far as `reach`
/// goes. It reads the Agentfile, `Agentfile.lock`, each file that a line
/// names, and each `SKILL`, `PLUGIN`, and `MCP` source: one on your disk
/// as it is, and a remote one from the download cache `cache`, at the
/// commit the lockfile pins. `~/` is `home`. With `update`, it reads as `ap
/// update` does, once `ap::lock::Lock::forget` has forgotten what it
/// resolves again, with the OS image `ap` pins for the tier. Only `ap
/// update` reads that way, with [`Reach::All`], because what the lock
/// forgot would be `not checked`.
///
/// What it doesn't read gets a warning that starts with `not checked:`,
/// says why, and names `ap build` when the build supplies it: a remote
/// source that the lockfile doesn't pin, or whose commit isn't in the
/// download cache, and what `reach` doesn't read. Each thing gets one, on
/// the first line that needed it. A lockfile that links outside the build
/// context gets one on the `AGENT` line, which stands for each source it
/// pins. Reading as `ap build` does gives none, because it fetches
/// what isn't there, and asks you to approve it. A lockfile that `ap build`
/// can't read, or that pins an OS image it can't build with, stops it with
/// what `ap build` prints: each error in the text of the Agentfile, and then
/// the lockfile's. The image is checked only once the Agentfile's lines
/// parse and its settings, which name the tier, can be read.
///
/// It never asks you anything, fetches, resolves a ref, starts `git` or a
/// VM, connects to a host, reads a secret's value or a host variable, or
/// writes a file.
pub fn read(
    located: &Located,
    home: &Path,
    cache: Option<&Path>,
    reach: Reach,
    update: bool,
) -> Result<Reading, String> {
    let found = |level: Level, errors: Vec<Error>| {
        (errors.into_iter()).map(move |error| Finding {
            line: error.line,
            level,
            message: ap::agentfile_message(&error),
        })
    };
    let context = &located.context;
    let dir_name = &directory_name(context);
    let (instructions, errors) = agentfile::parse_lines(&located.source, ap::adapter::reserved);
    let lockfile = located.path.with_file_name("Agentfile.lock");
    // `error`, which is about the lockfile, after each error in the text of
    // the Agentfile, of which `errors` are those that parsing found.
    let beside = |errors: Vec<Error>, error: String| {
        let errors = with_line_errors(&instructions, errors, dir_name);
        if errors.is_empty() {
            return error;
        }
        let shown = agentfile::printable(&located.path.display().to_string());
        format!("{}\n{error}", report(&shown, &errors))
    };
    let locked = match read_lock(&lockfile, context, &reach) {
        Ok(locked) => locked,
        Err(error) => return Err(beside(errors, error)),
    };
    if !errors.is_empty() {
        let errors = with_line_errors(&instructions, errors, dir_name);
        return Ok(Reading {
            findings: found(Level::Error, errors).collect(),
            unread: Vec::new(),
            // `ap lint` and `ap check` stop at these errors before this.
            texts: Texts::default(),
            checked: None,
        });
    }
    let (mut lock, legacy_lock, unread) = match locked {
        ReadLock::Missing => (Lock::default(), false, None),
        ReadLock::Read(lock, format, _) => (*lock, format == lock::Format::Legacy, None),
        ReadLock::Unread(why) => (Lock::default(), false, Some(why)),
    };
    let on_disk = lock.clone();
    // The OS image the layers are built with: the one the lock records for
    // the tier, or for `ap update` the one `ap` pins. The lock keeps the
    // image it records until the build writes it. Without settings,
    // planning fails before it needs one.
    let mut image = Vec::new();
    let mut texts_harness = None;
    let mut texts_version = None;
    if let Ok(settings) = Settings::read(&instructions) {
        texts_harness = Some(settings.agent.harness);
        texts_version = if lock::is_exact(&settings.agent.version) {
            Some(settings.agent.version.clone())
        } else {
            lock.harness
                .as_ref()
                .filter(|locked| locked.harness == settings.agent.harness)
                .map(|locked| locked.version.clone())
        };
        if update {
            lock.forget(&settings.agent);
        } else {
            lock.retain_model(settings.agent.harness, settings.model.as_deref());
        }
        image = match update {
            true => lock::pinned(settings.os),
            false => lock.image(settings.os),
        };
    }
    if let Some(error) = (image.iter()).find_map(|layer| layer.unsupported(Arch::HOST)) {
        let error = agentfile::printable(&format!("{}: {error}", lockfile.display()));
        return Err(beside(Vec::new(), error));
    }
    let mut resolved = Resolved {
        context: context.clone(),
        home: home.to_path_buf(),
        paths: HashMap::new(),
        reach,
        unread: Vec::new(),
        texts: Texts::default(),
    };
    if let Some(unread) = &unread {
        resolved.unread(agent_line(&instructions), unread.clone());
    }
    let cached = Cached {
        lock: &lock,
        unread: unread.as_deref(),
        image: &image,
        cache,
    };
    let lock_unread = unread.is_some();
    let planned = plan(&instructions, &mut resolved, &cached, dir_name);
    let unread: Vec<Finding> =
        found(Level::Warning, std::mem::take(&mut resolved.unread)).collect();
    let mut texts = std::mem::take(&mut resolved.texts);
    texts.harness = texts_harness;
    texts.agent_line = agent_line(&instructions);
    texts.harness_version = texts_version;
    texts.lock_unread = lock_unread;
    if texts.system_unread {
        texts.system.clear();
    }
    let (mut findings, plan): (Vec<Finding>, _) = match planned {
        Ok(mut plan) => {
            let warnings = std::mem::take(&mut plan.warnings);
            (found(Level::Warning, warnings).collect(), Some(plan))
        }
        Err(errors) => (found(Level::Error, errors).collect(), None),
    };
    findings.extend(unread.iter().cloned());
    findings.sort_by_key(|finding| finding.line);
    let checked = plan.map(|plan| Checked {
        instructions,
        lock,
        legacy_lock,
        on_disk,
        image,
        resolved,
        plan,
    });
    Ok(Reading {
        findings,
        unread,
        texts,
        checked,
    })
}

/// Builds the agent, and returns its name, what each layer did, the hosts its
/// servers name, and the digest of the image that `--exe` exported.
fn build(args: &Args) -> Result<(String, Vec<String>), String> {
    let located = locate(args.dir.as_deref())?;
    let (agentfile, context) = (&located.agentfile, &located.context);
    let path = located.path.display().to_string();
    let shown = agentfile::printable(&path);

    let Some(directory) = context.to_str() else {
        return Err(failed(format_args!("{} isn't UTF-8", context.display())));
    };
    let Some(agentfile_path) = agentfile.path().to_str().map(str::to_string) else {
        return Err(failed(format_args!(
            "{} isn't UTF-8",
            agentfile.path().display()
        )));
    };
    let dir_name = &directory_name(context);
    let name = match &args.name {
        Some(name) if !::store::valid_name(name) => {
            return Err(format!("ap: `{name}` isn't a name. {NAME_RULE}"));
        }
        Some(name) => name.clone(),
        None if !::store::valid_name(dir_name) => {
            return Err(failed(format_args!(
                "the directory name `{dir_name}` can't name an agent, so give it a name with `-t <name>`. {NAME_RULE}"
            )));
        }
        None => dir_name.to_string(),
    };
    let exe = (args.exe.as_ref()).map(|exe| match exe {
        Exe::Named => Path::new(&name),
        Exe::At(path) => path,
    });
    let not_exported =
        |path: &Path, error: io::Error| failed(format_args!("{}: {error}", path.display()));
    if let Some(path) = exe {
        if cfg!(target_os = "macos") {
            return Err("ap: `ap build --exe` is not built yet on macOS".to_owned());
        }
        export::check_path(path).map_err(|error| not_exported(path, error))?;
    }
    let places = Places::read()?;
    let (home, root) = (&places.home, &places.root);

    // A message about a line of the Agentfile, with its path and what it
    // quotes escaped as approval prompts escape them. So it stays one line,
    // and nothing a source named can drive your terminal, or pass for a line
    // of the approval prompt that follows.
    let at = |line: usize, message: &dyn fmt::Display| ap::diagnostic_at(&shown, line, message);
    let report = |errors: Vec<Error>| report(&shown, &errors);
    // Prints warnings, or with `--strict` fails on them.
    let strict = args.strict;
    let warn = |warnings: &[Error]| {
        if strict && !warnings.is_empty() {
            return Err(report(warnings.to_vec()));
        }
        for warning in warnings {
            output::eprintln(at(warning.line, &format!("warning: {}", warning.message)));
        }
        Ok(())
    };
    let reading = read(
        &located,
        home,
        places.cache.as_deref(),
        Reach::All,
        args.update,
    )?;
    let (errors, warnings): (Vec<Finding>, Vec<Finding>) =
        (reading.findings.into_iter()).partition(|finding| finding.level == Level::Error);
    let found = |findings: Vec<Finding>| -> Vec<Error> {
        (findings.into_iter())
            .map(|finding| Error::new(finding.line, finding.message))
            .collect()
    };
    let Some(checked) = reading.checked else {
        return Err(report(found(errors)));
    };
    let mut warned = found(warnings);
    warn(&warned)?;
    let Checked {
        instructions,
        mut lock,
        legacy_lock,
        on_disk,
        image,
        mut resolved,
        plan: first,
    } = checked;

    let settings = Settings::read(&instructions).map_err(report)?;
    let agent_line = agent_line(&instructions);
    if exe.is_some() {
        let harness = settings.agent.harness;
        if ap::adapter::proprietary(harness) {
            let name = ap::adapter::name(harness);
            let message = format!("exporting an agent with {name} is not built yet");
            return Err(at(agent_line, &message));
        }
        if let Some(line) = line_of(&instructions, "SEAL") {
            let seal = label(&instructions, line);
            let message = format!("exporting an agent with `{seal}` is not built yet");
            return Err(at(line, &message));
        }
    }

    let agents = ::store::Agents::new(root);
    let layers = ::store::Layers::new(root);
    let runs = ::store::Runs::new(root);
    let old = match agents.get(&name) {
        Ok(Some(old)) => Some(old),
        Ok(None) => {
            super::rm::check_left_state(root, &runs, &name)
                .map_err(|error| format!("ap: {error}"))?;
            None
        }
        // Recording the agent replaces it, and then warns.
        Err(_) if args.replace => None,
        Err(error) => {
            return Err(failed(format_args!(
                "{error}. Build with `--replace` to replace the record"
            )));
        }
    };
    if let Some(old) = &old
        && old.directory != directory
        && !args.replace
    {
        return Err(failed(format_args!(
            "agent {name} was built from {}, not {directory}. If you moved it, build with `--replace` to take over the name",
            old.directory
        )));
    }
    // The grants come from the resolutions the layers are made from, so a
    // path that changes on the host can't put what you didn't approve in a
    // layer.
    let mut grants =
        ap::approval::grants(&instructions, |text| resolved.get(text)).map_err(report)?;
    // A source that the lock says needed your git credentials needs them
    // again, so you approve them before anything is fetched. Another
    // repository, which a marketplace that isn't in the download cache names,
    // is found only once that is fetched, and is approved then.
    let mut elsewhere = first.elsewhere;
    let named: Vec<String> = (remotes(&instructions).into_iter())
        .chain(elsewhere.iter().cloned())
        .map(|line| line.remote.repository)
        .collect();
    for locked in &lock.sources {
        if locked.credentials && named.contains(&locked.repository) {
            grants.credential(&locked.repository);
        }
    }
    let approver = ap::approval::Approver::from(args.approve.as_deref());
    let approvals = ::store::Approvals::new(root);
    let mut approving = Approving {
        approvals: &approvals,
        agentfile: agentfile.path(),
        shown: path,
        approver,
        grants,
    };
    approving.approve()?;
    // `ap update` seals each value again, so it knows of no earlier one.
    let seals = seal(
        &instructions,
        &places,
        old.as_ref().filter(|_| !args.update),
        &layers,
        &at,
    )?;

    // A run checks that each share source is still what it was.
    let mut kinds: Vec<::store::Kind> = Vec::new();
    for share in Files::read(&instructions).map_err(report)?.share {
        if kinds.iter().any(|kind| kind.source == share.source) {
            continue;
        }
        let directory = resolved
            .get(&share.source)
            .and_then(|host| host.is_dir())
            .map_err(|error| at(share.line, &error))?;
        kinds.push(::store::Kind {
            source: share.source,
            directory,
        });
    }

    // The layers of the agent's last build, if that was at the same level.
    let settled = match old {
        Some(old) if recorded_level(&old) == Some(settings.compression.level()) => {
            old.stored_layers().cloned().collect()
        }
        _ => Vec::new(),
    };
    let agent = settings.agent;
    let cache = places.cache()?;
    lock::clean(cache);
    let lock_path = context.join("Agentfile.lock");
    let settle = |elsewhere: &[RemoteLine], whole, lock: &Lock, approving: &mut Approving| {
        let remotes = remotes(&instructions);
        let harness = agent.harness;
        settle_sources(remotes, elsewhere, whole, harness, lock, cache, approving).map_err(
            |(line, error)| match line {
                Some(line) => at(line, &error),
                None => error,
            },
        )
    };
    let whole = first.left_out.is_none();
    let sources = settle(&elsewhere, whole, &lock, &mut approving)?;
    let sources_settled = sources != lock.sources;
    lock.sources = sources;
    let harness_settled = lock::settle(
        &mut lock,
        &agent,
        &Client::new(),
        &lock::ORIGINS,
        cache,
        |locked| {
            stored(&agents, &layers, &harness_key(locked), BASE_LEVEL, &[])
                .is_ok_and(|found| found.is_some())
        },
    )
    .map_err(|error| at(agent_line, &error))?;
    // Whether either differs from the lock the first plan used, which for `ap
    // update` holds no source, and no harness from a channel.
    let plan_stale = sources_settled || harness_settled;
    // A layer can capture the lockfile, so it is written before the layers
    // are planned, and put back if the build fails, as when the store can't
    // get the OS image it records. What was resolved stays, so that the next
    // build doesn't resolve it again.
    let resolved_again = lock.harness != on_disk.harness || lock.sources != on_disk.sources;
    let os_changed = lock.os != image;
    let model_dropped = lock.model != on_disk.model;
    lock.os = image.clone();
    let mut lockfile = Lockfile {
        path: &lock_path,
        context,
        known: on_disk,
        model: (!args.update).then_some((agent.harness, settings.model.as_deref())),
        before: None,
    };
    let rewritten = resolved_again || os_changed || legacy_lock || model_dropped;
    if rewritten {
        lockfile.write(&mut lock, resolved_again)?;
    }
    if let Some(error) = lock
        .harness
        .as_ref()
        .and_then(|locked| ap::adapter::unsupported(locked.harness, &locked.version))
    {
        return Err(at(agent_line, &error));
    }
    if let Some(warning) = effort_warning(&instructions, &lock) {
        warn(&[warning])?;
    }
    if let Some(warning) = mode_warning(&instructions, &lock) {
        warn(&[warning])?;
    }

    // A changed lock plans the layers again, with the harness it locks and
    // the lockfile as it is now, and so does a plan that left out a remote
    // `SKILL`, `PLUGIN`, or `MCP` that only now is in the download cache.
    let mut planned =
        (!rewritten && !plan_stale && whole).then_some((first.layers, first.prompted, first.hints));
    let mut use_cache = true;
    let (built, mut lines, hints) = loop {
        // The first try uses the planned layers. A retry plans them again.
        let (mut current, prompted, hints) = match planned.take() {
            Some(current) => current,
            None => {
                let cached = Cached {
                    lock: &lock,
                    unread: None,
                    image: &image,
                    cache: Some(cache),
                };
                let again =
                    plan(&instructions, &mut resolved, &cached, dir_name).map_err(report)?;
                // Every source is settled now, so nothing is left out.
                if let Some(line) = again.left_out {
                    let missing =
                        "the download cache doesn't hold the commit that was just fetched";
                    return Err(at(line, &missing));
                }
                elsewhere = again.elsewhere;
                // What was left out can warn only now. A plugin can warn
                // hundreds of thousands of times, so each is looked up once.
                let seen: HashSet<(usize, &str)> = (warned.iter())
                    .map(|warning| (warning.line, &*warning.message))
                    .collect();
                let new: Vec<Error> = (again.warnings.into_iter())
                    .filter(|warning| !seen.contains(&(warning.line, &*warning.message)))
                    .collect();
                warn(&new)?;
                warned.extend(new);
                (again.layers, again.prompted, again.hints)
            }
        };
        current.extend((seals.iter()).map(|(line, sealed)| Planned {
            line: *line,
            label: label(&instructions, *line),
            key: sealed_key(&sealed.ciphertext),
            level: settings.compression.level(),
            content: Content::Image(sealed.ciphertext.clone()),
        }));
        // Text stays in the layers. Only that there is a prompt is kept, which
        // makes a run headless.
        let declared: Vec<::store::Declared> = instructions
            .iter()
            .filter(|instruction| {
                instruction.text.is_none() || (instruction.name == "PROMPT" && prompted)
            })
            .map(|instruction| ::store::Declared {
                name: instruction.name.clone(),
                arguments: match instruction.text {
                    Some(_) => Vec::new(),
                    None => instruction.arguments.clone(),
                },
            })
            .collect();

        let made = make_layers(
            &agents,
            &layers,
            current,
            use_cache.then_some(settled.as_slice()),
            &mut approving,
            &report,
        )?;
        // A locked source whose layer only now needed your git credentials.
        let mut needed = Vec::new();
        for locked in &mut lock.sources {
            if !locked.credentials && approving.needs(&locked.repository) {
                locked.credentials = true;
                needed.push(locked.repository.clone());
            }
        }
        if !needed.is_empty() {
            // Any but a `REPO` from it was read from a fetch without them, so
            // it is fetched again with them, and the layers are planned
            // again. So are they when one can hold the lockfile.
            let read = |line: &RemoteLine| line.read && needed.contains(&line.remote.repository);
            let fetch = (remotes(&instructions).iter().chain(&elsewhere)).any(read);
            if fetch {
                lock.sources = settle(&elsewhere, true, &lock, &mut approving)?;
            }
            lockfile.write(&mut lock, false)?;
            if fetch || resolved.reads(&lock_path) {
                continue;
            }
        }
        // Until the record names them, no other `ap` frees the layers that
        // this puts.
        let held = layers.hold().map_err(|error| format!("ap: {error}"))?;
        let (mut built, lines) = keep_layers(&layers, made)?;
        let sealed = built.split_off(built.len() - seals.len());
        let agent = ::store::Agent {
            name: name.clone(),
            edition: ap::store::SUPPORTED_EDITION,
            directory: directory.to_string(),
            directory_id: Some(located.context_id.clone()),
            agentfile: agentfile_path.clone(),
            layers: built,
            sealed: (sealed.into_iter().zip(&seals))
                .map(|(layer, (_, sealed))| ::store::Sealed {
                    layer,
                    hash: sealed.hash.clone(),
                })
                .collect(),
            kinds: kinds.clone(),
            declared,
        };
        // A build that put no layer leaves an unchanged record as it is. The
        // record is read again, because another `ap` may have changed it.
        let unchanged =
            || (agents.get(&name)).is_ok_and(|current| current.as_ref() == Some(&agent));
        if lines.iter().all(|line| line.starts_with("hit ")) && unchanged() {
            break (agent, lines, hints);
        }
        // Moved before the record changes, so a build that is killed in
        // between moves the rest when it runs again. `ap apply` and the
        // others that change pending changes wait, as this waits for them.
        let (_held, agent_lock) = match args.replace {
            true => super::rm::hold(&runs, &agents, &name)?,
            false => (None, agents.lock(&name).map_err(|e| format!("ap: {e}"))?),
        };
        let before = |old: Option<&Path>| {
            let Some(old) = old else {
                return super::rm::remove_left_state(root, &runs, &name).map_err(io::Error::other);
            };
            let new = Path::new(directory);
            ap::store::move_sessions(root, &name, old, new)
                .and_then(|()| runs.move_pending(&name, old, new))
                // Never `NotFound`, which says that a layer is gone.
                .map_err(|error| {
                    io::Error::other(agentfile::printable(&format!(
                        "can't move the history and pending changes of {name} from {}: {error}",
                        old.display()
                    )))
                })
        };
        match agents.record_moving(&agent_lock, &agent, args.replace, Some(held), before) {
            Ok(recorded) => {
                if let Some(error) = recorded.replaced {
                    let warning = ap::store::warning(format_args!(
                        "{error}, so this build replaced the record. If you moved the agent's \
                         directory, its history and pending changes stay with the old one"
                    ));
                    output::eprintln(format_args!("ap: {warning}"));
                }
                super::rm::warn_not_freed(&recorded.unreadable);
                break (agent, lines, hints);
            }
            // Another `ap` freed a layer this build found. Put every layer.
            Err(error) if error.kind() == io::ErrorKind::NotFound && use_cache => {
                use_cache = false;
            }
            // Another build took the name, from the directory this names.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(failed(error));
            }
            // This can list runs, a line each.
            Err(error) => return Err(format!("ap: {error}")),
        }
    };
    lockfile.before = None;
    lines.extend(hints);
    if let Some(path) = exe {
        export(root, &built, path).map_err(|error| not_exported(path, error))?;
        lines.push(format!("image {}", ap::store::image_digest(&built)?));
    }
    Ok((name, lines))
}

/// Exports `agent` to `path`, with the kernel that its runs boot.
fn export(root: &Path, agent: &::store::Agent, path: &Path) -> io::Result<()> {
    let store = ap::store::Store::from_env()?;
    let kernel = fetch::fetch(&store, &Client::new(), &fetch::kernel())?;
    export::write(root, agent, &kernel, path)
}

const NAME_RULE: &str = "A name is 1 to 63 lowercase letters, digits, and `-`, starting and ending with a letter or digit";

/// Writes the lockfile as a build goes on. Dropping it puts back what the
/// writes replaced, unless something else changed the file since the last one,
/// or the build is done and took that away.
struct Lockfile<'a> {
    path: &'a Path,
    context: &'a Path,
    /// What the file held when the build last read or wrote it.
    known: Lock,
    /// The harness and the `MODEL` whose recorded model a build keeps, or
    /// `None` for `ap update`, which keeps none.
    model: Option<(Harness, Option<&'a str>)>,
    /// The text to put back, and the text that the last write left.
    before: Option<(String, String)>,
}

impl Lockfile<'_> {
    /// Writes `lock`, which takes the model that the file holds by now,
    /// because a session can record one at any time. Fails, and leaves the
    /// file, if something else changed a pin there since the build knew it.
    /// With `resolved_again`, the first write puts back only the OS image.
    fn write(&mut self, lock: &mut Lock, resolved_again: bool) -> Result<(), String> {
        let (mut now, found) = match read_lock(self.path, self.context, &Reach::All)? {
            ReadLock::Read(now, _, text) => (*now, text),
            ReadLock::Missing | ReadLock::Unread(_) => (Lock::default(), String::new()),
        };
        if !lock.replaces(&now, &self.known) {
            return Err(failed(format_args!(
                "{}: its pins changed while this ran, so the file stays as it is, and nothing was built. Run the command again",
                self.path.display()
            )));
        }
        match self.model {
            Some((harness, configured)) => {
                now.retain_model(harness, configured);
            }
            None => now.model = None,
        }
        lock.model = now.model;
        let text = lock.text();
        lock::write(self.path, &text).map_err(failed)?;
        let before = match self.before.take() {
            Some((before, written)) if written == found => before,
            None if resolved_again => {
                let os = now.os;
                Lock { os, ..lock.clone() }.text()
            }
            // The first write, or a session recorded its model since.
            _ => found,
        };
        self.before = Some((before, text));
        self.known = lock.clone();
        Ok(())
    }
}

impl Drop for Lockfile<'_> {
    fn drop(&mut self) {
        if let Some((before, written)) = &self.before
            && let Ok(ReadLock::Read(_, _, now)) = read_lock(self.path, self.context, &Reach::All)
            && now == *written
        {
            // The build already failed, and says why.
            let _ = lock::write(self.path, before);
        }
    }
}

/// Asks you to approve your git credentials for a source whose remote asks
/// for them, and keeps the grants you approved.
struct Approving<'a> {
    approvals: &'a ::store::Approvals,
    /// The Agentfile's canonical path.
    agentfile: &'a Path,
    /// The Agentfile's path, which the approval prompt escapes itself.
    shown: String,
    approver: ap::approval::Approver<'a>,
    /// The grants to approve, with each source that needs your credentials.
    grants: Grants,
}

impl Approving<'_> {
    /// Makes sure you approved the grants, as `ap::approval::approve` does.
    fn approve(&self) -> Result<(), String> {
        ap::approval::approve(
            self.approvals,
            self.agentfile,
            &self.shown,
            &self.grants,
            self.approver,
        )
    }

    /// Runs `attempt` without credentials, and when the remote asks for
    /// them, once more with yours, once you approve them for `repository`.
    /// It returns what the last attempt returned, or a message when you
    /// don't approve them.
    fn anonymous_first<T>(
        &mut self,
        repository: &str,
        attempt: impl Fn(Credentials) -> io::Result<T>,
    ) -> Result<io::Result<T>, String> {
        match attempt(Credentials::Off) {
            Err(error) if source::needs_credentials(&error) => {}
            done => return Ok(done),
        }
        if self.grants.credential(repository) {
            self.approve()?;
        }
        Ok(attempt(Credentials::Yours))
    }

    /// Fetches `commit` from `repository` into the download cache `cache`,
    /// without its history, as [`Approving::anonymous_first`] does unless it
    /// is known to need your credentials.
    fn fetch(
        &mut self,
        repository: &str,
        commit: &::git::Id,
        cache: &Path,
    ) -> Result<io::Result<PathBuf>, String> {
        let fetch = |credentials| source::fetch(repository, commit, false, cache, credentials);
        match self.needs(repository) {
            true => Ok(fetch(Credentials::Yours)),
            false => self.anonymous_first(repository, fetch),
        }
    }

    /// Whether the source with `repository` needs your git credentials.
    fn needs(&self, repository: &str) -> bool {
        self.grants.credentials.iter().any(|it| it == repository)
    }
}

/// What putting one layer in the store takes.
enum Made {
    /// The store has the layer with this digest.
    Hit(String),
    /// A layer to keep in the store.
    Written(::store::WrittenLayer),
    /// An OS image's layer, to download at a zstd level unless the store
    /// has it.
    Fetch(lock::Image, i8),
}

/// Writes each layer, unless [`stored`] finds it, and returns each one's key
/// and label, with what putting it in the store takes. With no `settled`, it
/// writes every layer. [`keep_layers`] downloads and keeps them, so a layer
/// that can't be made leaves the store as it was, and its error names its
/// line. A `REPO` fetched to make its image asks `approving` for your git
/// credentials if it needs them.
fn make_layers(
    agents: &::store::Agents,
    layers: &::store::Layers,
    planned: Vec<Planned>,
    settled: Option<&[::store::Layer]>,
    approving: &mut Approving,
    report: &dyn Fn(Vec<Error>) -> String,
) -> Result<Vec<(String, String, Made)>, String> {
    let io = |error: io::Error| format!("ap: {error}");
    let mut made = Vec::new();
    let mut errors = Vec::new();
    for layer in planned {
        let (line, label, mut key, level) = (layer.line, layer.label, layer.key, layer.level);
        let content = match layer.content {
            Content::Fetch(pin) => {
                made.push((key, label, Made::Fetch(pin, level)));
                continue;
            }
            content => content,
        };
        if let Some(settled) = settled
            && let Some(digest) = stored(agents, layers, &key, level, settled).map_err(io)?
        {
            made.push((key, label, Made::Hit(digest)));
            continue;
        }
        // Once a layer has failed, the rest are made only for their errors.
        let write = |image: Vec<u8>| match errors.is_empty() {
            true => layers.write(&image, level).map(Some),
            false => Ok(None),
        };
        // The layer's own error, or else what writing it into the store
        // gave, which ends the build at once.
        let written = match content {
            Content::Add(add) => match errors.is_empty() {
                true => stream(layers, level, |out| add.write(out)).map(|made| made.map(Some)),
                false => add.write(&mut io::sink()).map(|()| Ok(None)),
            },
            Content::Skills(skills) => skills.image().map(write),
            Content::Image(image) => Ok(write(image)),
            Content::Harness(locked, path) => {
                harness(&locked, &path, layers, level).map(|written| written.map(Some))
            }
            Content::Repo(mut repo, cache) => {
                let commit = &repo.resolved.commit;
                let fetched = match &mut repo.upstream {
                    Upstream::Local(_) => Ok(PathBuf::new()),
                    Upstream::Remote { url, credentials } => {
                        let fetched = approving.anonymous_first(url, |with| {
                            source::fetch(url, commit, repo.history, &cache, with)
                        })?;
                        // What your credentials fetched has a layer of its own.
                        *credentials |= approving.needs(url);
                        fetched
                    }
                };
                key = repo.key();
                fetched
                    .and_then(|fetched| repo.image(&fetched))
                    .map_err(|error| source::named(&repo.upstream.to_string(), error))
                    .map(write)
            }
            Content::Fetch(_) => unreachable!("a fetch was made above"),
        };
        match written {
            Ok(written) => {
                if let Some(written) = written.map_err(io)? {
                    made.push((key, label, Made::Written(written)));
                }
            }
            Err(error) => errors.push(Error::new(line, error.to_string())),
        }
    }
    if !errors.is_empty() {
        return Err(report(errors));
    }
    Ok(made)
}

/// Puts each layer that [`make_layers`] made in the store, and returns the
/// agent's layers with a line for each. Every download comes before any
/// written layer is kept.
fn keep_layers(
    layers: &::store::Layers,
    made: Vec<(String, String, Made)>,
) -> Result<(Vec<::store::Layer>, Vec<String>), String> {
    let mut built = Vec::new();
    let mut lines = Vec::new();
    let client = Client::new();
    let mut keep = Vec::new();
    for (key, label, content) in made {
        let (status, digest) = match content {
            Made::Hit(digest) => ("hit", digest),
            Made::Fetch(image, level) => {
                let url = image.url(Arch::HOST);
                let pin = Pin {
                    url: &url,
                    sha256: image.own(),
                };
                let fetched = fetch::layer(layers, &client, &pin, level)
                    .map_err(|error| format!("ap: {label}: {error}"))?;
                (
                    if fetched { "fetched" } else { "hit" },
                    pin.sha256.to_string(),
                )
            }
            Made::Written(written) => {
                keep.push((built.len(), written));
                ("built", String::new())
            }
        };
        lines.push(format!("{status} {label}"));
        built.push(::store::Layer {
            key,
            digest,
            instruction: label,
        });
    }
    for (index, written) in keep {
        built[index].digest = written.keep().map_err(|error| format!("ap: {error}"))?;
    }
    Ok((built, lines))
}

/// The `COMPRESSION` level that `old` was built at, or `None` if this `ap`
/// can't read its settings.
fn recorded_level(old: &::store::Agent) -> Option<i8> {
    let settings = Settings::read(&ap::store::declared(old).ok()?).ok()?;
    Some(settings.compression.level())
}

/// The digest of the layer an agent recorded with `key`, if the store keeps
/// it at `level`, or at any level if it is one of the `settled` layers, which
/// this agent's last build recorded at `level`. Agents at other levels can
/// share a layer, and the last to put it set its level. Later builds leave it
/// there, or they would undo each other forever.
fn stored(
    agents: &::store::Agents,
    layers: &::store::Layers,
    key: &str,
    level: i8,
    settled: &[::store::Layer],
) -> io::Result<Option<String>> {
    let Some(digest) = agents.layer(key)? else {
        return Ok(None);
    };
    let settled = settled.iter().any(|layer| layer.key == key);
    let kept = layers.level(&digest)?;
    Ok(kept
        .is_some_and(|kept| kept == level || settled)
        .then_some(digest))
}

/// Each host path a build resolved, by its text, so that approval and every
/// plan of the layers use the same resolution. A layer opens its path
/// without following a symlink swapped in since. It also holds how far
/// reading goes beyond the build context, and what reading didn't reach.
struct Resolved {
    context: PathBuf,
    home: PathBuf,
    paths: HashMap<String, Result<HostPath, String>>,
    reach: Reach,
    /// A `not checked` warning for each thing that reading didn't reach.
    unread: Vec<Error>,
    /// What `ap lint`'s rules read.
    texts: Texts,
}

impl Resolved {
    /// Resolves `text` as [`HostPath::resolve`] does, the first time only.
    fn get(&mut self, text: &str) -> io::Result<HostPath> {
        let (context, home) = (&self.context, &self.home);
        let resolved = self.paths.entry(text.to_string()).or_insert_with(|| {
            HostPath::resolve(text, context, home).map_err(|error| error.to_string())
        });
        resolved.clone().map_err(io::Error::other)
    }

    /// Whether `path` is, or is inside, a host path that a line names.
    fn reads(&self, path: &Path) -> bool {
        (self.paths.values().flatten()).any(|host| path.starts_with(host.path()))
    }

    /// Resolves `text` as [`Resolved::get`] does, for the instruction on
    /// `line` to read, or `None` when the reach doesn't read the path. Then
    /// the path gets its `not checked` warning.
    fn read(&mut self, text: &str, line: usize) -> Option<io::Result<HostPath>> {
        let host = self.get(text);
        if let Ok(host) = &host
            && !self.reach.path(host)
        {
            let message = format!(
                "not checked: {} is outside the build context, and the Agentfile's approval doesn't cover it. Run `ap build` to approve it",
                host.path().display()
            );
            self.unread(line, message);
            return None;
        }
        Some(host)
    }

    /// Keeps the `not checked` warning `message` for the instruction on
    /// `line`, once, on the first line that needs it. Reading as `ap build`
    /// does keeps none, because the build fetches what isn't there.
    fn unread(&mut self, line: usize, message: String) {
        if let Reach::All = self.reach {
            return;
        }
        match self.unread.iter_mut().find(|kept| kept.message == message) {
            Some(kept) => kept.line = kept.line.min(line),
            None => self.unread.push(Error::new(line, message)),
        }
    }

    /// Records a `not checked` warning and returns `true` when `error` is a
    /// byte-limit refusal from a limited read.
    fn past_size(&mut self, line: usize, error: &io::Error) -> bool {
        match add::past_size(error) {
            Some(why) => {
                self.unread(line, format!("not checked: {why}"));
                true
            }
            None => false,
        }
    }

    /// The most bytes of a file to read: unlimited as `ap build` reads, and
    /// [`lint::MAX_FILE`] as `ap lint` reads.
    fn limit(&self) -> Option<usize> {
        self.reach.limit()
    }

    /// Keeps the errors `found`, which stopped the reading of what an `ap
    /// lint` rule reads. Reading as `ap build` does keeps none.
    fn stopped(&mut self, found: &[Error]) {
        if !matches!(self.reach, Reach::All) {
            push_errors(&mut self.texts.errors, found);
        }
    }

    /// Keeps each of the skills in `texts`, from the instruction on `line`,
    /// that `harness` takes, by the name it shows for one of `plugin`, or for
    /// one that `SKILL` installs. Reading as `ap build` does keeps none.
    fn skills(
        &mut self,
        line: usize,
        harness: Harness,
        plugin: Option<&str>,
        texts: &[(String, Vec<u8>)],
    ) {
        if let Reach::All = self.reach {
            return;
        }
        for (name, text) in texts {
            // The harness never loads this one, which `ap build` reports.
            if add::too_long(harness, plugin.is_some(), text.len()).is_some()
                || ap::adapter::unloaded(harness, plugin, name).is_some()
            {
                continue;
            }
            let name = match plugin {
                Some(plugin) => ap::adapter::shown(harness, plugin, Kind::Skill, name),
                None => name.clone(),
            };
            self.texts.skills.push(SkillText {
                line,
                name,
                text: text.clone(),
            });
        }
    }

    /// Keeps additional errors `found` that stop `ap lint --cost` (without
    /// changing plain `ap lint`).
    fn cost_stopped(&mut self, found: &[Error]) {
        if !matches!(self.reach, Reach::All) {
            push_errors(&mut self.texts.cost.errors, found);
        }
    }

    /// Records a `SKILL`, `MCP`, or `PLUGIN` source that was not checked, for
    /// `ap lint --cost`.
    fn cost_not_checked(&mut self, line: usize, kind: &'static str, source: &str) {
        if let Reach::All = self.reach {
            return;
        }
        self.texts.cost.not_checked.push(NotCheckedSource {
            line,
            kind,
            source: source.to_owned(),
        });
    }
}

fn push_errors(target: &mut Vec<Finding>, found: &[Error]) {
    target.extend(found.iter().map(|error| Finding {
        line: error.line,
        level: Level::Error,
        message: error.message.clone(),
    }));
}

/// Parses `(description, body_bytes)` from a command's Markdown bytes, keeping
/// `manifest_desc` when set.
fn parse_command_markdown(raw: &[u8], manifest_desc: Option<&str>) -> (Option<String>, usize) {
    let desc = manifest_desc
        .map(str::to_owned)
        .or_else(|| extensions::skill::description(raw).map(|text| text.trim().to_owned()))
        .filter(|desc| !desc.is_empty());
    (desc, raw.len() - extensions::skill::body(raw))
}

/// Computes `(description, body)` for a plugin command, whose file is in
/// `files`.
fn command_cost(
    files: &BTreeMap<String, Vec<u8>>,
    command: &extensions::plugin::Command,
) -> (Option<String>, ComponentBody) {
    let raw = match &command.body {
        extensions::plugin::Body::Inline(text) => text.as_bytes(),
        extensions::plugin::Body::File(file, _) => {
            let Some(bytes) = files.get(file) else {
                return (command.description.clone(), ComponentBody::Unreadable);
            };
            bytes
        }
    };
    let (desc, body_bytes) = parse_command_markdown(raw, command.description.as_deref());
    (desc, ComponentBody::Bytes(body_bytes))
}

/// Computes the body byte length of a plugin subagent, whose file is in
/// `files`, after its front matter.
fn agent_body(
    files: &BTreeMap<String, Vec<u8>>,
    agent: &extensions::plugin::Agent,
) -> ComponentBody {
    let Some(bytes) = files.get(&agent.file) else {
        return ComponentBody::Unreadable;
    };
    ComponentBody::Bytes(bytes.len().saturating_sub(agent.body))
}

/// The directory that a remote source names, whatever its ref: the URL of its
/// repository, and then its subdirectory.
fn remote_directory(remote: &agentfile::Remote) -> String {
    match &remote.subdirectory {
        Some(subdirectory) => format!("{}/{subdirectory}", remote.repository),
        None => remote.repository.clone(),
    }
}

/// The source of an `MCP` line, as text that no two different ones share: a
/// local one as written, or a remote one's repository, subdirectory, and ref,
/// each after its length, because each can hold any separator.
fn whole_source(source: &Source) -> String {
    match source {
        Source::Local(path) => path.clone(),
        Source::Remote(remote) => {
            let subdirectory = remote.subdirectory.as_deref().unwrap_or_default();
            let reference = remote.reference.as_deref().unwrap_or(source::DEFAULT);
            [&remote.repository, subdirectory, reference]
                .map(|part| format!("{}:{part}", part.len()))
                .concat()
        }
    }
}

/// The name of a directory for the `MCP` source `source`: the first 16 hex
/// digits of its SHA-256.
fn source_id(source: &str) -> String {
    ::store::sha256(source.as_bytes())[..16].to_owned()
}

/// Formats a remote source for messages, and for a `not checked` row in `ap
/// lint --cost`.
fn remote_source(remote: &agentfile::Remote) -> String {
    let mut out = remote_directory(remote);
    if let Some(reference) = &remote.reference {
        out.push('@');
        out.push_str(reference);
    }
    out
}

/// What the lock pins for `remote`, the source of the `kind` on `line`, and
/// the fetch of its commit in the download cache, for what is read from
/// there. `ap build` fetches what isn't there after approval, and plans
/// again, so then `left_out` is the first such line. `None` comes with a `not
/// checked` warning.
fn fetched<'a>(
    resolved: &mut Resolved,
    cached: &Cached<'a>,
    left_out: &mut Option<usize>,
    line: usize,
    kind: &'static str,
    remote: &agentfile::Remote,
) -> Option<(&'a lock::Source, PathBuf)> {
    let repository = &remote.repository;
    let reference = remote.reference.as_deref().unwrap_or(source::DEFAULT);
    let Some(locked) = cached.lock.source(repository, reference) else {
        left_out.get_or_insert(line);
        let message = match (cached.unread, &remote.reference) {
            (Some(unread), _) => unread.to_string(),
            (None, Some(reference)) => format!(
                "not checked: Agentfile.lock doesn't pin {repository}@{reference}. Run `ap build` to fetch it"
            ),
            (None, None) => format!(
                "not checked: Agentfile.lock doesn't pin {repository}. Run `ap build` to fetch it"
            ),
        };
        resolved.unread(line, message);
        resolved.cost_not_checked(line, kind, &remote_source(remote));
        return None;
    };
    if locked.credentials && !resolved.reach.credentials(repository) {
        resolved.unread(
            line,
            format!(
                "not checked: {repository} needs your git credentials, and the Agentfile's approval doesn't cover them. Run `ap build` to approve them"
            ),
        );
        resolved.cost_not_checked(line, kind, &remote_source(remote));
        return None;
    }
    let credentials = match locked.credentials {
        true => Credentials::Yours,
        false => Credentials::Off,
    };
    let commit = &locked.resolved.commit;
    let fetched = (cached.cache)
        .and_then(|cache| source::cached(repository, commit, false, cache, credentials));
    if fetched.is_none() {
        left_out.get_or_insert(line);
        // With no download cache, the harness fails the plan.
        if cached.cache.is_some() {
            resolved.unread(
                line,
                format!(
                    "not checked: the download cache doesn't hold {repository} at {commit}. Run `ap build` to fetch it"
                ),
            );
            resolved.cost_not_checked(line, kind, &remote_source(remote));
        }
    }
    Some((locked, fetched?))
}

/// Checks each `PERMISSIONS` rule against the guest paths of `shares`,
/// each with whether it is a directory, its mode, and its canonical host path,
/// and of the persisted state, as a run places it, by SPEC.md's PERMISSIONS.
/// A build can't know a run's `--share`, so a relative rule resolves against
/// the working directory the Agentfile gives, which depends on the guest paths
/// of its `repos` too.
fn check_rules(
    instructions: &[Instruction],
    files: &Files,
    shares: &[(String, bool, ShareMode, PathBuf)],
    repos: &[&str],
) -> Result<Vec<Error>, Vec<Error>> {
    if files.permissions.is_empty() {
        return Ok(Vec::new());
    }
    let persisted = persisted_paths(instructions, files);
    let directory = super::run::working_directory(
        files.workdir.as_ref(),
        (shares.iter())
            .map(|(path, directory, _, _)| (path.as_str(), *directory))
            .chain(repos.iter().map(|repo| (*repo, true))),
    );
    let share_targets: Vec<ShareTarget> = shares
        .iter()
        .map(|(path, directory, mode, host)| ShareTarget {
            path,
            directory: *directory,
            mode: *mode,
            host,
        })
        .collect();
    super::run::check_permissions(&files.permissions, &directory, &share_targets, &persisted)
}

/// The guest path of each persisted state that `instructions`, which hold
/// `files`, can ask for. An `AGENT`, a `PERSIST`, or an `AUTH` that can't be
/// read may be meant as any, and any line of a repeated one may be the one
/// that stays.
fn persisted_paths(instructions: &[Instruction], files: &Files) -> Vec<&'static str> {
    let any_state = lines_of(instructions, "PERSIST").count() > files.persist.len();
    let kept =
        |state: State| any_state || (files.persist.iter()).any(|persist| persist.state == state);
    let login = lines_of(instructions, "AUTH").any(|auth| {
        Secrets::read(std::slice::from_ref(auth))
            .map_or(true, |secrets| secrets.auth == Some(Auth::Login))
    });
    let agents: Option<Vec<Harness>> = lines_of(instructions, "AGENT")
        .map(|line| Some(agent(line)?.harness))
        .collect();
    let harnesses = match agents {
        Some(named) if !named.is_empty() => named,
        _ => Harness::ALL.to_vec(),
    };
    (harnesses.into_iter())
        .flat_map(|harness| {
            // OpenCode's sessions are in its sign-in, so they need the
            // `AUTH login` that the error of their line asks for.
            let login = login || harness == Harness::OpenCode && kept(State::Sessions);
            ap::adapter::persisted(harness, login, kept(State::Sessions), kept(State::Home)).0
        })
        .map(|kept| kept.path)
        .collect()
}

/// The error of each `PERMISSIONS` rule that is outside every share and
/// persisted state, whatever each share is on the host, and whatever a line
/// that can't be read is meant to say. [`check_rules`] checks the others.
fn outside_rules(instructions: &[Instruction], files: &Files, dir_name: &str) -> Vec<Error> {
    if files.permissions.is_empty() {
        return Vec::new();
    }
    // Each line is read alone, so that one that overlaps another has a path.
    let placed = |name| -> Option<Vec<String>> {
        lines_of(instructions, name)
            .map(|line| {
                let paths = GuestPath::read(std::slice::from_ref(line), dir_name).ok()?;
                paths.into_iter().next().map(|placed| placed.path)
            })
            .collect()
    };
    let Some(shares) = placed("SHARE") else {
        return Vec::new();
    };
    // Without `WORKDIR`, an only directory is the working directory. A share
    // may be a file, and two of `REPO` leave no only one.
    let count = |name| lines_of(instructions, name).count();
    let repos = match (count("WORKDIR"), count("REPO")) {
        (0, 0 | 1) => placed("REPO").filter(|_| shares.is_empty()),
        (0, _) => Some(Vec::new()),
        (1, _) if files.workdir.is_some() => Some(Vec::new()),
        _ => None,
    };
    let directory = repos.map(|repos| {
        super::run::working_directory(
            files.workdir.as_ref(),
            repos.iter().map(|repo| (repo.as_str(), true)),
        )
    });
    let mut covered = persisted_paths(instructions, files);
    covered.extend(shares.iter().map(String::as_str));
    super::run::outside_rules(&files.permissions, directory.as_deref(), &covered)
}

/// What the lockfile pins, and the download cache that holds it.
struct Cached<'a> {
    lock: &'a Lock,
    /// The `not checked` warning of a lockfile that wasn't read, which
    /// stands for each source it would pin.
    unread: Option<&'a str>,
    /// The layers of the OS image to build with, lowest first.
    image: &'a [lock::Image],
    /// `None` when there is no place for the cache.
    cache: Option<&'a Path>,
}

/// Whether [`read_lock`] read the lockfile, found none, or skipped it with a
/// `not checked` warning.
enum ReadLock {
    Missing,
    /// The lock, its format, and the text that holds them.
    Read(Box<Lock>, lock::Format, String),
    Unread(String),
}

/// Reads the lockfile at `path`, which errors show, through its canonical path
/// in `context`, or returns [`ReadLock::Unread`] when `reach` doesn't read it
/// or the file is past [`lint::MAX_FILE`]. A missing lockfile pins nothing.
fn read_lock(path: &Path, context: &Path, reach: &Reach) -> Result<ReadLock, String> {
    let shown = path.display();
    let name = path.file_name().unwrap_or_default();
    let host = match HostPath::resolve(&name.to_string_lossy(), context, Path::new("/")) {
        Ok(host) => host,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ReadLock::Missing);
        }
        Err(error) => return Err(failed(format_args!("{shown}: {error}"))),
    };
    if !reach.path(&host) {
        return Ok(ReadLock::Unread(
            "not checked: Agentfile.lock links outside the build context, so nothing it pins was read"
                .to_string(),
        ));
    }
    let bytes = (reach.read(&host)).map_err(|error| failed(format_args!("{shown}: {error}")))?;
    if let Some(max) = reach.limit()
        && bytes.len() > max
    {
        return Ok(ReadLock::Unread(format!(
            "not checked: {}, so nothing it pins was read",
            add::over_limit("Agentfile.lock", max)
        )));
    }
    let text =
        String::from_utf8(bytes).map_err(|_| failed(format_args!("{shown} isn't UTF-8 text")))?;
    Lock::read_with_format(&text)
        .map(|(lock, format)| ReadLock::Read(Box::new(lock), format, text))
        .map_err(|error| error.format_at(agentfile::printable(&shown.to_string())))
}

/// What the lines of an Agentfile say, and the errors in them that parsing
/// doesn't look for, as far as both are found without the host.
struct Lines {
    settings: Option<Settings>,
    /// The sources and the files that can be read. None is left out when
    /// `guest` has no error.
    sources: Sources,
    files: Files,
    guest: Option<Vec<GuestPath>>,
    errors: Vec<Error>,
}

impl Lines {
    /// Reads `instructions`, from the Agentfile in the directory named
    /// `dir_name`. An error on one line hides none on another, except one
    /// that depends on what the line says.
    fn read(instructions: &[Instruction], dir_name: &str) -> Lines {
        let mut errors = Vec::new();
        let settings = take(&mut errors, Settings::read(instructions));
        // This gives the errors of the sources and the files too.
        let guest = take(&mut errors, GuestPath::read(instructions, dir_name));
        errors.extend(unsupported_version(instructions));
        errors.extend(level_conflict(instructions));
        errors.extend(ap::network::no_pool(instructions));
        let (sources, _) = Sources::read_each(instructions);
        let (files, _) = Files::read_each(instructions);
        errors.extend(outside_rules(instructions, &files, dir_name));
        for repo in &sources.repo {
            if let Source::Remote(remote) = &repo.source
                && remote.subdirectory.is_some()
            {
                let message = format!(
                    "a `REPO` source can't name a subdirectory, because `REPO` clones a whole repository, but `{}` does",
                    remote.repository
                );
                errors.push(Error::new(repo.line, message));
            }
        }
        for mcp in &sources.mcp {
            if let Mcp::Remote { line, name, .. } = mcp {
                errors.extend(own_server(*line, name, None));
            }
        }
        Lines {
            settings,
            sources,
            files,
            guest,
            errors,
        }
    }
}

/// Every error in the text of the Agentfile `source`, from the directory
/// `context`, in line order: those that `ap build` finds without reading
/// another file. A `PERMISSIONS` rule that depends on whether a share is a
/// directory is left to [`plan`], which reads the host.
pub fn text_errors(source: &str, context: &Path) -> Vec<Error> {
    let (instructions, errors) = agentfile::parse_lines(source, ap::adapter::reserved);
    with_line_errors(&instructions, errors, &directory_name(context))
}

/// The name of the directory `context`, which the mirror rule uses for `.`.
fn directory_name(context: &Path) -> Cow<'_, str> {
    context.file_name().unwrap_or_default().to_string_lossy()
}

/// `errors`, which parsing found in `instructions`, with those of
/// [`Lines::read`], in line order.
fn with_line_errors(
    instructions: &[Instruction],
    mut errors: Vec<Error>,
    dir_name: &str,
) -> Vec<Error> {
    // These checks find the errors of one line again, and take a line that
    // wasn't split for an empty one.
    let split = |line| (instructions.iter()).any(|it| it.line == line && !it.arguments.is_empty());
    for error in Lines::read(instructions, dir_name).errors {
        if split(error.line) && !errors.contains(&error) {
            errors.push(error);
        }
    }
    errors.sort_by_key(|error| error.line);
    errors
}

/// The error of an MCP server on `line`, from `plugin` if it has one, whose
/// `name` is the one of `ap`'s own.
fn own_server(line: usize, name: &str, plugin: Option<&str>) -> Option<Error> {
    (name == guest::mcp::NAME).then(|| {
        let of = of_plugin(plugin);
        Error::new(
            line,
            format!("the MCP server `{name}`{of} has the name of `ap`'s own MCP server"),
        )
    })
}

/// Checks the Agentfile against the host, and plans its layers: the OS
/// image's first, lowest first, then the locked harness, one for each `ADD`,
/// `REPO`, `SKILL`, `PLUGIN`, and `MCP` with a source, in line order, and the
/// harness configuration last.
/// It returns every error it finds, or the plan.
fn plan(
    instructions: &[Instruction],
    resolved: &mut Resolved,
    cached: &Cached,
    dir_name: &str,
) -> Result<Plan, Vec<Error>> {
    let Lines {
        settings,
        sources,
        files,
        guest,
        mut errors,
    } = Lines::read(instructions, dir_name);
    // The line of the `OS` instruction, if there is one.
    let os_line = line_of(instructions, "OS");
    let secrets = take(&mut errors, Secrets::read(instructions));
    let network = take(&mut errors, Network::read(instructions));
    let policy = match Policy::read(instructions) {
        Ok(policy) => Some(policy),
        Err(found) => {
            resolved.cost_stopped(&found);
            errors.extend(found);
            None
        }
    };
    if !matches!(resolved.reach, Reach::All) {
        if let Some(settings) = &settings {
            resolved.texts.cost.os = settings.os;
        }
        resolved.texts.cost.calls = policy.as_ref().is_some_and(Policy::allows_any);
    }

    let mut warnings = Vec::new();
    let mut planned = Vec::new();
    // The line of the first `SYSTEM` or `PROMPT`, which the harness
    // configuration comes from.
    let mut text_line = None;
    let mut system = Vec::new();
    // How many bytes of `system` came from files.
    let mut system_read = 0;
    let mut prompt = None;
    let fail = Error::new;
    for instruction in instructions {
        let line = instruction.line;
        let Some(text) = &instruction.text else {
            continue;
        };
        text_line.get_or_insert(line);
        let is_system = instruction.name == "SYSTEM";
        if is_system && !matches!(resolved.reach, Reach::All) {
            resolved.texts.cost.system_line.get_or_insert(line);
        }
        let (value, file) = match text {
            Text::Literal(value) => (value.as_bytes().to_vec(), None),
            Text::Path(path) => {
                let Some(host) = resolved.read(path, line) else {
                    if is_system {
                        resolved.texts.system_unread = true;
                        resolved.texts.cost.system_not_checked = true;
                    } else if !matches!(resolved.reach, Reach::All) {
                        resolved.texts.cost.prompt = Some(PromptText {
                            line,
                            state: PromptState::NotChecked,
                        });
                    }
                    continue;
                };
                match host.and_then(|host| resolved.reach.read(&host)) {
                    Ok(value) => (value, Some(path)),
                    Err(error) => {
                        let error = fail(line, error.to_string());
                        if is_system {
                            resolved.texts.system_unread = true;
                            resolved.stopped(std::slice::from_ref(&error));
                        } else {
                            resolved.cost_stopped(std::slice::from_ref(&error));
                        }
                        errors.push(error);
                        continue;
                    }
                }
            }
        };
        if is_system {
            if !matches!(resolved.reach, Reach::All) {
                resolved.texts.system.push(SystemText {
                    line,
                    file: file.cloned(),
                    text: value.clone(),
                });
            }
            // `ap lint` reads less of a file than a build, and says so.
            let whole = resolved.limit().is_none_or(|max| value.len() <= max);
            if let Some(path) = file
                && whole
            {
                if value.len() > lock::MAX_BUILD_TEXT - system_read {
                    errors.push(fail(
                        line,
                        format!(
                            "with {path}, the SYSTEM files are over {} MiB, the most that a build reads",
                            lock::MAX_BUILD_TEXT >> 20
                        ),
                    ));
                    continue;
                }
                system_read += value.len();
            }
            system.push(value);
        } else {
            if let Some(path) = file
                && let Some(max) = resolved.limit()
                && value.len() > max
            {
                resolved.unread(line, format!("not checked: {}", add::over_limit(path, max)));
                resolved.texts.cost.prompt = Some(PromptText {
                    line,
                    state: PromptState::OverLimit,
                });
                continue;
            }
            if !value.is_empty() && !matches!(resolved.reach, Reach::All) {
                resolved.texts.cost.prompt = Some(PromptText {
                    line,
                    state: PromptState::Read(value.clone()),
                });
            }
            // An empty prompt is no prompt, which leaves runs interactive.
            prompt = (!value.is_empty()).then_some(value);
        }
    }
    // Checking `ADD` and `SHARE` on the host needs their guest paths.
    let (Some(settings), Some(guest)) = (settings, guest) else {
        errors.sort_by_key(|error| error.line);
        return Err(errors);
    };
    let level = settings.compression.level();
    for image in cached.image {
        planned.push(Planned {
            line: os_line.unwrap_or(1),
            label: format!("OS {}", image.layer.name()),
            key: os_key(image),
            level: BASE_LEVEL,
            content: Content::Fetch(image.clone()),
        });
    }
    let agent_line = agent_line(instructions);
    let locked = (cached.lock.harness.as_ref()).filter(|locked| locked.resolves(&settings.agent));
    match (locked, cached.cache) {
        (_, None) => errors.push(fail(
            agent_line,
            "HOME isn't an absolute path, so there's no download cache to take the harness from"
                .to_string(),
        )),
        (Some(locked), Some(cache)) => {
            planned.push(Planned {
                line: agent_line,
                label: locked.label(),
                key: harness_key(locked),
                level: BASE_LEVEL,
                content: Content::Harness(locked.clone(), cache.to_path_buf()),
            });
        }
        // `ap build` resolves the harness after approval, and plans again.
        (None, Some(_)) => {}
    }
    // `ADD` and `REPO` layers, in line order.
    let mut placed = Vec::new();
    for add in &sources.add {
        let Some(guest) = guest.iter().find(|path| path.line == add.line) else {
            continue;
        };
        let Some(host) = resolved.read(&add.source, add.line) else {
            continue;
        };
        let layer = host
            .and_then(|host| add::Layer::read_limited(add, &host, &guest.path, resolved.limit()));
        match layer {
            Ok(layer) => {
                warnings.extend(layer.warnings.iter().map(|w| fail(add.line, w.clone())));
                placed.push(Planned {
                    line: add.line,
                    label: label(instructions, add.line),
                    key: layer.key.clone(),
                    level,
                    content: Content::Add(layer),
                });
            }
            Err(error) => {
                if !resolved.past_size(add.line, &error) {
                    errors.push(fail(add.line, error.to_string()));
                }
            }
        }
    }
    for repo in &sources.repo {
        let line = repo.line;
        let found = match &repo.source {
            Source::Local(path) => {
                let Some(host) = resolved.read(path, line) else {
                    continue;
                };
                match host
                    .and_then(|host| source::Local::read(&host, repo.history, resolved.limit()))
                {
                    Ok((local, head)) => Some((Upstream::Local(local), head)),
                    Err(error) => {
                        if !resolved.past_size(line, &error) {
                            errors.push(fail(line, error.to_string()));
                        }
                        None
                    }
                }
            }
            Source::Remote(remote) if remote.subdirectory.is_some() => None,
            Source::Remote(remote) => {
                let reference = remote.reference.as_deref().unwrap_or(source::DEFAULT);
                let locked = cached.lock.source(&remote.repository, reference);
                locked.map(|locked| {
                    let upstream = Upstream::Remote {
                        url: remote.repository.clone(),
                        credentials: locked.credentials,
                    };
                    (upstream, locked.resolved.clone())
                })
            }
        };
        let guest = guest.iter().find(|path| path.line == line);
        let (Some((upstream, commit)), Some(guest), Some(cache)) = (found, guest, cached.cache)
        else {
            // A source the lock doesn't pin resolves after approval, and
            // the build plans again. With no download cache, the harness
            // fails the plan.
            continue;
        };
        let repo = source::Repo {
            upstream,
            resolved: commit,
            guest: guest.path.clone(),
            history: repo.history,
        };
        placed.push(Planned {
            line,
            label: label(instructions, line),
            key: repo.key(),
            level,
            content: Content::Repo(repo, cache.to_path_buf()),
        });
    }
    // The name the harness shows for each component, which no two may share,
    // and which is checked once every line is read.
    let mut names: Vec<Named> = Vec::new();
    // Allowed tools of each component that the harness takes, checked against
    // registered MCP servers and `ap`'s own offered tools once all lines are read.
    let mut tool_checks: Vec<ToolCheck> = Vec::new();
    let mut left_out = None;
    for skill in &sources.skill {
        let (content, found, key) = match &skill.source {
            Source::Local(path) => {
                let Some(host) = resolved.read(path, skill.line) else {
                    resolved.cost_not_checked(skill.line, "SKILL", path);
                    continue;
                };
                let layer = host.and_then(|host| {
                    add::Layer::skills_limited(
                        path,
                        &skill.names,
                        &host,
                        settings.agent.harness,
                        resolved.limit(),
                    )
                });
                match layer {
                    Ok((layer, found)) => {
                        resolved.skills(skill.line, settings.agent.harness, None, &layer.texts);
                        let warned = layer.warnings.iter();
                        warnings.extend(warned.map(|w| fail(skill.line, w.clone())));
                        let key = layer.key.clone();
                        let base = path.trim_end_matches('/');
                        for one in &found {
                            if ap::adapter::unloaded(settings.agent.harness, None, &one.name)
                                .is_none()
                            {
                                let allowed = one.allowed_tools();
                                if !allowed.is_empty() {
                                    let rel = extensions::skill::skill_md(&one.directory);
                                    let file = match base.is_empty() {
                                        true => rel,
                                        false => format!("{base}/{rel}"),
                                    };
                                    tool_checks.push(ToolCheck {
                                        line: skill.line,
                                        plugin: None,
                                        subagent: false,
                                        file,
                                        tools: allowed,
                                    });
                                }
                            }
                        }
                        let found: Vec<_> = found.into_iter().map(|one| one.name).collect();
                        (Content::Add(layer), found, key)
                    }
                    Err(error) => {
                        if resolved.past_size(skill.line, &error) {
                            resolved.cost_not_checked(skill.line, "SKILL", path);
                        } else {
                            let error = fail(skill.line, error.to_string());
                            resolved.stopped(std::slice::from_ref(&error));
                            errors.push(error);
                        }
                        continue;
                    }
                }
            }
            Source::Remote(remote) => {
                let Some((locked, fetched)) =
                    fetched(resolved, cached, &mut left_out, skill.line, "SKILL", remote)
                else {
                    continue;
                };
                let read = source::Skills::read_limited(
                    remote,
                    &locked.resolved.commit,
                    &skill.names,
                    locked.credentials,
                    &fetched,
                    settings.agent.harness,
                    resolved.limit(),
                );
                match read {
                    Ok(read) => {
                        resolved.skills(skill.line, settings.agent.harness, None, read.texts());
                        let warned = read.warnings().iter();
                        warnings.extend(warned.map(|w| fail(skill.line, w.clone())));
                        for (name, file, tools) in read.allowed_tools() {
                            if ap::adapter::unloaded(settings.agent.harness, None, name).is_none() {
                                tool_checks.push(ToolCheck {
                                    line: skill.line,
                                    plugin: None,
                                    subagent: false,
                                    file: file.clone(),
                                    tools: tools.clone(),
                                });
                            }
                        }
                        let found = read.names().map(str::to_string).collect();
                        let key = read.key().to_string();
                        (Content::Skills(read), found, key)
                    }
                    Err(error) => {
                        if resolved.past_size(skill.line, &error) {
                            resolved.cost_not_checked(skill.line, "SKILL", &remote_source(remote));
                        } else {
                            let error = fail(skill.line, format!("{}: {error}", remote.repository));
                            resolved.stopped(std::slice::from_ref(&error));
                            errors.push(error);
                        }
                        continue;
                    }
                }
            }
        };
        for name in found {
            if let Some(warning) = ap::adapter::unloaded(settings.agent.harness, None, &name) {
                warnings.push(fail(skill.line, warning));
            }
            names.push(Named {
                space: Space::Skill,
                name,
                line: skill.line,
                what: "a skill",
                plugin: None,
            });
        }
        placed.push(Planned {
            line: skill.line,
            label: label(instructions, skill.line),
            key,
            level,
            content,
        });
    }
    // The servers for the file that the adapter writes, each with its line
    // and optional plugin name.
    let mut declared: Vec<(usize, Option<String>, Server)> = Vec::new();
    // Whether an `MCP` or `PLUGIN` source wasn't read in `ap check`, so that
    // the full set of registered servers isn't known.
    let mut unread_servers = false;
    // The plugin data directories, and the `cwd`s in them, that the image
    // has.
    let mut made = Vec::new();
    let harness = settings.agent.harness;
    for mcp in &sources.mcp {
        let (line, found) = match mcp {
            Mcp::Remote { line, name, url } => {
                let transport = Transport::Http {
                    url: url.clone(),
                    headers: BTreeMap::new(),
                };
                let name = name.clone();
                (
                    *line,
                    vec![Server {
                        name,
                        transport,
                        by_name: Default::default(),
                    }],
                )
            }
            Mcp::Declared { line, source } => {
                let line = *line;
                let dir = format!("{MCP_SOURCES}/{}", source_id(&whole_source(source)));
                let format = ap::adapter::mcp_format(harness);
                let limit = resolved.limit();
                // The source as messages show it, and what its data directory
                // is named after.
                let (layer, shown, place) = match source {
                    Source::Local(path) => {
                        let Some(host) = resolved.read(path, line) else {
                            unread_servers = true;
                            resolved.cost_not_checked(line, "MCP", path);
                            continue;
                        };
                        let layer = host.and_then(|host| {
                            add::Layer::mcp_limited(path, &host, &dir, format, limit)
                        });
                        (layer, path.clone(), path.clone())
                    }
                    Source::Remote(remote) => {
                        let Some((locked, fetched)) =
                            fetched(resolved, cached, &mut left_out, line, "MCP", remote)
                        else {
                            unread_servers = true;
                            continue;
                        };
                        let layer =
                            add::Layer::remote_mcp(remote, locked, &fetched, &dir, format, limit);
                        (layer, remote_source(remote), remote_directory(remote))
                    }
                };
                let data = format!("{MCP_DATA}/{}", source_id(&place));
                let (layer, found) = match layer {
                    Ok(read) => read,
                    Err(error) => {
                        if resolved.past_size(line, &error) {
                            unread_servers = true;
                            resolved.cost_not_checked(line, "MCP", &shown);
                        } else {
                            let error = fail(line, error.to_string());
                            resolved.cost_stopped(std::slice::from_ref(&error));
                            errors.push(error);
                        }
                        continue;
                    }
                };
                warnings.extend(layer.warnings.iter().map(|w| fail(line, w.clone())));
                made.push(data.clone());
                let mut kept = Vec::new();
                for server in found {
                    let name = server.name.clone();
                    match in_source(server, &dir, &data, |file| layer.has_file(file)) {
                        Ok(server) => {
                            made.extend(starts_below(&server, &data));
                            kept.push(server);
                        }
                        Err(problem) => {
                            let error = fail(
                                line,
                                format!(
                                    "the MCP server `{name}` in `{}` {problem}",
                                    agentfile::print_argument(&shown)
                                ),
                            );
                            resolved.cost_stopped(std::slice::from_ref(&error));
                            errors.push(error);
                        }
                    }
                }
                placed.push(Planned {
                    line,
                    label: label(instructions, line),
                    key: layer.key.clone(),
                    level,
                    content: Content::Add(layer),
                });
                (line, kept)
            }
        };
        for server in found {
            names.push(Named {
                space: Space::Server,
                name: server.name.clone(),
                line,
                what: "an MCP server",
                plugin: None,
            });
            declared.push((line, None, server));
        }
    }
    // Each plugin, in order.
    let mut plugins = Vec::new();
    let mut elsewhere = Vec::new();
    // Each registered MCP server, from `MCP` or `PLUGIN`, with its line
    // and optional plugin name.
    let mut registered_servers: Vec<(usize, Option<String>, Server)> = Vec::new();
    for plugin in &sources.plugin {
        let line = plugin.line;
        let limit = resolved.limit();
        let mut fetched = |resolved: &mut Resolved, remote: &agentfile::Remote| {
            fetched(resolved, cached, &mut left_out, line, "PLUGIN", remote)
        };
        let mut others = Vec::new();
        let (layer, shown) = match &plugin.source {
            Source::Local(path) => {
                let Some(host) = resolved.read(path, line) else {
                    unread_servers = true;
                    resolved.cost_not_checked(line, "PLUGIN", path);
                    continue;
                };
                let mut elsewhere = |remote: &agentfile::Remote| {
                    others.push(remote.clone());
                    fetched(resolved, remote)
                };
                let layer = host.and_then(|host| {
                    add::Layer::plugins_limited(
                        path,
                        &plugin.names,
                        &host,
                        harness,
                        limit,
                        &mut elsewhere,
                    )
                });
                (layer, path.clone())
            }
            Source::Remote(remote) => {
                let Some((locked, directory)) = fetched(resolved, remote) else {
                    unread_servers = true;
                    continue;
                };
                let layer = add::Layer::remote_plugins(
                    remote,
                    locked,
                    &plugin.names,
                    &directory,
                    harness,
                    limit,
                    &mut |remote| {
                        others.push(remote.clone());
                        fetched(resolved, remote)
                    },
                );
                (layer, remote_source(remote))
            }
        };
        elsewhere.extend((others.into_iter()).map(|remote| RemoteLine::other(line, remote)));
        let (layer, found) = match layer {
            Ok(Some(read)) => read,
            // Another repository that it needs isn't fetched yet.
            Ok(None) => {
                unread_servers = true;
                continue;
            }
            Err(error) => {
                if resolved.past_size(line, &error) {
                    unread_servers = true;
                    resolved.cost_not_checked(line, "PLUGIN", &shown);
                } else {
                    let error = fail(line, error.to_string());
                    resolved.stopped(std::slice::from_ref(&error));
                    errors.push(error);
                }
                continue;
            }
        };
        warnings.extend(layer.warnings.iter().map(|w| fail(line, w.clone())));
        for read in found {
            let one = read.plugin;
            resolved.skills(line, harness, Some(&one.name), &read.texts);
            if !matches!(resolved.reach, Reach::All) {
                let commands =
                    if ap::adapter::takes_part(harness, ap::adapter::ContextPart::Command) {
                        ap::adapter::plugin::taken_commands(harness, &one)
                    } else {
                        Vec::new()
                    };
                let subagents =
                    if ap::adapter::takes_part(harness, ap::adapter::ContextPart::Subagent) {
                        ap::adapter::plugin::taken_agents(harness, &one)
                    } else {
                        Vec::new()
                    };
                for (kind, name) in read.past {
                    let parts = match kind {
                        Kind::Command => &mut resolved.texts.cost.commands,
                        _ => &mut resolved.texts.cost.subagents,
                    };
                    parts.push(CostComponent {
                        line,
                        name,
                        description: None,
                        body: ComponentBody::OverLimit,
                    });
                }
                for command in commands {
                    let (description, body) = command_cost(&read.files, command);
                    resolved.texts.cost.commands.push(CostComponent {
                        line,
                        name: ap::adapter::shown(harness, &one.name, Kind::Command, &command.name),
                        description,
                        body,
                    });
                }
                for agent in subagents {
                    let body = agent_body(&read.files, agent);
                    resolved.texts.cost.subagents.push(CostComponent {
                        line,
                        name: ap::adapter::shown_agent(harness, &one.name, agent),
                        description: agent.description.clone(),
                        body,
                    });
                }
            }
            let skills = (one.skills.iter()).map(|skill| (Kind::Skill, skill.name.as_str()));
            let commands =
                (one.commands.iter()).map(|command| (Kind::Command, command.name.as_str()));
            let agents = ap::adapter::plugin::agent_names(harness, &one).into_iter();
            let agents = agents.map(|name| (Kind::Agent, name));
            let servers = (one.servers.iter()).map(|server| (Kind::Server, server.name.as_str()));
            for (kind, name) in skills.chain(commands).chain(agents).chain(servers) {
                let (space, what) = match kind {
                    Kind::Skill => (Space::Skill, "a skill"),
                    Kind::Command => (Space::Skill, "a command"),
                    Kind::Agent => (Space::Agent, "a subagent"),
                    Kind::Server => (Space::Server, "an MCP server"),
                };
                names.push(Named {
                    space,
                    name: ap::adapter::shown(harness, &one.name, kind, name),
                    line,
                    what,
                    plugin: Some(one.name.clone()),
                });
            }
            let unasked = ap::adapter::plugin::unasked(harness, settings.mode, &one);
            warnings.extend(unasked.into_iter().map(|warning| fail(line, warning)));
            for skill in &one.skills {
                if let Some(warning) = ap::adapter::unloaded(harness, Some(&one.name), &skill.name)
                {
                    warnings.push(fail(line, warning));
                    continue;
                }
                let allowed = skill.allowed_tools();
                if !allowed.is_empty() {
                    tool_checks.push(ToolCheck {
                        line,
                        plugin: Some(one.name.clone()),
                        subagent: false,
                        file: extensions::skill::skill_md(&skill.directory),
                        tools: allowed,
                    });
                }
            }
            for command in ap::adapter::plugin::taken_commands(harness, &one) {
                if let Some(allowed) = &command.allowed_tools
                    && !allowed.is_empty()
                {
                    tool_checks.push(ToolCheck {
                        line,
                        plugin: Some(one.name.clone()),
                        subagent: false,
                        file: command.file().to_string(),
                        tools: allowed.clone(),
                    });
                }
            }
            for agent in ap::adapter::plugin::taken_agents(harness, &one) {
                if let Some(allowed) = &agent.tools
                    && !allowed.is_empty()
                {
                    tool_checks.push(ToolCheck {
                        line,
                        plugin: Some(one.name.clone()),
                        subagent: true,
                        file: agent.file.clone(),
                        tools: allowed.clone(),
                    });
                }
            }
            if let Some(data) = read.data {
                made.extend((one.servers.iter()).filter_map(|one| starts_below(one, &data)));
                made.push(data);
            }
            match ap::adapter::registers_plugins(harness) {
                true => declared.extend(
                    one.servers
                        .iter()
                        .map(|server| (line, Some(one.name.clone()), server.clone())),
                ),
                false => {
                    let started = (one.servers.iter())
                        .filter(|server| ap::adapter::plugin::registers(harness, &one, server));
                    registered_servers.extend(
                        started.map(|server| (line, Some(one.name.clone()), server.clone())),
                    );
                }
            }
            let hidden = names.iter().filter(|skill| {
                skill.what == "a skill"
                    && skill.plugin.is_none()
                    && ap::adapter::hides_skills(harness, &skill.name, &one)
            });
            errors.extend(hidden.map(|skill| {
                let message = format!(
                    "the skill `{}` has the name of the plugin on line {line}, so {} would find \
                     none of that plugin's skills",
                    skill.name,
                    ap::adapter::name(harness)
                );
                fail(skill.line, message)
            }));
            names.push(Named {
                space: Space::Plugin,
                name: one.name.clone(),
                line,
                what: "a plugin",
                plugin: None,
            });
            plugins.push(one);
        }
        placed.push(Planned {
            line,
            label: label(instructions, line),
            key: layer.key.clone(),
            level,
            content: Content::Add(layer),
        });
    }
    // The servers the harness registers.
    let mut registered = Vec::new();
    for (line, plugin, server) in declared {
        if let Some(warning) = ap::adapter::unregistered(harness, &server) {
            warnings.push(fail(line, warning));
            continue;
        }
        // Without a locked version, `ap build` plans again once it locks one.
        let unstarted =
            locked.and_then(|locked| ap::adapter::unstarted(harness, &locked.version, &server));
        if let Some(error) = unstarted {
            errors.push(fail(line, error));
            continue;
        }
        if let Some(warning) = ap::adapter::unexpanded(harness, &server) {
            warnings.push(fail(line, warning));
        }
        registered_servers.push((line, plugin, server.clone()));
        registered.push(server);
    }
    if !matches!(resolved.reach, Reach::All)
        && ap::adapter::takes_part(harness, ap::adapter::ContextPart::McpServer)
    {
        for (line, plugin, server) in &registered_servers {
            let name = match plugin {
                Some(plugin) => ap::adapter::shown(harness, plugin, Kind::Server, &server.name),
                None => server.name.clone(),
            };
            resolved
                .texts
                .cost
                .mcp_servers
                .push(CostServer { line: *line, name });
        }
    }
    // The first of two components with one name is the one on the earlier
    // line.
    names.sort_by_key(|one| one.line);
    for (index, one) in names.iter().enumerate() {
        let (name, what) = (&one.name, one.what);
        if one.space == Space::Server
            && let Some(error) = own_server(one.line, name, one.plugin.as_deref())
        {
            // An `MCP` line that names the server has it from `Lines::read`.
            if !errors.contains(&error) {
                errors.push(error);
            }
            continue;
        }
        let earlier =
            (names[..index].iter()).find(|other| other.space == one.space && other.name == *name);
        if let Some(Named {
            line, what: kind, ..
        }) = earlier
        {
            let kind = match *kind == what {
                true => String::new(),
                false => format!(", as {kind}"),
            };
            errors.push(fail(
                one.line,
                format!("{what} named `{name}` comes from line {line} too{kind}"),
            ));
        }
    }
    placed.sort_by_key(|layer| layer.line);
    planned.extend(placed);
    // Each share's guest path, whether it is a directory, its mode, and its
    // canonical host path.
    let mut shares = Vec::new();
    // Whether a share wasn't read, so that where the `PERMISSIONS` rules
    // land isn't known. Its `not checked` warning stands for them.
    let mut unread = false;
    for share in &files.share {
        let Some(host) = resolved.read(&share.source, share.line) else {
            unread = true;
            continue;
        };
        let host = match host {
            Ok(host) => host,
            Err(error) => {
                errors.push(fail(share.line, error.to_string()));
                continue;
            }
        };
        let directory = match host.is_dir() {
            Ok(directory) => directory,
            Err(error) => {
                errors.push(fail(share.line, error.to_string()));
                continue;
            }
        };
        if let Some(guest) = guest.iter().find(|path| path.line == share.line) {
            shares.push((
                guest.path.clone(),
                directory,
                share.mode,
                host.path().to_path_buf(),
            ));
        }
    }
    if !unread {
        let repos: Vec<&str> = (guest.iter())
            .filter(|path| (sources.repo.iter()).any(|repo| repo.line == path.line))
            .map(|path| path.path.as_str())
            .collect();
        match check_rules(instructions, &files, &shares, &repos) {
            Ok(rule_warnings) => warnings.extend(rule_warnings),
            // `Lines::read` has those that don't depend on the host.
            Err(rule_errors) => {
                for error in rule_errors {
                    if !errors.contains(&error) {
                        errors.push(error);
                    }
                }
            }
        }
    }
    if !errors.is_empty() {
        errors.sort_by_key(|error| error.line);
        return Err(errors);
    }
    let line = text_line.unwrap_or(1);
    let some = !sources.mcp.is_empty() || !registered.is_empty();
    let mcp = some.then_some(registered.as_slice());
    // `POLICY` has no errors here, or the plan has failed.
    let calls = policy.is_some_and(|policy| policy.allows_any());
    let image = configuration(
        (&settings, calls),
        &system,
        prompt.as_deref(),
        mcp,
        &made,
        &plugins,
    )
    .map_err(|error| vec![fail(line, error.to_string())])?;
    planned.push(Planned {
        line,
        label: CONFIGURATION.to_string(),
        key: configuration_key(&image),
        level,
        content: Content::Image(image),
    });
    // `NETWORK` and `SECRET` have no errors here, or the plan has failed.
    let harness_hosts = ap::adapter::reserved(harness, settings.provider()).hosts;
    let network_args = ap::network::arguments(harness_hosts, instructions);
    let mut by_host: BTreeMap<String, Vec<(Asked, bool)>> = BTreeMap::new();
    let guest_env = secrets.as_ref().map(|secrets| {
        ap::adapter::guest_env(
            &settings,
            secrets.auth,
            &files.persist,
            locked.map(|locked| locked.version.as_str()),
            !registered.is_empty() || ap::adapter::has_own_server(settings.os, calls),
        )
    });
    for (line, plugin, server) in &registered_servers {
        if let (Some(secrets), Some(guest_env)) = (&secrets, &guest_env) {
            warnings.extend(unbound_variable_warnings(
                *line,
                plugin.as_deref(),
                server,
                guest_env,
                secrets,
            ));
        }
        let Some((url, headers)) = remote_transport(&server.transport) else {
            continue;
        };
        let asked = Asked::url(url);
        let of = of_plugin(plugin.as_deref());
        if let Some(asked) = &asked {
            let denied = asked.denied(&network_args);
            if let Some(rule) = &denied {
                warnings.push(fail(
                    *line,
                    format!(
                        "the MCP server `{}`{of} reaches `{url}`, which `NETWORK` denies ({rule})",
                        server.name
                    ),
                ));
            }
            by_host
                .entry(asked.host())
                .or_default()
                .push((asked.clone(), denied.is_some()));
        }
        if let Some(secrets) = &secrets {
            let host = asked.as_ref().map(Asked::host);
            warnings.extend(secret_header_warnings(
                *line,
                plugin.as_deref(),
                &server.name,
                host.as_deref(),
                headers,
                harness,
                secrets,
            ));
        }
    }
    let offered = mcp::Offered {
        computer: settings.os == agentfile::Os::Desktop,
        agents: calls,
    };
    let registered_names: BTreeSet<String> = registered_servers
        .iter()
        .map(|(_, plugin, server)| {
            ap::adapter::mcp_server_name(harness, plugin.as_deref(), &server.name)
        })
        .collect();
    warnings.extend(mcp_tool_warnings(
        harness,
        &tool_checks,
        &registered_names,
        unread_servers,
        offered,
    ));
    warnings.sort_by_key(|warning| warning.line);
    let hints = network.map_or_else(Vec::new, |network| {
        hints(&network, harness_hosts, &network_args, by_host)
    });
    Ok(Plan {
        layers: planned,
        warnings,
        prompted: prompt.is_some(),
        left_out,
        elsewhere,
        hints,
    })
}

/// A line for each host in `by_host`, once each, in alphabetical order, as
/// SPEC.md's Build says under **Network hints**. Each entry's denial came
/// from [`Asked::denied`], shared with the remote MCP server warning. A
/// denied host gets the rule for that host alone that allows its denied
/// servers, or a line that says no such rule would.
fn hints(
    network: &Network,
    harness: &[&str],
    network_args: &[OsString],
    by_host: BTreeMap<String, Vec<(Asked, bool)>>,
) -> Vec<String> {
    let line = |(host, entries): (String, Vec<(Asked, bool)>)| {
        let denied: Vec<&Asked> = entries
            .iter()
            .filter(|(_, denied)| *denied)
            .map(|(asked, _)| asked)
            .collect();
        if denied.is_empty() {
            return format!("host {host}");
        }
        // A rule for one port doesn't suit a server whose port isn't known.
        let first = (denied.iter())
            .find(|asked| matches!(asked, Asked::Address { port: None, .. }))
            .unwrap_or(&denied[0]);
        let suggestion = first.allowing(network, harness).filter(|rule| {
            let mut with_rule = network_args.to_vec();
            with_rule.push(OsString::from(rule));
            denied
                .iter()
                .all(|asked| asked.denied(&with_rule).is_none())
        });
        match suggestion {
            Some(rule) => {
                format!("host {host}, which NETWORK denies. Allow it with NETWORK {rule}")
            }
            None => {
                format!("host {host}, which NETWORK denies. No rule for this host alone allows it")
            }
        }
    };
    by_host.into_iter().map(line).collect()
}

/// Each configuration text value of `transport`, in field order.
fn transport_values(transport: &Transport) -> Vec<&str> {
    match transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } => std::iter::once(command.as_str())
            .chain(args.iter().map(String::as_str))
            .chain(env.values().map(String::as_str))
            .chain(cwd.as_deref())
            .collect(),
        Transport::Http { url, headers }
        | Transport::Sse { url, headers }
        | Transport::WebSocket { url, headers } => std::iter::once(url.as_str())
            .chain(headers.values().map(String::as_str))
            .collect(),
    }
}

/// The URL and headers of a remote server's `transport`, or `None` for stdio.
fn remote_transport(transport: &Transport) -> Option<(&str, &BTreeMap<String, String>)> {
    match transport {
        Transport::Http { url, headers }
        | Transport::Sse { url, headers }
        | Transport::WebSocket { url, headers } => Some((url, headers)),
        Transport::Stdio { .. } => None,
    }
}

/// The suffix that names `plugin` in a server diagnostic, or empty for a
/// server from an `MCP` line.
fn of_plugin(plugin: Option<&str>) -> String {
    plugin
        .map(|plugin| format!(" in the plugin `{plugin}`"))
        .unwrap_or_default()
}

/// The plugin variables that never get an unbound-variable warning, from
/// SPEC.md's `MCP` section.
const PLUGIN_VARIABLES: [&str; 4] = [
    "CLAUDE_PLUGIN_ROOT",
    "CLAUDE_PLUGIN_DATA",
    "PLUGIN_ROOT",
    "PLUGIN_DATA",
];

/// Warnings for each `${VAR}` without a default in `server`'s configuration
/// that isn't named by an `ENV` key, a `SECRET`, a `SEAL`, `guest_env`
/// (from SPEC.md's `Guest environment`), or [`PLUGIN_VARIABLES`].
fn unbound_variable_warnings(
    line: usize,
    plugin: Option<&str>,
    server: &Server,
    guest_env: &[String],
    secrets: &Secrets,
) -> Vec<Error> {
    let bound = |name: &str| {
        PLUGIN_VARIABLES.contains(&name)
            || guest_env.iter().any(|var| var == name)
            || secrets.env.iter().any(|env| env.key == name)
            || secrets.secrets.iter().any(|secret| secret.name == name)
            || secrets.seals.iter().any(|seal| seal.name == name)
    };
    let of = of_plugin(plugin);
    let mut seen = Vec::new();
    let mut warnings = Vec::new();
    for value in transport_values(&server.transport) {
        for (var, default) in ap::adapter::references(value) {
            if default.is_some() || bound(var) || seen.contains(&var) {
                continue;
            }
            seen.push(var);
            warnings.push(Error::new(
                line,
                format!(
                    "the MCP server `{}`{of} uses `${{{var}}}`, which isn't set for this agent",
                    server.name
                ),
            ));
        }
    }
    warnings
}

/// Warnings for a registered remote MCP server whose headers reference a
/// hidden `SECRET` or `SEAL` when the server's known `host` isn't one of the
/// secret's bound hosts or when the header isn't on `harness`'s allowlist.
fn secret_header_warnings(
    line: usize,
    plugin: Option<&str>,
    server: &str,
    host: Option<&str>,
    headers: &BTreeMap<String, String>,
    harness: Harness,
    secrets: &Secrets,
) -> Vec<Error> {
    if headers.is_empty() {
        return Vec::new();
    }
    let hidden: Vec<(&str, &agentfile::Secret)> = secrets
        .secrets
        .iter()
        .map(|secret| ("SECRET", secret))
        .chain(secrets.seals.iter().map(|seal| ("SEAL", seal)))
        .filter(|(_, secret)| !secret.visible)
        .collect();
    if hidden.is_empty() {
        return Vec::new();
    }
    let allowlist = ap::adapter::headers(harness);
    let harness_name = ap::adapter::name(harness);
    let of = of_plugin(plugin);
    let mut warnings = Vec::new();
    for (header, value) in headers {
        let header_allowed = allowlist
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(header));
        let mut seen = Vec::new();
        for (var, _) in ap::adapter::references(value) {
            if seen.contains(&var) {
                continue;
            }
            seen.push(var);
            let Some((what, secret)) = hidden.iter().find(|(_, secret)| secret.name == var) else {
                continue;
            };
            let unbound_host = host.filter(|host| {
                !secret
                    .hosts
                    .iter()
                    .any(|bound| ap::network::same_host(bound, host))
            });
            let name = &secret.name;
            let message = match (unbound_host, !header_allowed) {
                (Some(host), true) => format!(
                    "the MCP server `{server}`{of} sends hidden `{what}` `{name}` in header \
                     `{header}`, which isn't on {harness_name}'s allowlist, and `{host}` isn't \
                     one of `{name}`'s bound hosts, so the server would get the placeholder"
                ),
                (None, true) => format!(
                    "the MCP server `{server}`{of} sends hidden `{what}` `{name}` in header \
                     `{header}`, which isn't on {harness_name}'s allowlist, so the server would \
                     get the placeholder"
                ),
                (Some(host), false) => format!(
                    "the MCP server `{server}`{of} sends hidden `{what}` `{name}` in header \
                     `{header}`, but `{host}` isn't one of `{name}`'s bound hosts, so the server \
                     would get the placeholder"
                ),
                (None, false) => continue,
            };
            warnings.push(Error::new(line, message));
        }
    }
    warnings
}

/// Allowed tools of one component that the target harness takes.
struct ToolCheck {
    line: usize,
    plugin: Option<String>,
    /// True for a plugin subagent, whose `mcp__...` tools OpenCode's adapter
    /// translates into `<server>_<tool>` permissions.
    subagent: bool,
    file: String,
    tools: Vec<String>,
}

/// Warnings for every allowed tool in `checks` written in `harness`'s form for
/// an MCP server tool when it names an unregistered server or an `ap` tool not
/// offered to this agent. Extension-chosen names are escaped as approval
/// prompts escape them.
fn mcp_tool_warnings(
    harness: Harness,
    checks: &[ToolCheck],
    registered: &BTreeSet<String>,
    unread_servers: bool,
    offered: mcp::Offered,
) -> Vec<Error> {
    use ap::adapter::{McpToolIssue, UnofferedReason};
    let mut warnings = Vec::new();
    for check in checks {
        let mut seen = Vec::new();
        let file = agentfile::printable(&check.file);
        let owner = match &check.plugin {
            Some(plugin) => format!("the plugin `{}`'s `{file}`", agentfile::printable(plugin)),
            None => file,
        };
        let plugin_subagent = check.subagent.then_some(check.plugin.as_deref()).flatten();
        for tool in &check.tools {
            if seen.contains(&tool.as_str()) {
                continue;
            }
            seen.push(tool.as_str());
            let Some(issue) =
                ap::adapter::check_mcp_tool(harness, tool, plugin_subagent, registered, offered)
            else {
                continue;
            };
            let shown_tool = agentfile::printable(tool);
            let message = match issue {
                McpToolIssue::UnregisteredServer { .. } if unread_servers => continue,
                McpToolIssue::UnregisteredServer { server } => {
                    let server = agentfile::printable(&server);
                    format!("{owner} allows `{shown_tool}`, and no server `{server}` is registered")
                }
                McpToolIssue::UnofferedApTool { reason } => match reason {
                    UnofferedReason::NoAgentPolicy => format!(
                        "{owner} allows `{shown_tool}`, which `ap` doesn't offer because `POLICY` allows no agent"
                    ),
                    UnofferedReason::NotDesktop => format!(
                        "{owner} allows `{shown_tool}`, which `ap` doesn't offer outside `OS desktop`"
                    ),
                    UnofferedReason::UnknownTool => {
                        format!("{owner} allows `{shown_tool}`, which `ap` doesn't have")
                    }
                    UnofferedReason::NoToolsOffered => {
                        format!(
                            "{owner} allows `{shown_tool}`, and `ap` offers no tools to this agent"
                        )
                    }
                },
            };
            warnings.push(Error::new(check.line, message));
        }
    }
    warnings
}

/// What a name is for. Two components of one `Space` may not share a name,
/// as SPEC.md's `PLUGIN` says. A skill and a command are of one, because
/// Claude Code runs both as `/<plugin>:<name>`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Space {
    Skill,
    Agent,
    Server,
    Plugin,
}

/// A component by the name the harness shows for it, or a plugin by its own.
struct Named {
    space: Space,
    name: String,
    line: usize,
    /// What it is, with its article, such as `a skill`.
    what: &'static str,
    /// The plugin that a component comes from, if one.
    plugin: Option<String>,
}

/// What [`plan`] returns.
struct Plan {
    layers: Vec<Planned>,
    warnings: Vec<Error>,
    /// Whether the agent has a non-empty prompt.
    prompted: bool,
    /// The line of the first remote `SKILL`, `PLUGIN`, or `MCP` that the plan
    /// left out, because the lock doesn't pin it or the download cache doesn't
    /// hold its commit, and only a fetch can read it.
    left_out: Option<usize>,
    /// Each other repository that a plugin a `PLUGIN` picks from its
    /// marketplace is in, in line order, unless `left_out` kept the
    /// marketplace from being read.
    elsewhere: Vec<RemoteLine>,
    /// What `ap build` prints after the layers, from [`hints`].
    hints: Vec<String>,
}

/// A `REPO`, `SKILL`, `PLUGIN`, or `MCP` line with a remote source, or
/// another repository that a `PLUGIN` line's marketplace names.
#[derive(Clone)]
struct RemoteLine {
    line: usize,
    remote: agentfile::Remote,
    /// Whether it keeps the whole history, which only a `REPO` can.
    history: bool,
    /// Whether it is any but a `REPO`, and so is read from its fetch to plan
    /// the layers.
    read: bool,
    /// The plugins that a `PLUGIN` picks from its marketplace.
    names: Vec<String>,
}

impl RemoteLine {
    /// Another repository that the marketplace of the `PLUGIN` on `line` names.
    fn other(line: usize, remote: agentfile::Remote) -> RemoteLine {
        RemoteLine {
            line,
            remote,
            history: false,
            read: true,
            names: Vec::new(),
        }
    }
}

/// Each `REPO`, `SKILL`, `PLUGIN`, and `MCP` with a remote source, in line
/// order.
fn remotes(instructions: &[Instruction]) -> Vec<RemoteLine> {
    let sources = Sources::read(instructions).unwrap_or_default();
    let repos = (sources.repo.into_iter())
        .map(|repo| (repo.line, repo.source, repo.history, false, Vec::new()));
    let skills = (sources.skill.into_iter())
        .map(|skill| (skill.line, skill.source, false, true, Vec::new()));
    let plugins = (sources.plugin.into_iter())
        .map(|plugin| (plugin.line, plugin.source, false, true, plugin.names));
    let servers = (sources.mcp.into_iter()).filter_map(|mcp| match mcp {
        Mcp::Declared { line, source } => Some((line, source, false, true, Vec::new())),
        Mcp::Remote { .. } => None,
    });
    let mut remotes: Vec<RemoteLine> = (repos.chain(skills).chain(plugins).chain(servers))
        .filter_map(|(line, source, history, read, names)| match source {
            Source::Remote(remote) => Some(RemoteLine {
                line,
                remote,
                history,
                read,
                names,
            }),
            Source::Local(_) => None,
        })
        .collect();
    remotes.sort_by_key(|remote| remote.line);
    remotes
}

/// What the lock pins for each of `remotes`, and for each other repository
/// that a marketplace in them names for `harness`, right after it. There is
/// one for each repository and ref, in that order. `elsewhere` has those that
/// the plan knows, for a marketplace on the host, or for each when the plan
/// is `whole`. A source the lock doesn't pin resolves, and its commit is
/// fetched into the download cache `cache`, with your git credentials if
/// `approving` approves them. So is the commit of each `SKILL`, `PLUGIN`, and
/// `MCP` that the cache doesn't hold, with your credentials when the source
/// needs them. An error comes with its line, and a refusal of your credentials
/// with none.
fn settle_sources(
    remotes: Vec<RemoteLine>,
    elsewhere: &[RemoteLine],
    whole: bool,
    harness: Harness,
    lock: &Lock,
    cache: &Path,
    approving: &mut Approving,
) -> Result<Vec<lock::Source>, (Option<usize>, String)> {
    let mut settled: Vec<lock::Source> = Vec::new();
    // The line, repository, and commit of each `SKILL`, `PLUGIN`, and `MCP`.
    let mut reads = Vec::new();
    // A marketplace that the plan may not have read is read here instead.
    let unread = |line: usize| !whole && remotes.iter().any(|remote| remote.line == line);
    let known = elsewhere.iter().filter(|other| !unread(other.line));
    let mut lines: Vec<RemoteLine> = remotes.iter().chain(known).cloned().collect();
    lines.sort_by_key(|remote| remote.line);
    let mut lines = VecDeque::from(lines);
    while let Some(RemoteLine {
        line,
        remote,
        history,
        read,
        names,
    }) = lines.pop_front()
    {
        let repository = &remote.repository;
        let reference = remote.reference.as_deref().unwrap_or(source::DEFAULT);
        let failed = |error: io::Error| (Some(line), format!("{repository}: {error}"));
        let refused = |refused| (None, refused);
        let earlier = (settled.iter())
            .find(|source| &source.repository == repository && source.reference == reference);
        let pinned = match (earlier, lock.source(repository, reference)) {
            (Some(earlier), _) => earlier.clone(),
            (None, locked) => {
                // Only another repository that the first plan didn't know
                // isn't approved yet.
                if locked.is_some_and(|locked| locked.credentials)
                    && approving.grants.credential(repository)
                {
                    approving.approve().map_err(refused)?;
                }
                let resolved = match locked {
                    Some(locked) => locked.resolved.clone(),
                    // A new resolution is fetched before the lock records
                    // it, so the lock records only a commit the remote has.
                    None => (approving
                        .anonymous_first(repository, |credentials| {
                            let resolved =
                                source::resolve(repository, reference, cache, credentials)?;
                            source::fetch(
                                repository,
                                &resolved.commit,
                                history,
                                cache,
                                credentials,
                            )?;
                            Ok(resolved)
                        })
                        .map_err(refused)?)
                    .map_err(failed)?,
                };
                let source = lock::Source {
                    repository: repository.clone(),
                    reference: reference.to_string(),
                    resolved,
                    credentials: false,
                };
                settled.push(source.clone());
                source
            }
        };
        let commit = pinned.resolved.commit;
        if unread(line) && !names.is_empty() {
            let fetched = approving
                .fetch(repository, &commit, cache)
                .map_err(refused)?
                .map_err(failed)?;
            let others = add::Layer::elsewhere(&remote, &pinned, &names, &fetched, harness);
            for remote in others.into_iter().rev() {
                lines.push_front(RemoteLine::other(line, remote));
            }
        }
        if read {
            reads.push((line, remote.repository, commit));
        }
    }
    // Each of those is read from a fetch of its one commit, which the cache
    // keeps apart by whether your credentials fetched it. A fetch that
    // finds a repository needs them makes each fetch of it again, with them.
    loop {
        let needed = approving.grants.credentials.len();
        for (line, repository, commit) in &reads {
            approving
                .fetch(repository, commit, cache)
                .map_err(|refused| (None, refused))?
                .map_err(|error| (Some(*line), format!("{repository}: {error}")))?;
        }
        if approving.grants.credentials.len() == needed {
            break;
        }
    }
    // Every ref of a repository that needs your credentials is marked.
    for source in &mut settled {
        source.credentials = approving.needs(&source.repository);
    }
    Ok(settled)
}

/// The error for an `AGENT` whose exact version `ap` doesn't support, on its
/// line. An error in any other line doesn't hide it. A channel's version is
/// known only once the lock is settled.
fn unsupported_version(instructions: &[Instruction]) -> Option<Error> {
    let first = lines_of(instructions, "AGENT").next()?;
    let agent = agent(first)?;
    if !lock::is_exact(&agent.version) {
        return None;
    }
    let error = ap::adapter::unsupported(agent.harness, &agent.version)?;
    Some(Error::new(first.line, error))
}

/// What `line`, an `AGENT`, names, if it can be read.
fn agent(line: &Instruction) -> Option<Agent> {
    Some(Settings::read(std::slice::from_ref(line)).ok()?.agent)
}

/// The error for an `EFFORT` that isn't the level that the name in `MODEL`
/// ends in, under a harness that reads a level there, on the line of the
/// `EFFORT`. An error in any other setting doesn't hide it.
fn level_conflict(instructions: &[Instruction]) -> Option<Error> {
    let named: Vec<Instruction> = (instructions.iter())
        .filter(|it| matches!(it.name.as_str(), "AGENT" | "MODEL" | "EFFORT"))
        .cloned()
        .collect();
    let settings = Settings::read(&named).ok()?;
    let (model, effort) = (settings.model.as_deref()?, settings.effort?);
    let level = ap::adapter::other_level(settings.agent.harness, model, effort)?;
    let model_line = line_of(instructions, "MODEL")?;
    let line = line_of(instructions, "EFFORT")?;
    Some(Error::new(
        line,
        format!(
            "`{}` on line {model_line} ends in the level `{level}`, so it conflicts with `{}`. \
             Remove this `EFFORT` line, or the level from the model's name",
            label(instructions, model_line),
            label(instructions, line),
        ),
    ))
}

/// The warning for an `EFFORT` that the locked harness doesn't take, on the
/// line of the `EFFORT`. The lock is settled, so it locks the harness that
/// `AGENT` names.
fn effort_warning(instructions: &[Instruction], lock: &Lock) -> Option<Error> {
    let settings = Settings::read(instructions).ok()?;
    let locked = lock.harness.as_ref()?;
    let effort = settings.effort?;
    let warning = ap::adapter::effort_warning(settings.agent.harness, &locked.version, effort);
    Some(Error::new(line_of(instructions, "EFFORT")?, warning?))
}

/// The warning for a `MODE` that the locked harness doesn't support with the
/// agent's `AUTH` method, on the line of `MODE` or else `AUTH`. The lock is
/// settled, so it locks the harness that `AGENT` names.
fn mode_warning(instructions: &[Instruction], lock: &Lock) -> Option<Error> {
    let settings = Settings::read(instructions).ok()?;
    let secrets = Secrets::read(instructions).ok()?;
    let locked = lock.harness.as_ref()?;
    let warning = ap::adapter::mode_warning(
        settings.agent.harness,
        &locked.version,
        settings.mode,
        secrets.auth,
    );
    let line = line_of(instructions, "MODE")
        .or_else(|| line_of(instructions, "AUTH"))
        .unwrap_or_else(|| agent_line(instructions));
    Some(Error::new(line, warning?))
}

/// What `ap build` calls the layer of the instruction on `line`: the
/// instruction and its arguments, as `ap fmt` prints them.
fn label(instructions: &[Instruction], line: usize) -> String {
    instructions
        .iter()
        .find(|instruction| instruction.line == line)
        .map(|instruction| {
            let mut label = instruction.name.clone();
            for argument in &instruction.arguments {
                label.push(' ');
                label.push_str(&agentfile::print_argument(argument));
            }
            label
        })
        .unwrap_or_default()
}

/// The line of the `AGENT` instruction, or 1 if there is none.
fn agent_line(instructions: &[Instruction]) -> usize {
    line_of(instructions, "AGENT").unwrap_or(1)
}

/// The line of the first instruction named `name`, if there is one.
fn line_of(instructions: &[Instruction], name: &str) -> Option<usize> {
    Some(lines_of(instructions, name).next()?.line)
}

/// Each instruction named `name`.
fn lines_of<'a>(
    instructions: &'a [Instruction],
    name: &'a str,
) -> impl Iterator<Item = &'a Instruction> {
    (instructions.iter()).filter(move |found| found.name == name)
}

/// The value of `result`, or `None` after adding its errors to `errors`.
fn take<T>(errors: &mut Vec<Error>, result: Result<T, Vec<Error>>) -> Option<T> {
    result.map_err(|found| errors.extend(found)).ok()
}

/// `server`, from an `MCP` source captured at `dir`, whose plugin data
/// directory is `data`, with the paths in it that name either made absolute,
/// as SPEC.md's MCP section says: [`CLAUDE_VARIABLES`] in its stdio
/// `command`, `args`, and `env`, [`AGENT_PLUGINS_VARIABLES`] in its `args`
/// and `env`, a relative `command`, an argument that `has_file` says is a
/// file in the source, and its `cwd`, with no `.` or `..` part. Its `env`
/// sets `PLUGIN_ROOT` to `dir`, and `PLUGIN_DATA` to `data`. A relative
/// `command` has a `/`, and starts with neither `/` nor a variable. The
/// reader has kept a `cwd` inside its root, and made a relative one start
/// with `./`. The error is what is wrong with the server.
fn in_source(
    mut server: Server,
    dir: &str,
    data: &str,
    has_file: impl Fn(&str) -> bool,
) -> Result<Server, String> {
    if let Transport::Stdio {
        command,
        args,
        env,
        cwd,
    } = &mut server.transport
    {
        if let Some(cwd) = cwd {
            let roots = [
                ("./", dir),
                ("${PLUGIN_ROOT}", dir),
                ("${PLUGIN_DATA}", data),
            ];
            let (root, rest) = (roots.into_iter())
                .find_map(|(prefix, root)| Some((root, cwd.strip_prefix(prefix)?)))
                .ok_or_else(|| {
                    format!("starts in `{cwd}`, outside its source and its plugin data directory")
                })?;
            let parts = ap::adapter::parts(rest);
            *cwd = [&[root], parts.as_slice()].concat().join("/");
        }
        let places = [dir, data];
        *command = replaced(command, &CLAUDE_VARIABLES, &places);
        for value in args.iter_mut().chain(env.values_mut()) {
            for variables in [&CLAUDE_VARIABLES, &AGENT_PLUGINS_VARIABLES] {
                *value = replaced(value, variables, &places);
            }
        }
        env.insert("PLUGIN_ROOT".to_string(), dir.to_string());
        env.insert("PLUGIN_DATA".to_string(), data.to_string());
        if command.contains('/') && !command.starts_with(['/', '$']) {
            if extensions::mcp::inside(command).is_none() {
                return Err(format!("runs `{command}`, which is outside the source"));
            }
            *command = format!("{dir}/{}", command.trim_start_matches("./"));
        }
        for arg in args {
            let file = arg.trim_start_matches("./");
            if has_file(file) {
                *arg = format!("{dir}/{file}");
            }
        }
    }
    Ok(server)
}

/// The directory that `server` starts in, if that is in `data`, a plugin data
/// directory, so `ap build` makes it.
fn starts_below(server: &Server, data: &str) -> Option<String> {
    match &server.transport {
        Transport::Stdio { cwd: Some(cwd), .. } if Path::new(cwd).starts_with(data) => {
            Some(cwd.clone())
        }
        _ => None,
    }
}

/// The label of the layer that holds the harness's configuration files,
/// which `ap run` reads one back from.
pub const CONFIGURATION: &str = "harness configuration";

/// The harness configuration layer, as an uncompressed EROFS image, for
/// the agent's `settings`, whose `POLICY` allows it to call an agent if
/// `calls`: the files the harness's adapter renders, the MCP servers in the
/// file the adapter manages when there is an `MCP` line, a plugin's server in
/// that file, or `ap`'s own, each empty directory in `made`, what the harness is
/// told of the `plugins` in a file, and the prompt at [`PROMPT`]. What it puts
/// in the agent's home is the agent's, so the harness can change it.
fn configuration(
    (settings, calls): (&Settings, bool),
    system: &[Vec<u8>],
    prompt: Option<&[u8]>,
    mcp: Option<&[Server]>,
    made: &[String],
    plugins: &[extensions::plugin::Plugin],
) -> io::Result<Vec<u8>> {
    let mut root = erofs::Dir::empty();
    for (path, content) in ap::adapter::files(settings.agent.harness, system, settings.mode) {
        root.put(path, text_file(content))?;
    }
    for dir in ap::adapter::config_dirs(settings.agent.harness) {
        root.make(dir)?;
    }
    for (path, content) in
        ap::adapter::extension_files(settings.agent.harness, (settings.os, calls), mcp, plugins)
    {
        root.put(path, text_file(content))?;
    }
    for dir in made {
        root.make(dir)?;
    }
    if let Some(prompt) = prompt {
        root.put(PROMPT, text_file(prompt.to_vec()))?;
    }
    let mut image = Vec::new();
    erofs::write_owned(root, &ap::add::owner, &mut image).map_err(|error| match error {
        erofs::Error::Io(error) => error,
        error => io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
    })?;
    Ok(image)
}

/// A file that anyone can read, holding `data`.
fn text_file(data: Vec<u8>) -> erofs::Node {
    erofs::Node::File(erofs::File {
        mode: 0o644,
        size: data.len() as u64,
        content: Box::new(Cursor::new(data)),
    })
}

/// Where the harness layer puts the harness, which its adapter starts.
pub fn harness_path(harness: Harness) -> String {
    ap::adapter::binary_path(harness)
}

/// Writes a layer into `layers` at `level` as `write` makes it. The store's
/// error comes back inside the error that `write` has of its own.
fn stream(
    layers: &::store::Layers,
    level: i8,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<io::Result<::store::WrittenLayer>> {
    let mut writer = match layers.writer(level) {
        Ok(writer) => writer,
        Err(error) => return Ok(Err(error)),
    };
    let mut out = Noting {
        out: &mut writer,
        failed: None,
    };
    let written = write(&mut out);
    if let Some(error) = out.failed {
        return Ok(Err(error));
    }
    written.map(|()| writer.finish())
}

/// Writes the harness layer into `layers` at `level` as an uncompressed EROFS
/// image, as [`stream`] does: each executable file [`ap::adapter::install`]
/// names, from the download cache `cache`. Each file is hashed as it is read,
/// and a digest that isn't the locked one is an error.
fn harness(
    locked: &Locked,
    cache: &Path,
    layers: &::store::Layers,
    level: i8,
) -> io::Result<io::Result<::store::WrittenLayer>> {
    let files = ap::adapter::install(locked);
    let main_path = cache.join(files[0].sha256);
    let shown = main_path.display();
    let mut root = erofs::Dir::empty();
    let mut streamed = Vec::new();
    for item in files {
        let path = cache.join(item.sha256);
        let (size, content): (u64, Box<dyn Read>) = match item.format {
            ap::adapter::DownloadFormat::Binary => {
                let file = open_cached(&item.what, &path)?;
                let size = file.metadata()?.len();
                let hash = Rc::new(RefCell::new(Sha256Context::new()));
                let content = Hashing {
                    file,
                    hash: Rc::clone(&hash),
                };
                streamed.push((item.sha256, path, hash));
                (size, Box::new(content))
            }
            ap::adapter::DownloadFormat::Zstd => unpacked(&item.what, &path, item.sha256)?,
            ap::adapter::DownloadFormat::TarGz(member) => {
                unpacked_targz(&item.what, &path, item.sha256, member)?
            }
        };
        root.put(&item.path, executable(size, content))?;
    }
    stream(layers, level, |out| {
        erofs::write(root, out).map_err(|error| {
            let kind = match &error {
                erofs::Error::Io(error) => error.kind(),
                _ => io::ErrorKind::InvalidData,
            };
            io::Error::new(kind, format!("{shown}: {error}"))
        })?;
        for (sha256, path, hash) in streamed {
            check_digest(sha256, &path, &hash)?;
        }
        Ok(())
    })
}

/// An executable file of `size` bytes, which `content` reads.
fn executable(size: u64, content: Box<dyn Read>) -> erofs::Node {
    erofs::Node::File(erofs::File {
        mode: 0o755,
        size,
        content,
    })
}

/// The file at `path` in the download cache, which `what` is installed
/// from.
fn open_cached(what: &str, path: &Path) -> io::Result<fs::File> {
    let shown = path.display();
    // Nonblocking, so that a FIFO fails the check below instead of waiting
    // for a writer. A regular file reads the same either way.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => io::Error::new(
                error.kind(),
                format!("{what} isn't in the download cache at {shown}"),
            ),
            _ => io::Error::new(error.kind(), format!("{shown}: {error}")),
        })?;
    paths::regular(file, path)
}

/// Reads the cached download for `what` at `path` and checks its SHA-256
/// digest before anything unpacks it.
fn read_verified(what: &str, path: &Path, sha256: &str) -> io::Result<Vec<u8>> {
    let hash = Rc::new(RefCell::new(Sha256Context::new()));
    let mut bytes = Vec::new();
    Hashing {
        file: open_cached(what, path)?,
        hash: Rc::clone(&hash),
    }
    .read_to_end(&mut bytes)?;
    check_digest(sha256, path, &hash)?;
    Ok(bytes)
}

fn unpacking_error(what: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: unpacking {what}: {error}", path.display()),
    )
}

/// The size of the binary in the zstd frame at `path`, which `what` is
/// installed from and whose digest must be `sha256`, and a reader of it. The
/// frame is read whole and checked before it is unpacked, so only the locked
/// file is. Unpacking it once first gives the binary's size without holding
/// the binary.
fn unpacked(what: &str, path: &Path, sha256: &str) -> io::Result<(u64, Box<dyn Read>)> {
    let frame = read_verified(what, path, sha256)?;
    let unpacking = |error| unpacking_error(what, path, error);
    let mut counting = unzstd(&frame[..]).map_err(unpacking)?;
    let size = io::copy(&mut counting, &mut io::sink()).map_err(unpacking)?;
    Ok((
        size,
        Box::new(unzstd(Cursor::new(frame)).map_err(unpacking)?),
    ))
}

/// The size of the binary `member` in the gzip-compressed tar archive at
/// `path`, which `what` is installed from and whose digest must be `sha256`,
/// and a reader of it. The archive is read whole and checked against `sha256`
/// before it is unpacked, then scanned once to verify the gzip trailer and
/// find `member` without holding the unpacked binary in memory.
fn unpacked_targz(
    what: &str,
    path: &Path,
    sha256: &str,
    member: &str,
) -> io::Result<(u64, Box<dyn Read>)> {
    let archive = read_verified(what, path, sha256)?;
    let unpacking = |error| unpacking_error(what, path, error);
    let (offset, size) = ap::targz::find_tar_member(
        ap::targz::GzipReader::new(&archive[..]).map_err(unpacking)?,
        member,
    )
    .map_err(unpacking)?;
    let mut reader = ap::targz::GzipReader::new(Cursor::new(archive)).map_err(unpacking)?;
    let skipped =
        io::copy(&mut reader.by_ref().take(offset), &mut io::sink()).map_err(unpacking)?;
    if skipped != offset {
        return Err(unpacking(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated tar archive",
        )));
    }
    Ok((size, Box::new(reader.take(size))))
}

/// Checks that the file at `path`, read whole into `hash`, has the digest
/// `sha256`.
fn check_digest(sha256: &str, path: &Path, hash: &RefCell<Sha256Context>) -> io::Result<()> {
    let actual = ::store::hex(hash.replace(Sha256Context::new()).finish());
    if actual != sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} has digest {actual}, not the {sha256} that Agentfile.lock locks",
                path.display(),
            ),
        ));
    }
    Ok(())
}

/// A reader of the binary in the zstd frame that `frame` reads.
fn unzstd<R: Read>(frame: R) -> io::Result<StreamingDecoder<R, FrameDecoder>> {
    StreamingDecoder::new(frame)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

/// A file that adds what is read from it to a hash.
struct Hashing {
    file: fs::File,
    hash: Rc<RefCell<Sha256Context>>,
}

impl Read for Hashing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.file.read(buf)?;
        self.hash.borrow_mut().update(&buf[..read]);
        Ok(read)
    }
}

/// A writer that keeps the error of a write to `out`, so that an error of
/// the store isn't taken for one of what is written to it.
struct Noting<'a> {
    out: &'a mut dyn Write,
    failed: Option<io::Error>,
}

impl Noting<'_> {
    /// Keeps the error of `result`, and gives one of its kind in its place.
    fn note<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        result.map_err(|error| {
            let kind = error.kind();
            // What writes to this tries an interrupted write again.
            if kind != io::ErrorKind::Interrupted {
                self.failed = Some(error);
            }
            kind.into()
        })
    }
}

impl Write for Noting<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.out.write(buf);
        self.note(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        let flushed = self.out.flush();
        self.note(flushed)
    }
}

/// The harness layer's key. Its image is a function of the harness and the
/// digests of the files that a guest on this host has it from.
fn harness_key(locked: &Locked) -> String {
    let mut hash = Sha256Context::new();
    hash.update(b"harness\0");
    hash.update(locked.harness.name().as_bytes());
    hash.update(b"\0");
    let files = locked.own();
    if let Some(program) = files.program.digest() {
        hash.update(program.as_bytes());
    }
    if let Some(host) = files.code_mode_host.digest() {
        hash.update(b"\0");
        hash.update(host.as_bytes());
    }
    if let Some(bwrap) = files.bwrap.digest() {
        hash.update(b"\0bwrap\0");
        hash.update(bwrap.as_bytes());
    }
    ::store::hex(hash.finish())
}

/// An OS layer's key, from its name and the digest it is pinned to for this
/// host.
fn os_key(image: &lock::Image) -> String {
    let mut hash = Sha256Context::new();
    hash.update(format!("OS {}\0", image.layer.name()).as_bytes());
    hash.update(image.own().as_bytes());
    ::store::hex(hash.finish())
}

/// The harness configuration's key. The image is a function of everything it
/// was rendered from, so its hash keys it.
fn configuration_key(image: &[u8]) -> String {
    let mut hash = Sha256Context::new();
    hash.update(b"harness configuration\0");
    hash.update(image);
    ::store::hex(hash.finish())
}

/// The key of a `SEAL`'s layer. It comes from the ciphertext, which says
/// nothing of the value.
fn sealed_key(ciphertext: &[u8]) -> String {
    let mut hash = Sha256Context::new();
    hash.update(b"SEAL\0");
    hash.update(ciphertext);
    ::store::hex(hash.finish())
}

/// Seals the value of each `SEAL` line, as [`ap::seal::seal`] does, and returns
/// each with its line. `old` is the agent's last build, whose ciphertext it
/// keeps while that is still good. An error about a line is shown by `at`.
fn seal(
    instructions: &[Instruction],
    places: &Places,
    old: Option<&::store::Agent>,
    layers: &::store::Layers,
    at: &dyn Fn(usize, &dyn fmt::Display) -> String,
) -> Result<Vec<(usize, ap::seal::Sealed)>, String> {
    let Some(first) = line_of(instructions, "SEAL") else {
        return Ok(Vec::new());
    };
    let file = super::secret::configured("recipients").map_err(failed)?;
    let recipients = ap::seal::Recipients::read(&file).map_err(failed)?;
    let mut lines = Vec::new();
    let mut values = Vec::new();
    for seal in instructions.iter().filter(|it| it.name == "SEAL") {
        let name = seal.arguments.first().map_or("", String::as_str);
        let value = super::secret::value(name, &format!("`SEAL {name}`"))
            .map_err(|error| at(seal.line, &error))?;
        lines.push(seal.line);
        values.push((name, value));
    }
    let kept = |hash: &str| {
        let sealed = old?.sealed.iter().find(|sealed| sealed.hash == hash)?;
        // One that the store lost, or that is damaged, is sealed again.
        layers.get(&sealed.layer.digest).ok()
    };
    let ask = || {
        super::secret::new_passphrase().map_err(|error| {
            at(
                first,
                &format!(
                    "`SEAL` needs a passphrase, but {error}. To seal without one, put SSH public keys in {}, one on each line",
                    file.display()
                ),
            )
        })
    };
    let sealed = ap::seal::seal(&places.root, &recipients, &values, kept, ask)?;
    Ok(lines.into_iter().zip(sealed).collect())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    /// An empty directory of the test's own, at its canonical path.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ap-build-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    // The parts of each pair but the third join to one text, with `/` between
    // the first two and a line break before the ref.
    #[test]
    fn two_mcp_sources_never_share_the_directory_of_their_files() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let of_commit = [
            format!("https://git.example.com/a/b/src/commit/{commit}/c"),
            format!("https://git.example.com/a/b/c@{commit}"),
        ];
        let pairs = [
            [
                "https://git.example.com/a/b/c/src/branch/main/d",
                "https://git.example.com/a/b/src/branch/main/c/d",
            ],
            [&of_commit[0], &of_commit[1]],
            ["a/b/c@v1", "a/b/c@v2"],
            [
                "https://git.example.com/a/b/src/commit/y/x%0Ac",
                "https://git.example.com/a/b/src/commit/c%0Ay/x",
            ],
        ];
        for pair in pairs {
            let ids = pair.map(|source| {
                let instructions = agentfile::parse(&format!("AGENT claude\nMCP {source}\n"));
                let sources = Sources::read(&instructions.unwrap()).unwrap();
                match &sources.mcp[..] {
                    [Mcp::Declared { source, .. }] => source_id(&whole_source(source)),
                    other => panic!("{source}: {other:?}"),
                }
            });
            assert_ne!(ids[0], ids[1], "{pair:?}");
        }
    }

    /// What [`read`] returns for the agent in `root/agent`, whose Agentfile is
    /// `agentfile`, and whose lockfile is `lockfile` if there is one, with
    /// its home and its download cache in `root`, as far as `reach` goes.
    fn reading(root: &Path, agentfile: &str, lockfile: Option<&str>, reach: Reach) -> Reading {
        let context = root.join("agent");
        fs::create_dir_all(&context).unwrap();
        fs::write(context.join("Agentfile"), agentfile).unwrap();
        if let Some(lockfile) = lockfile {
            fs::write(context.join("Agentfile.lock"), lockfile).unwrap();
        }
        let located = locate(Some(&context)).unwrap();
        let cache = root.join("cache");
        read(&located, &root.join("home"), Some(&cache), reach, false).unwrap()
    }

    /// What [`read`] finds in the agent in `root/agent`, whose Agentfile is
    /// `agentfile`, and whose lockfile is `lockfile` if there is one, with
    /// its home and its download cache in `root`, as far as `reach` goes.
    fn found(root: &Path, agentfile: &str, lockfile: Option<&str>, reach: Reach) -> Vec<Finding> {
        reading(root, agentfile, lockfile, reach).findings
    }

    /// The grants in their text form, `listed`, as you approved them.
    fn approved(listed: &str) -> Reach {
        Reach::Approved(Some(Box::new(Grants::from_str(listed).unwrap())))
    }

    fn not_checked(line: usize, why: &str) -> Finding {
        Finding {
            line,
            level: Level::Warning,
            message: format!("not checked: {why}"),
        }
    }

    /// A build that fails puts back what was there before it wrote, or what
    /// a session put there between two of its writes.
    #[test]
    fn a_failed_build_puts_back_what_its_last_change_replaced() {
        let root = scratch("lockfile-back").canonicalize().unwrap();
        let path = root.join("Agentfile.lock");
        let digest = "0".repeat(64);
        let old = format!("HARNESS claude 2.1.3 {digest}\nSOURCE url HEAD - {COMMIT}\n");
        for model in ["", "MODEL - claude-opus-5-5\n"] {
            fs::write(&path, &old).unwrap();
            let mut lock = Lock::read(&old).unwrap();
            let mut lockfile = Lockfile {
                path: &path,
                context: &root,
                known: lock.clone(),
                model: Some((Harness::Claude, None)),
                before: None,
            };
            lockfile.write(&mut lock, false).unwrap();
            let changed = format!("{}{model}", lock.text());
            fs::write(&path, &changed).unwrap();
            lock.sources[0].credentials = true;
            lockfile.write(&mut lock, false).unwrap();
            let written = fs::read_to_string(&path).unwrap();
            assert_eq!(
                written,
                changed.replace(COMMIT, &format!("{COMMIT} credentials"))
            );
            drop(lockfile);
            let left = fs::read_to_string(&path).unwrap();
            assert_eq!(
                left,
                if model.is_empty() {
                    old.as_str()
                } else {
                    &changed
                }
            );
        }
        fs::remove_dir_all(&root).unwrap();
    }

    const COMMIT: &str = "5f0c6e1b2a3d4c5b6a7f8e9d0c1b2a3f4e5d6c7b";

    /// Two lines that name one source that the lockfile doesn't pin give
    /// one warning, on the first, and reading as `ap build` does gives none,
    /// because it fetches the source.
    #[test]
    fn a_source_the_lockfile_does_not_pin_is_not_checked_once() {
        let root = scratch("unpinned");
        let agentfile = "AGENT claude\n\
                         SKILL skillful/skills/alpha@main\n\
                         SKILL skillful/skills/beta@main\n";
        let unapproved = found(&root, agentfile, None, Reach::Approved(None));
        let built = found(&root, agentfile, None, Reach::All);
        fs::remove_dir_all(&root).unwrap();

        let why = "Agentfile.lock doesn't pin https://github.com/skillful/skills@main. \
                   Run `ap build` to fetch it";
        assert_eq!(unapproved, [not_checked(2, why)]);
        assert_eq!(built, []);
    }

    /// Two refs that the lockfile pins to one commit, which the download
    /// cache doesn't hold, give one warning, on the first line.
    #[test]
    fn a_commit_the_download_cache_does_not_hold_is_not_checked_once() {
        let root = scratch("uncached");
        let agentfile = "AGENT claude\n\
                         SKILL skillful/skills/alpha@main\n\
                         SKILL skillful/skills/beta@v1\n";
        let lockfile = format!(
            "SOURCE https://github.com/skillful/skills main refs/heads/main {COMMIT}\n\
             SOURCE https://github.com/skillful/skills v1 refs/tags/v1 {COMMIT}\n"
        );
        let unapproved = found(&root, agentfile, Some(&lockfile), Reach::Approved(None));
        fs::remove_dir_all(&root).unwrap();

        let why = format!(
            "the download cache doesn't hold https://github.com/skillful/skills at {COMMIT}. \
             Run `ap build` to fetch it"
        );
        assert_eq!(unapproved, [not_checked(2, &why)]);
    }

    /// Two refs of a source whose fetch needed your git credentials give one
    /// warning, on the first line, until your approval covers them. Then
    /// the source is looked for in the download cache.
    #[test]
    fn a_source_that_needs_credentials_you_did_not_approve_is_not_checked_once() {
        let root = scratch("credentials");
        let agentfile = "AGENT claude\n\
                         SKILL skillful/private/alpha@main\n\
                         SKILL skillful/private/beta@v1\n";
        let lockfile = format!(
            "SOURCE https://github.com/skillful/private main refs/heads/main {COMMIT} credentials\n\
             SOURCE https://github.com/skillful/private v1 refs/tags/v1 {COMMIT} credentials\n"
        );
        let unapproved = found(&root, agentfile, Some(&lockfile), Reach::Approved(None));
        let other =
            approved("CREDENTIALS https://github.com/skillful/other\nNETWORK +\nPOLICY +\n");
        let other = found(&root, agentfile, Some(&lockfile), other);
        let covered =
            approved("CREDENTIALS https://github.com/skillful/private\nNETWORK +\nPOLICY +\n");
        let covered = found(&root, agentfile, Some(&lockfile), covered);
        fs::remove_dir_all(&root).unwrap();

        let why = "https://github.com/skillful/private needs your git credentials, and the \
                   Agentfile's approval doesn't cover them. Run `ap build` to approve them";
        assert_eq!(unapproved, [not_checked(2, why)]);
        assert_eq!(other, [not_checked(2, why)]);
        let uncached = format!(
            "the download cache doesn't hold https://github.com/skillful/private at {COMMIT}. \
             Run `ap build` to fetch it"
        );
        assert_eq!(covered, [not_checked(2, &uncached)]);
    }

    /// A lockfile that links outside the build context gives one warning,
    /// on the `AGENT` line, for itself and for each source it pins. It is
    /// read only when the approval passed in covers where it leads, which
    /// an approval from the Agentfile's own lines rarely does.
    #[test]
    fn a_lockfile_that_links_outside_the_context_is_not_checked_once() {
        let root = scratch("linked-lock");
        let agentfile = "AGENT claude\n\
                         SKILL skillful/skills/alpha@main\n\
                         SKILL skillful/skills/beta@v1\n";
        let pins = root.join("pins.lock");
        let lockfile = format!(
            "SOURCE https://github.com/skillful/skills main refs/heads/main {COMMIT}\n\
             SOURCE https://github.com/skillful/skills v1 refs/tags/v1 {COMMIT}\n"
        );
        fs::write(&pins, lockfile).unwrap();
        fs::create_dir(root.join("agent")).unwrap();
        std::os::unix::fs::symlink(&pins, root.join("agent/Agentfile.lock")).unwrap();
        let unapproved = found(&root, agentfile, None, Reach::Approved(None));
        let listed = format!("PATH {}\nNETWORK +\nPOLICY +\n", pins.display());
        let covered = found(&root, agentfile, None, approved(&listed));
        fs::remove_dir_all(&root).unwrap();

        let why = "Agentfile.lock links outside the build context, so nothing it pins was read";
        assert_eq!(unapproved, [not_checked(1, why)]);
        let uncached = format!(
            "the download cache doesn't hold https://github.com/skillful/skills at {COMMIT}. \
             Run `ap build` to fetch it"
        );
        assert_eq!(covered, [not_checked(2, &uncached)]);
    }

    /// A directory beside the agent's, which holds a file that `SYSTEM` and
    /// `PROMPT` both name, a directory that `ADD` and `SHARE` both name, the
    /// sources of a `SKILL`, an `MCP`, and a `PLUGIN`, and a lockfile that
    /// pins nothing. It returns the directory, and an Agentfile that names
    /// each of them by its absolute path.
    fn outside(root: &Path) -> (PathBuf, String) {
        let outside = root.join("outside");
        let skill = outside.join("skills/review");
        let plugin = outside.join("plugins/.claude-plugin");
        for dir in [
            &outside.join("added"),
            &skill,
            &outside.join("mcp"),
            &plugin,
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(outside.join("notes.md"), "Be brief.\n").unwrap();
        fs::write(outside.join("pins.lock"), "# It pins nothing.\n").unwrap();
        fs::write(outside.join("added/data.txt"), "data\n").unwrap();
        let skill_md = "---\nname: review\ndescription: Reviews a change.\n---\nReview it.\n";
        fs::write(skill.join("SKILL.md"), skill_md).unwrap();
        fs::write(outside.join("mcp/.mcp.json"), "{\"mcpServers\": {}}\n").unwrap();
        fs::write(plugin.join("plugin.json"), "{\"name\": \"tools\"}\n").unwrap();
        let o = outside.display();
        let agentfile = format!(
            "AGENT claude\n\
             SYSTEM {o}/notes.md\n\
             PROMPT {o}/notes.md\n\
             ADD {o}/added /opt/added\n\
             SKILL {o}/skills\n\
             MCP {o}/mcp\n\
             PLUGIN {o}/plugins\n\
             SHARE {o}/added /srv/shared\n"
        );
        (outside, agentfile)
    }

    /// Each host path outside the build context that no approval covers
    /// gets one warning, on the first line that names it, however many
    /// lines read it.
    #[test]
    fn a_host_path_outside_the_context_that_no_approval_covers_is_not_checked_once() {
        let root = scratch("outside");
        let (outside, agentfile) = outside(&root);
        let unapproved = found(&root, &agentfile, None, Reach::Approved(None));
        let o = outside.display();
        let notes = approved(&format!("PATH {o}/notes.md\nNETWORK +\nPOLICY +\n"));
        let notes = found(&root, &agentfile, None, notes);
        fs::remove_dir_all(&root).unwrap();

        let why = |line: usize, name: &str| {
            let why = format!(
                "{o}/{name} is outside the build context, and the Agentfile's approval doesn't \
                 cover it. Run `ap build` to approve it"
            );
            not_checked(line, &why)
        };
        let expected = [
            why(2, "notes.md"),
            why(4, "added"),
            why(5, "skills"),
            why(6, "mcp"),
            why(7, "plugins"),
        ];
        assert_eq!(unapproved, expected);
        assert_eq!(notes, expected[1..]);
    }

    /// What inotify reports opened or read in a directory and each directory
    /// below it, as they were when it began to watch them. It leaves out
    /// directories, which other programs list, such as one that cleans
    /// `/tmp`, so that it reports only what reading a file opened.
    #[cfg(target_os = "linux")]
    struct Watch {
        events: fs::File,
        /// The directory of each watch.
        dirs: HashMap<i32, PathBuf>,
    }

    #[cfg(target_os = "linux")]
    impl Watch {
        fn new(root: &Path) -> Watch {
            use std::os::fd::FromRawFd;
            use std::os::unix::ffi::OsStrExt;

            // SAFETY: inotify_init1 takes no pointers.
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            assert!(fd >= 0, "{}", io::Error::last_os_error());
            // SAFETY: inotify_init1 returned a new descriptor that nothing
            // else owns.
            let events = unsafe { fs::File::from_raw_fd(fd) };
            let mut dirs = HashMap::new();
            let mut left = vec![root.to_path_buf()];
            while let Some(dir) = left.pop() {
                let name = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
                let mask = libc::IN_OPEN | libc::IN_ACCESS;
                // SAFETY: the descriptor is open, and the name is a valid C
                // string that outlives the call.
                let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), mask) };
                assert!(watch >= 0, "{}", io::Error::last_os_error());
                for entry in fs::read_dir(&dir).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_dir() {
                        left.push(entry.path());
                    }
                }
                dirs.insert(watch, dir);
            }
            Watch { events, dirs }
        }

        /// Each file that was opened or read since the last call, once, in
        /// order.
        fn opened(&mut self) -> Vec<PathBuf> {
            let mut opened: Vec<PathBuf> = Vec::new();
            let mut buffer = vec![0u8; 64 << 10];
            loop {
                let read = match self.events.read(&mut buffer) {
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("{error}"),
                };
                // Each event is a watch, a mask, a cookie, and the length
                // of the name that follows, padded with NULs.
                let mut event = &buffer[..read];
                while event.len() >= 16 {
                    let field =
                        |at: usize| u32::from_ne_bytes(event[at..at + 4].try_into().unwrap());
                    let (watch, mask, len) = (field(0) as i32, field(4), field(12) as usize);
                    let name = &event[16..16 + len];
                    let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(len)];
                    let path = self.dirs[&watch].join(String::from_utf8_lossy(name).as_ref());
                    if mask & libc::IN_ISDIR == 0 && !opened.contains(&path) {
                        opened.push(path);
                    }
                    event = &event[16 + len..];
                }
            }
            opened
        }
    }

    /// Reading opens nothing outside the build context that no approval
    /// covers, through a line or the lockfile. Once an approval covers each
    /// path, reading opens a file in each of them, which shows that the
    /// watch would have seen it.
    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_outside_the_context_is_read_without_its_approval() {
        let root = scratch("unread");
        let (outside, agentfile) = outside(&root);
        fs::create_dir(root.join("agent")).unwrap();
        let lockfile = root.join("agent/Agentfile.lock");
        std::os::unix::fs::symlink(outside.join("pins.lock"), lockfile).unwrap();
        let mut watch = Watch::new(&outside);
        let unapproved = found(&root, &agentfile, None, Reach::Approved(None));
        let opened_unapproved = watch.opened();
        let o = outside.display();
        let every = approved(&format!(
            "PATH {o}/notes.md\nPATH {o}/added\nPATH {o}/skills\nPATH {o}/mcp\n\
             PATH {o}/plugins\nPATH {o}/pins.lock\nNETWORK +\nPOLICY +\n"
        ));
        let covered = found(&root, &agentfile, None, every);
        let opened_covered = watch.opened();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(opened_unapproved, Vec::<PathBuf>::new());
        assert_eq!(unapproved.len(), 6, "{unapproved:?}");
        assert_eq!(covered, [], "{covered:?}");
        let read = [
            "notes.md",
            "added/data.txt",
            "skills/review/SKILL.md",
            "mcp/.mcp.json",
            "plugins/.claude-plugin/plugin.json",
            "pins.lock",
        ];
        for name in read {
            let path = outside.join(name);
            assert!(
                opened_covered.contains(&path),
                "{path:?} in {opened_covered:?}"
            );
        }
    }

    /// A valid `SKILL.md` for `name`, padded to at least `min_bytes`.
    fn skill_bytes(name: &str, min_bytes: usize) -> Vec<u8> {
        let mut out =
            format!("---\nname: {name}\ndescription: Skill {name}.\n---\nBody.\n").into_bytes();
        if out.len() < min_bytes {
            out.resize(min_bytes - 1, b'x');
            out.push(b'\n');
        }
        out
    }

    /// Writes `files` (relative to `root/agent`) onto disk.
    fn write_agent_files(root: &Path, files: &[(&str, &[u8])]) {
        let agent = root.join("agent");
        for (rel, bytes) in files {
            let path = agent.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
    }

    /// Builds a bare git repository in `cache/git/<commit>` holding `files`,
    /// without starting `git`, and returns its commit id.
    fn cached_repo(root: &Path, files: &[(&str, Vec<u8>)]) -> git::Id {
        enum Node {
            File(Vec<u8>),
            Dir(BTreeMap<String, Node>),
        }
        fn insert(dir: &mut BTreeMap<String, Node>, parts: &[&str], data: Vec<u8>) {
            match parts {
                [name] => {
                    dir.insert((*name).to_string(), Node::File(data));
                }
                [head, tail @ ..] => {
                    let child = dir
                        .entry((*head).to_string())
                        .or_insert_with(|| Node::Dir(BTreeMap::new()));
                    let Node::Dir(map) = child else {
                        panic!("file and directory collide at {head}");
                    };
                    insert(map, tail, data);
                }
                [] => panic!("empty path"),
            }
        }
        fn write_tree(repo: &git::Repository, dir: BTreeMap<String, Node>) -> git::Id {
            let mut entries = Vec::new();
            for (name, node) in dir {
                let (mode, id) = match node {
                    Node::File(data) => {
                        let id = repo
                            .write(&git::Object {
                                kind: git::Kind::Blob,
                                data,
                            })
                            .unwrap();
                        (0o100644, id)
                    }
                    Node::Dir(sub) => (0o40000, write_tree(repo, sub)),
                };
                entries.push(git::TreeEntry {
                    mode,
                    name: name.into_bytes(),
                    id,
                });
            }
            repo.write(&git::Object::tree(entries)).unwrap()
        }

        let mut tree = BTreeMap::new();
        for (path, data) in files {
            let parts: Vec<&str> = path.split('/').collect();
            insert(&mut tree, &parts, data.clone());
        }
        let git_cache = root.join("cache/git");
        fs::create_dir_all(&git_cache).unwrap();
        let staging = git_cache.join("staging");
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir_all(&staging).unwrap();
        let repo = git::Repository::at(&staging);
        let root_tree = write_tree(&repo, tree);
        let commit = git::Object::new_commit(root_tree, &[], "Test <t@example.com>", 0, "init\n");
        let id = repo.write(&commit).unwrap();
        let dest = git_cache.join(id.to_string());
        let _ = fs::remove_dir_all(&dest);
        fs::rename(&staging, &dest).unwrap();
        id
    }

    /// Under `Reach::Approved(_)`, a local or remote `SKILL.md` longer than
    /// `lint::MAX_FILE` with `name: synced` under `AGENT claude` emits no
    /// `unloaded` contract warning in `Reading::findings`, while `Reach::All`
    /// still emits both warnings.
    #[test]
    fn oversized_synced_skill_emits_no_unloaded_warning_when_bounded() {
        let root = scratch("oversized-synced");
        let big_synced = skill_bytes("synced", lint::MAX_FILE + 1);
        write_agent_files(&root, &[("skills/synced/SKILL.md", &big_synced)]);
        let commit = cached_repo(&root, &[("synced/SKILL.md", big_synced)]);
        let url = "https://github.com/skillful/synced";
        let lockfile = format!("SOURCE {url} main refs/heads/main {commit}\n");

        let local_agentfile = "AGENT claude\nSKILL ./skills\n";
        let local_bounded = reading(&root, local_agentfile, None, Reach::Approved(None));
        let local_all = reading(&root, local_agentfile, None, Reach::All);

        let remote_agentfile = "AGENT claude\nSKILL skillful/synced@main\n";
        let remote_bounded = reading(
            &root,
            remote_agentfile,
            Some(&lockfile),
            Reach::Approved(None),
        );
        let remote_all = reading(&root, remote_agentfile, Some(&lockfile), Reach::All);

        // At exactly `lint::MAX_FILE`, both local and remote still emit the warning.
        let at_synced = skill_bytes("synced", lint::MAX_FILE);
        write_agent_files(&root, &[("at/synced/SKILL.md", &at_synced)]);
        let at_commit = cached_repo(&root, &[("synced/SKILL.md", at_synced)]);
        let at_url = "https://github.com/skillful/synced-at";
        let at_lock = format!("SOURCE {at_url} main refs/heads/main {at_commit}\n");
        let local_at = reading(
            &root,
            "AGENT claude\nSKILL ./at\n",
            None,
            Reach::Approved(None),
        );
        let remote_at = reading(
            &root,
            "AGENT claude\nSKILL skillful/synced-at@main\n",
            Some(&at_lock),
            Reach::Approved(None),
        );
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(local_bounded.findings, [], "{:?}", local_bounded.findings);
        assert_eq!(local_all.findings.len(), 1, "{:?}", local_all.findings);
        assert_eq!(local_all.findings[0].line, 2);
        assert_eq!(local_all.findings[0].level, Level::Warning);
        assert!(
            local_all.findings[0].message.contains("`synced`"),
            "{:?}",
            local_all.findings[0]
        );

        assert_eq!(remote_bounded.findings, [], "{:?}", remote_bounded.findings);
        assert_eq!(remote_all.findings.len(), 1, "{:?}", remote_all.findings);
        assert_eq!(remote_all.findings[0].line, 2);
        assert_eq!(remote_all.findings[0].level, Level::Warning);
        assert!(
            remote_all.findings[0].message.contains("`synced`"),
            "{:?}",
            remote_all.findings[0]
        );

        assert_eq!(local_at.findings.len(), 1, "{:?}", local_at.findings);
        assert_eq!(local_at.findings[0].level, Level::Warning);
        assert!(local_at.findings[0].message.contains("`synced`"));
        assert_eq!(remote_at.findings.len(), 1, "{:?}", remote_at.findings);
        assert_eq!(remote_at.findings[0].level, Level::Warning);
        assert!(remote_at.findings[0].message.contains("`synced`"));
    }

    /// Under `Reach::Approved(_)`, a `SKILL.md` longer than `lint::MAX_FILE`
    /// whose name matches another skill (in the same local or remote `SKILL`
    /// directory, across two `SKILL` lines, or in one Codex plugin) emits no
    /// duplicate-name error in `Reading::findings`, keeps warnings from other
    /// lines, and passes the oversized skill text to `Reading::texts` if the
    /// harness loads the skill, and otherwise warns that it doesn't, while
    /// `Reach::All` still reports the errors.
    #[test]
    fn oversized_duplicate_skill_emits_no_error_and_keeps_other_warnings_when_bounded() {
        let root = scratch("oversized-dup");
        let big = |name: &str| skill_bytes(name, lint::MAX_FILE + 1);
        let small = |name: &str| skill_bytes(name, 0);

        // 1. Same local `SKILL` directory (`one_name_each`) + warning on another line.
        write_agent_files(
            &root,
            &[
                ("both/a/dup/SKILL.md", &big("dup")),
                ("both/b/dup/SKILL.md", &small("dup")),
                ("warn/synced/SKILL.md", &small("synced")),
            ],
        );
        let agentfile = "AGENT claude\nSKILL ./both\nSKILL ./warn\n";
        let bounded = reading(&root, agentfile, None, Reach::Approved(None));
        let all = reading(&root, agentfile, None, Reach::All);
        let warns = |reading: &Reading, expected: &[(usize, &str)]| {
            let mut found: Vec<&Finding> = reading.findings.iter().collect();
            found.sort_by_key(|finding| finding.line);
            assert_eq!(found.len(), expected.len(), "{found:?}");
            for (finding, (line, part)) in found.iter().zip(expected) {
                assert_eq!(finding.line, *line, "{found:?}");
                assert_eq!(finding.level, Level::Warning, "{found:?}");
                assert!(finding.message.contains(part), "{found:?}");
            }
        };
        let (long, synced) = ("never loads the skill `dup`", "`synced`");
        warns(&bounded, &[(2, long), (3, synced)]);
        let sizes = |reading: &Reading| -> Vec<usize> {
            let texts = reading.texts.skills.iter();
            texts.map(|skill| skill.text.len()).collect()
        };
        let loaded = [small("dup").len()];
        assert_eq!(sizes(&bounded), loaded);
        assert_eq!(all.findings.len(), 1, "{:?}", all.findings);
        assert_eq!(all.findings[0].line, 2);
        assert_eq!(all.findings[0].level, Level::Error);
        assert!(
            all.findings[0]
                .message
                .contains("two skills are named `dup`"),
            "{:?}",
            all.findings[0]
        );

        // 2. Same remote `SKILL` directory (`one_name_each`) + warning on another line.
        let commit_both = cached_repo(
            &root,
            &[
                ("a/dup/SKILL.md", big("dup")),
                ("b/dup/SKILL.md", small("dup")),
            ],
        );
        let url_both = "https://github.com/skillful/both";
        let lockfile = format!("SOURCE {url_both} main refs/heads/main {commit_both}\n");
        let agentfile = "AGENT claude\nSKILL skillful/both@main\nSKILL ./warn\n";
        let bounded = reading(&root, agentfile, Some(&lockfile), Reach::Approved(None));
        let all = reading(&root, agentfile, Some(&lockfile), Reach::All);
        warns(&bounded, &[(2, long), (3, synced)]);
        assert_eq!(sizes(&bounded), loaded);
        assert_eq!(all.findings.len(), 1, "{:?}", all.findings);
        assert_eq!(all.findings[0].line, 2);
        assert_eq!(all.findings[0].level, Level::Error);
        assert!(
            all.findings[0]
                .message
                .contains("two skills are named `dup`"),
            "{:?}",
            all.findings[0]
        );

        // 3. Across two `SKILL` lines (local + local and remote + local), beside
        //    an oversized skill of a plugin + warning on another line.
        write_agent_files(
            &root,
            &[
                ("s-big/dup/SKILL.md", &big("dup")),
                ("s-small/dup/SKILL.md", &small("dup")),
                (
                    "p-big/.claude-plugin/plugin.json",
                    b"{\"name\":\"p-big\"}\n",
                ),
                ("p-big/skills/deploy/SKILL.md", &big("deploy")),
            ],
        );
        let commit_one = cached_repo(&root, &[("dup/SKILL.md", big("dup"))]);
        let url_one = "https://github.com/skillful/one";
        let lockfile = format!("SOURCE {url_one} main refs/heads/main {commit_one}\n");
        let agentfile = "\
AGENT claude
SKILL ./s-big
SKILL ./s-small
SKILL skillful/one@main
PLUGIN ./p-big
SKILL ./warn
";
        let bounded = reading(&root, agentfile, Some(&lockfile), Reach::Approved(None));
        let all = reading(&root, agentfile, Some(&lockfile), Reach::All);
        let deploy = "never loads the skill `deploy` of the plugin `p-big`";
        warns(&bounded, &[(2, long), (4, long), (5, deploy), (6, synced)]);
        assert_eq!(sizes(&bounded), loaded);
        assert!(
            all.findings
                .iter()
                .all(|finding| finding.level == Level::Error),
            "{:?}",
            all.findings
        );
        assert_eq!(all.findings.len(), 2, "{:?}", all.findings);

        // 4. Translated `PLUGIN` with nested skills (`rendering.nested = true`
        //    under `AGENT codex`) and nested `SKILL` (local and remote): an
        //    oversized skill, inside another or not, emits no duplicate error,
        //    keeps plugin warnings, and stays in `Reading::texts`.
        write_agent_files(
            &root,
            &[
                (
                    "p-codex/.claude-plugin/plugin.json",
                    b"{\"name\":\"p-codex\"}\n",
                ),
                (
                    "p-codex/hooks/hooks.json",
                    b"{\"hooks\":{\"PreToolUse\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"echo hi\"}]}],\"Notification\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"echo note\"}]}]}}\n",
                ),
                ("p-codex/skills/outer/SKILL.md", &small("outer")),
                ("p-codex/skills/outer/sub/inner/SKILL.md", &big("inner")),
                ("p-codex/skills/inner/SKILL.md", &small("inner")),
                ("p-codex/skills/outer/sub/other/SKILL.md", &small("other")),
                ("p-codex/skills/other/SKILL.md", &big("other")),
                ("codex-local/parent/SKILL.md", &big("parent")),
                ("codex-local/parent/sub/child/SKILL.md", &small("child")),
            ],
        );
        let commit_codex = cached_repo(
            &root,
            &[
                ("parent/SKILL.md", big("parent")),
                ("parent/sub/rchild/SKILL.md", small("rchild")),
            ],
        );
        let url_codex = "https://github.com/skillful/codex-nested";
        let lockfile = format!("SOURCE {url_codex} main refs/heads/main {commit_codex}\n");
        let agentfile = "\
AGENT codex:0.171.0
PLUGIN ./p-codex
SKILL ./codex-local
SKILL skillful/codex-nested@main
";
        let bounded = reading(&root, agentfile, Some(&lockfile), Reach::Approved(None));
        let all = reading(&root, agentfile, Some(&lockfile), Reach::All);
        fs::remove_dir_all(&root).unwrap();

        assert!(
            !bounded.findings.is_empty()
                && bounded
                    .findings
                    .iter()
                    .all(|finding| finding.level == Level::Warning),
            "{:?}",
            bounded.findings
        );
        for (line, name) in [
            (2, "p-codex:inner"),
            (2, "p-codex:other"),
            (3, "parent"),
            (4, "parent"),
        ] {
            assert!(
                bounded
                    .texts
                    .skills
                    .iter()
                    .any(|s| s.line == line && s.name == name && s.text.len() > lint::MAX_FILE),
                "missing oversized nested skill text for {name} on line {line}"
            );
        }
        assert!(
            all.findings
                .iter()
                .all(|finding| finding.level == Level::Error),
            "{:?}",
            all.findings
        );
        assert_eq!(all.findings.len(), 3, "{:?}", all.findings);
        for (line, message) in [
            (2, "a skill named `p-codex:inner` comes from line 2 too"),
            (2, "a skill named `p-codex:other` comes from line 2 too"),
            (4, "a skill named `parent` comes from line 3 too"),
        ] {
            assert!(
                (all.findings.iter()).any(|f| f.line == line && f.message == message),
                "{message}: {:?}",
                all.findings
            );
        }
    }

    #[test]
    fn antigravity_auto_with_auth_key_warns_at_build_time() {
        let digest = "0".repeat(64);
        let lock = format!("HARNESS antigravity 1.5.30 x86_64 {digest} arm64 {digest}\n");
        let lock = Lock::read(&lock).unwrap();
        let explicit = agentfile::parse("AGENT antigravity:1.5.30\nMODE auto\nAUTH key\n").unwrap();
        let warning = mode_warning(&explicit, &lock).expect("expected fallback warning");
        assert_eq!(warning.line, 2);
        assert!(
            warning.message.contains("`MODE auto`") && warning.message.contains("`AUTH key`"),
            "{warning:?}"
        );

        // Without a MODE line, MODE defaults to auto, so the warning lands on AUTH.
        let implicit = agentfile::parse("AGENT antigravity:1.5.30\nAUTH key\n").unwrap();
        let warning = mode_warning(&implicit, &lock).expect("expected fallback warning");
        assert_eq!(warning.line, 2);

        // Other modes and other AUTH methods produce no warning.
        for source in [
            "AGENT antigravity:1.5.30\nMODE edit\nAUTH key\n",
            "AGENT antigravity:1.5.30\nMODE auto\nAUTH login\n",
            "AGENT antigravity:1.5.30\nMODE auto\n",
        ] {
            let parsed = agentfile::parse(source).unwrap();
            assert_eq!(mode_warning(&parsed, &lock), None, "{source}");
        }
    }

    #[test]
    fn secret_header_warnings_cover_hidden_seals_and_variable_parsing() {
        assert_eq!(
            ap::adapter::references("Bearer ${A} ${B:-fallback} ${A} ${bad ${C}} ${UNCLOSED $D"),
            vec![
                ("A", None),
                ("B", Some("fallback")),
                ("A", None),
                ("C", None)
            ]
        );

        let instructions = agentfile::parse(
            "AGENT claude\n\
             NETWORK +\n\
             SEAL SEALED_KEY @api.example.com\n\
             SEAL VISIBLE_SEAL visible\n",
        )
        .unwrap();
        let secrets = Secrets::read(&instructions).unwrap();
        let headers = BTreeMap::from([
            (
                "Authorization".to_owned(),
                "Bearer ${SEALED_KEY}".to_owned(),
            ),
            ("X-Custom".to_owned(), "${SEALED_KEY}".to_owned()),
            ("X-Vis".to_owned(), "${VISIBLE_SEAL}".to_owned()),
        ]);

        // On bound host: only disallowed header warns, naming server, header, and seal.
        let bound = secret_header_warnings(
            5,
            None,
            "docs",
            Some("api.example.com"),
            &headers,
            Harness::Claude,
            &secrets,
        );
        assert_eq!(bound.len(), 1, "{bound:?}");
        assert!(
            bound[0].message.contains("`docs`")
                && bound[0].message.contains("`SEAL`")
                && bound[0].message.contains("`SEALED_KEY`")
                && bound[0].message.contains("`X-Custom`"),
            "{bound:?}"
        );

        // On unbound host: both Authorization and X-Custom warn; visible seal never warns.
        let unbound = secret_header_warnings(
            5,
            Some("tools"),
            "docs",
            Some("other.example.com"),
            &headers,
            Harness::Claude,
            &secrets,
        );
        assert_eq!(unbound.len(), 2, "{unbound:?}");
        assert!(
            unbound.iter().any(|w| w.message.contains("`Authorization`")
                && w.message.contains("`SEALED_KEY`")
                && w.message.contains("`other.example.com`")),
            "{unbound:?}"
        );
        assert!(
            unbound.iter().any(|w| w.message.contains("`X-Custom`")
                && w.message.contains("`SEALED_KEY`")
                && w.message.contains("`tools`")),
            "{unbound:?}"
        );

        // Unknown host (e.g., variable in host): disallowed header still warns,
        // allowlisted header does not.
        let unknown =
            secret_header_warnings(5, None, "docs", None, &headers, Harness::Claude, &secrets);
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        assert!(unknown[0].message.contains("`X-Custom`"), "{unknown:?}");
    }

    #[test]
    fn unbound_variable_warnings_cover_seals_guest_env_plugin_vars_and_defaults() {
        let instructions = agentfile::parse(
            "AGENT claude\n\
             OS minimal\n\
             NETWORK +\n\
             ENV FROM_ENV ok\n\
             SECRET FROM_SECRET @api.example.com\n\
             SEAL FROM_SEAL @api.example.com\n",
        )
        .unwrap();
        let secrets = Secrets::read(&instructions).unwrap();
        let server = Server {
            name: "srv".to_owned(),
            by_name: Default::default(),
            transport: Transport::Stdio {
                command: "${CLAUDE_PLUGIN_ROOT}/bin".to_owned(),
                args: vec![
                    "${FROM_ENV}".to_owned(),
                    "${FROM_SECRET}".to_owned(),
                    "${FROM_SEAL}".to_owned(),
                    "${CLAUDE_PLUGIN_DATA}".to_owned(),
                    "${PLUGIN_ROOT}".to_owned(),
                    "${PLUGIN_DATA}".to_owned(),
                    "${HOME}".to_owned(),
                    "${DISPLAY}".to_owned(),
                    "${WAYLAND_DISPLAY}".to_owned(),
                    "${XDG_RUNTIME_DIR}".to_owned(),
                    "${MISSING:-default}".to_owned(),
                    "${UNBOUND}".to_owned(),
                    "${UNBOUND}".to_owned(),
                ],
                env: BTreeMap::from([("A".to_owned(), "${MISSING_ENV}".to_owned())]),
                cwd: Some("${MISSING_CWD}".to_owned()),
            },
        };

        let minimal_settings = Settings::read(&instructions).unwrap();
        let minimal_env = ap::adapter::guest_env(&minimal_settings, secrets.auth, &[], None, true);
        let minimal = unbound_variable_warnings(3, None, &server, &minimal_env, &secrets);
        let minimal_msgs: Vec<&str> = minimal.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(minimal_msgs.len(), 6, "{minimal_msgs:?}");
        for var in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
            "UNBOUND",
            "MISSING_ENV",
            "MISSING_CWD",
        ] {
            assert!(
                minimal_msgs
                    .iter()
                    .any(|m| m.contains("`srv`") && m.contains(&format!("`${{{var}}}`"))),
                "missing {var} in {minimal_msgs:?}"
            );
        }

        let mut desktop_settings = minimal_settings;
        desktop_settings.os = agentfile::Os::Desktop;
        let desktop_env = ap::adapter::guest_env(&desktop_settings, secrets.auth, &[], None, true);
        let desktop = unbound_variable_warnings(3, Some("tools"), &server, &desktop_env, &secrets);
        let desktop_msgs: Vec<&str> = desktop.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(desktop_msgs.len(), 3, "{desktop_msgs:?}");
        for var in ["UNBOUND", "MISSING_ENV", "MISSING_CWD"] {
            assert!(
                desktop_msgs.iter().any(|m| m.contains("`srv`")
                    && m.contains("in the plugin `tools`")
                    && m.contains(&format!("`${{{var}}}`"))),
                "missing {var} in {desktop_msgs:?}"
            );
        }
    }
}
