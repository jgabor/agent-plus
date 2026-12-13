//! `ap build [--strict] [--replace] [--approve=file] [-t name] [dir]`, from
//! SPEC.md's Build section. It checks the Agentfile against the host, asks
//! you to approve its grants as `ap::approval` says, turns each `ADD` and the
//! harness configuration into a layer, and records the agent in the store. A
//! layer whose key an agent already recorded is a hit, and isn't built again.
//!
//! The agent's bottom layers are the layers of its tier's OS image that
//! `Agentfile.lock` pins, or else the ones `ap` pins, as
//! [`ap::lock::Lock::image`] says, each downloaded only if the store doesn't
//! have it. Once they are stored, the lock records them. The harness layer
//! comes from the file that `Agentfile.lock` pins. After approval, a lock that
//! doesn't resolve `AGENT` resolves again, the file is downloaded into the
//! download cache unless it holds it, and a changed lock is written, as
//! `ap::lock::settle` says. Each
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
//! layer finds that its source needs your credentials, a `SKILL` from the
//! same repository is fetched again with them, and the layers are planned
//! again. Each `MCP` with a local source is a layer that captures its
//! directory, as `ap::add` says, and the harness configuration holds the
//! servers of every `MCP` line, in the file the adapter manages. Each
//! `PLUGIN` with a local source is a layer that puts its plugins, each in
//! the harness's own format, where the adapter keeps them, as `ap::add`
//! says, and the harness configuration turns them on for a harness that
//! reads that from a file. Two components with one name, from any `PLUGIN`,
//! `SKILL`, or `MCP` lines, fail. A `REPO` with a local
//! source, an `MCP` or `PLUGIN` with a remote one, and the instructions
//! that need any other fetch, fail. The build lists the hosts in the URLs
//! of the servers the harness registers, each with a rule for it if
//! `NETWORK` denies it.
//!
//! `ap update` builds the same way, once `ap::lock::Lock::forget` has
//! forgotten what it resolves again, with the OS image `ap` pins for the
//! tier.
//!
//! [`read`] does what the build does before it asks for approval, fetches,
//! or writes, and returns each error and warning it finds as a value. So a
//! command that checks an agent without building it finds them as the build
//! does, and reads outside the build context only what you approved.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::run::Mount;
use agentfile::{
    Auth, Error, Files, Grants, GuestPath, Harness, Instruction, Mcp, Network, Policy, Scheme,
    Secrets, Settings, Source, Sources, State, Text,
};
use ap::add;
use ap::fetch::{self, Client, Pin};
use ap::lock::{self, Companion, Lock, Locked};
use ap::network::Asked;
use ap::output;
use ap::paths::HostPath;
use ap::source::{self, Credentials};
use extensions::mcp::{Server, Transport};
use graviola::hashing::sha2::Sha256Context;
use net::Blocked;
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

/// The instructions that need a fetch or a harness, which `ap build` can't
/// build yet.
const NOT_BUILT: [&str; 1] = ["SEAL"];

/// Where the `n`th `MCP` line with a local source is captured, as
/// `<MCP_SOURCES>/<n>`. It is outside the agent's home, so a rebuild's files
/// reach a persisted home, and `ADD` can't land in it.
const MCP_SOURCES: &str = "/usr/local/lib/ap/mcp";

/// Where the plugin data directory of an `MCP` line with a local source
/// is, as `<MCP_DATA>/<id>`, from SPEC.md's MCP section: `<id>` is the
/// first 16 hex digits of the SHA-256 of the source as written, so the
/// directory stays with the source when lines move. It is in the agent's
/// home, so `PERSIST home` keeps it through a rebuild.
const MCP_DATA: &str = "/home/agent/.local/share/ap/mcp";

/// Where the prompt goes in the harness configuration layer. The harness gets
/// it at run time, so it has no file of its own in the harness's directory.
const PROMPT: &str = "/etc/ap/prompt";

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
    /// The name from `-t`.
    name: Option<String>,
    /// The directory, or `None` for the current one.
    dir: Option<PathBuf>,
}

/// Reads `ap build`'s arguments: `--strict`, `--replace`, `--approve=<file>`,
/// `-t <name>`, and a directory, each at most once, in any order. Any other
/// flag is bad usage.
pub fn parse(args: &[OsString]) -> Option<Args> {
    let mut strict = false;
    let mut replace = false;
    let mut approve = None;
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
        name,
        dir,
    })
}

/// Reads `ap update`'s arguments, which are `ap build`'s.
pub fn parse_update(args: &[OsString]) -> Option<Args> {
    let mut args = parse(args)?;
    args.update = true;
    Some(args)
}

/// Builds the agent, and returns the exit status. What each layer did, and
/// the hosts its servers name, go to standard output, and warnings and
/// errors to standard error.
pub fn run(args: &Args) -> u8 {
    match build(args) {
        Ok((name, lines)) => {
            for line in lines {
                output::println(line);
            }
            output::println(format_args!("agent {name}"));
            0
        }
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
    /// An `ADD` or a `SKILL`, from what it read on the host.
    Add(add::Layer),
    /// A `SKILL` with a remote source, from its fetch in the download cache.
    Skills(source::Skills),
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
    /// The Agentfile's path, as errors show it.
    pub path: PathBuf,
    /// The build context: the canonical directory that holds the Agentfile.
    context: PathBuf,
    /// The Agentfile's text.
    pub source: String,
}

/// Finds the Agentfile in `dir`, or else in the current directory, and
/// reads it. It returns the error `ap build` prints when it can't.
pub fn locate(dir: Option<&Path>) -> Result<Located, String> {
    Ok(locate_inner(dir, None)?.expect("an unlimited locate returns the Agentfile"))
}

/// As [`locate`], except that it reads at most `limit + 1` bytes of the
/// Agentfile and returns `Ok(None)` when the file is longer than `limit`.
pub fn locate_limited(dir: Option<&Path>, limit: usize) -> Result<Option<Located>, String> {
    locate_inner(dir, Some(limit))
}

fn locate_inner(dir: Option<&Path>, limit: Option<usize>) -> Result<Option<Located>, String> {
    let (path, context) = match dir {
        Some(dir) => {
            if !fs::metadata(dir).is_ok_and(|metadata| metadata.is_dir()) {
                return Err(format!("ap: {} isn't a directory", dir.display()));
            }
            (dir.join("Agentfile"), dir.to_path_buf())
        }
        None => (PathBuf::from("Agentfile"), PathBuf::from(".")),
    };
    // The approval is kept with the canonical path, so the Agentfile is read
    // from there, and not through a symlink swapped in since.
    let missing = |error: io::Error| match error.kind() {
        io::ErrorKind::NotFound => match dir {
            Some(dir) => format!("ap: no Agentfile in {}", dir.display()),
            None => "ap: no Agentfile in the current directory".to_string(),
        },
        _ => format!("ap: {error}"),
    };
    let agentfile = HostPath::resolve("Agentfile", &context, Path::new("/")).map_err(missing)?;
    let given = context
        .canonicalize()
        .map_err(|error| format!("ap: {}: {error}", context.display()))?;
    // A linked Agentfile builds from the directory of the file it links to,
    // which its approval belongs to, so no file from the link's directory
    // reaches the agent. Errors and the approval prompt name that file.
    let (path, context) = match agentfile.path().parent() {
        Some(dir) if agentfile.path() != given.join("Agentfile") => {
            // That directory's own Agentfile must lead to the same file, or
            // two Agentfiles would share its agent and lockfile.
            let own = HostPath::resolve("Agentfile", dir, Path::new("/")).ok();
            if own.as_ref().map(HostPath::path) != Some(agentfile.path()) {
                return Err(format!(
                    "ap: {} links to {}, but {} has no Agentfile that leads there, so copy it instead",
                    path.display(),
                    agentfile.path().display(),
                    dir.display()
                ));
            }
            (agentfile.path().to_path_buf(), dir.to_path_buf())
        }
        _ => (path, given),
    };
    let shown = path.display();
    let bytes = read_bounded(&agentfile, limit).map_err(|error| format!("ap: {shown}: {error}"))?;
    if limit.is_some_and(|max| bytes.len() > max) {
        return Ok(None);
    }
    let source = String::from_utf8(bytes).map_err(|_| format!("ap: {shown} isn't UTF-8 text"))?;
    Ok(Some(Located {
        agentfile,
        path,
        context,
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
    /// that size produces no contract finding, and is still kept in
    /// [`Reading::texts`].
    Approved(Option<Grants>),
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
    /// Each `SYSTEM` value, in file order, or none when one of them wasn't
    /// read.
    pub system: Vec<SystemText>,
    /// Each skill that the harness takes, from the `SKILL` and `PLUGIN`
    /// sources that were read.
    pub skills: Vec<SkillText>,
    /// Each error that stopped the reading of what a rule reads: an error
    /// in the Agentfile, in a `SYSTEM` file, or in a `SKILL` or `PLUGIN`
    /// source.
    pub errors: Vec<Finding>,
    /// Whether a `SYSTEM` value wasn't read.
    system_unread: bool,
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
    /// What the lockfile on disk pins, before `ap update` forgets it.
    on_disk: Vec<lock::Source>,
    /// Whether `lock.model` was dropped from the lockfile on disk, by
    /// `ap update` or because the Agentfile's `MODEL` or harness changed.
    model_dropped: bool,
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
/// the error `ap build` prints.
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
            message: error.message,
        })
    };
    let instructions = match agentfile::parse_for(&located.source, ap::adapter::reserved) {
        Ok(instructions) => instructions,
        Err(errors) => {
            let findings: Vec<Finding> = found(Level::Error, errors).collect();
            let texts = Texts {
                errors: findings.clone(),
                ..Texts::default()
            };
            return Ok(Reading {
                findings,
                unread: Vec::new(),
                texts,
                checked: None,
            });
        }
    };
    let context = &located.context;
    let lockfile = located.path.with_file_name("Agentfile.lock");
    let (mut lock, unread) = match read_lock(&lockfile, context, &reach)? {
        ReadLock::Read(lock) => (lock, None),
        ReadLock::Unread(why) => (Lock::default(), Some(why)),
    };
    let on_disk = lock.sources.clone();
    let had_model = lock.model.is_some();
    // The OS image the layers are built with: the one the lock records for
    // the tier, or for `ap update` the one `ap` pins. The lock keeps the
    // image it records until the store has this one. Without settings,
    // planning fails before it needs one.
    let mut image = Vec::new();
    if let Ok(settings) = Settings::read(&instructions) {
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
    let model_dropped = had_model && lock.model.is_none();
    if let Some(error) = image.iter().find_map(lock::Image::unsupported) {
        return Err(format!("{}: {error}", lockfile.display()));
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
    let dir_name = context
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let planned = plan(&instructions, &mut resolved, &cached, dir_name);
    let unread: Vec<Finding> =
        found(Level::Warning, std::mem::take(&mut resolved.unread)).collect();
    let mut texts = std::mem::take(&mut resolved.texts);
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
        on_disk,
        model_dropped,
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

/// Builds the agent, and returns its name, what each layer did, and the
/// hosts its servers name.
fn build(args: &Args) -> Result<(String, Vec<String>), String> {
    let located = locate(args.dir.as_deref())?;
    let (agentfile, path, context) = (&located.agentfile, &located.path, &located.context);
    let shown = path.display();

    let Some(directory) = context.to_str() else {
        return Err(format!("ap: {} isn't UTF-8", context.display()));
    };
    let dir_name = context
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let name = match &args.name {
        Some(name) if !::store::valid_name(name) => {
            return Err(format!("ap: `{name}` isn't a name. {NAME_RULE}"));
        }
        Some(name) => name.clone(),
        None if !::store::valid_name(dir_name) => {
            return Err(format!(
                "ap: the directory name `{dir_name}` can't name an agent, so give it a name with `-t <name>`. {NAME_RULE}"
            ));
        }
        None => dir_name.to_string(),
    };
    let places = Places::read()?;
    let (home, root) = (&places.home, &places.root);

    // A message about a line of the Agentfile, with what it quotes escaped
    // as approval prompts escape it. So it stays one line, and nothing a
    // source named can drive your terminal, or pass for a line of the
    // approval prompt that follows.
    let at = |line: usize, message: &dyn fmt::Display| {
        format!(
            "{shown}:{line}: {}",
            agentfile::printable(&message.to_string())
        )
    };
    let report = |errors: Vec<Error>| {
        let lines: Vec<String> = (errors.iter())
            .map(|error| at(error.line, &error.message))
            .collect();
        lines.join("\n")
    };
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
            .map(|finding| Error {
                line: finding.line,
                message: finding.message,
            })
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
        on_disk,
        model_dropped,
        image,
        mut resolved,
        plan: first,
    } = checked;

    let agents = ::store::Agents::new(root);
    let layers = ::store::Layers::new(root);
    if let Some(old) = agents.get(&name).map_err(|error| format!("ap: {error}"))?
        && old.directory != directory
        && !args.replace
    {
        return Err(format!(
            "ap: agent {name} was built from {}, not {directory}. If you moved it, build with `--replace` to take over the name",
            old.directory
        ));
    }
    // The grants come from the resolutions the layers are made from, so a
    // path that changes on the host can't put what you didn't approve in a
    // layer.
    let mut grants =
        ap::approval::grants(&instructions, |text| resolved.get(text)).map_err(report)?;
    // A source that the lock says needed your git credentials needs them
    // again, so you approve them before anything is fetched.
    let named: Vec<String> = remotes(&instructions)
        .into_iter()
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
        shown: shown.to_string(),
        approver,
        grants,
    };
    approving.approve()?;

    let Some(agentfile_path) = agentfile.path().to_str().map(str::to_string) else {
        return Err(format!("ap: {} isn't UTF-8", agentfile.path().display()));
    };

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

    let agent_line = agent_line(&instructions);
    let agent = Settings::read(&instructions).map_err(report)?.agent;
    let cache = places.cache()?;
    let lock_path = context.join("Agentfile.lock");
    let settle = |lock: &Lock, approving: &mut Approving| {
        settle_sources(&instructions, lock, cache, approving).map_err(|(line, error)| match line {
            Some(line) => at(line, &error),
            None => error,
        })
    };
    let sources = settle(&lock, &mut approving)?;
    let sources_changed = sources != on_disk;
    // Whether the sources settled differently from the lock the first plan
    // used, which for `ap update` holds no source.
    let plan_stale = sources != lock.sources;
    lock.sources = sources;
    let harness_changed = lock::settle(
        &lock_path,
        &mut lock,
        &agent,
        &Client::new(),
        &lock::ORIGINS,
        cache,
        |locked| {
            stored(&agents, &layers, &harness_key(locked), BASE_LEVEL)
                .is_ok_and(|found| found.is_some())
        },
    )
    .map_err(|error| at(agent_line, &error))?;
    if sources_changed {
        lock.write(&lock_path)
            .map_err(|error| format!("ap: {error}"))?;
    }
    let changed = harness_changed || plan_stale;
    let codex = (lock.harness.as_ref()).filter(|locked| locked.harness == Harness::Codex);
    if let Some(error) = codex.and_then(|locked| ap::adapter::codex::unsupported(&locked.version)) {
        return Err(at(agent_line, &error));
    }
    if let Some(warning) = effort_warning(&instructions, &lock) {
        warn(&[warning])?;
    }

    // A changed lock plans the layers again, with the harness it locks, and
    // so does a plan that left out a remote `SKILL` that only now is in the
    // download cache.
    let mut planned = (!changed && first.left_out.is_none()).then_some((
        first.layers,
        first.prompted,
        first.hints,
    ));
    let mut use_cache = true;
    // Whether a source's layer only now needed your git credentials.
    let mut marked = false;
    let (lines, hints) = loop {
        // The first try uses the planned layers. A retry plans them again.
        let (current, prompted, hints) = match planned.take() {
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
                // A remote `SKILL` that was left out can warn only now.
                let new: Vec<Error> = (again.warnings.into_iter())
                    .filter(|warning| !warned.contains(warning))
                    .collect();
                warn(&new)?;
                warned.extend(new);
                (again.layers, again.prompted, again.hints)
            }
        };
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

        let (built, lines) = store_layers(
            &agents,
            &layers,
            current,
            use_cache,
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
        marked |= !needed.is_empty();
        // A `SKILL` from it was read from a fetch without them, so it is
        // fetched again with them, and the layers are planned again.
        let skill = |line: &RemoteLine| line.skill && needed.contains(&line.remote.repository);
        if remotes(&instructions).iter().any(skill) {
            lock.sources = settle(&lock, &mut approving)?;
            continue;
        }
        let agent = ::store::Agent {
            name: name.clone(),
            directory: directory.to_string(),
            agentfile: agentfile_path.clone(),
            layers: built,
            kinds: kinds.clone(),
            declared,
        };
        // A build that put no layer leaves an unchanged record as it is. The
        // record is read again, because another `ap` may have changed it.
        let unchanged = || -> Result<bool, String> {
            let current = agents.get(&name).map_err(|error| format!("ap: {error}"))?;
            Ok(current.as_ref() == Some(&agent))
        };
        if lines.iter().all(|line| line.starts_with("hit ")) && unchanged()? {
            break (lines, hints);
        }
        match agents.record(&agent, args.replace) {
            Ok(()) => break (lines, hints),
            // Another `ap` freed a layer this build found. Put every layer.
            Err(error) if error.kind() == io::ErrorKind::NotFound && use_cache => {
                use_cache = false;
            }
            Err(error) => return Err(format!("ap: {error}")),
        }
    };
    // The store has the OS image now, so the lock records it.
    let os_changed = lock.os != image;
    lock.os = image;
    if marked || os_changed || (model_dropped && !harness_changed && !sources_changed) {
        lock.write(&lock_path)
            .map_err(|error| format!("ap: {error}"))?;
    }
    Ok((name, [lines, hints].concat()))
}

const NAME_RULE: &str = "A name is 1 to 63 lowercase letters, digits, and `-`, starting and ending with a letter or digit";

/// Asks you to approve your git credentials for a source whose remote asks
/// for them, and keeps the grants you approved.
struct Approving<'a> {
    approvals: &'a ::store::Approvals,
    /// The Agentfile's canonical path.
    agentfile: &'a Path,
    /// The Agentfile's path, as errors show it.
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

/// Puts each layer in the store, unless an agent already recorded its key
/// and the store keeps it at the layer's level, and returns the agent's layers
/// with a line for each. Every layer is written before any download, and
/// every download before any written layer is kept, so a layer that can't be
/// made leaves the store as it was, and its error names its line. A `REPO`
/// fetched to make its image asks `approving` for your git credentials if it
/// needs them.
fn store_layers(
    agents: &::store::Agents,
    layers: &::store::Layers,
    planned: Vec<Planned>,
    use_cache: bool,
    approving: &mut Approving,
    report: &dyn Fn(Vec<Error>) -> String,
) -> Result<(Vec<::store::Layer>, Vec<String>), String> {
    let io = |error: io::Error| format!("ap: {error}");
    // Each layer's key and label, with what putting it takes.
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
        if use_cache && let Some(digest) = stored(agents, layers, &key, level).map_err(io)? {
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
            Content::Add(add) => add.image().map(write),
            Content::Skills(skills) => skills.image().map(write),
            Content::Image(image) => Ok(write(image)),
            Content::Harness(locked, path) => {
                harness(&locked, &path, layers, level).map(|written| written.map(Some))
            }
            Content::Repo(mut repo, cache) => {
                let commit = &repo.resolved.commit;
                let fetched = approving.anonymous_first(&repo.url, |credentials| {
                    source::fetch(&repo.url, commit, repo.history, &cache, credentials)
                })?;
                // What your credentials fetched has a layer of its own.
                if approving.needs(&repo.url) && !repo.credentials {
                    repo.credentials = true;
                    key = repo.key();
                }
                fetched
                    .and_then(|fetched| repo.image(&fetched, &cache))
                    .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", repo.url)))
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
            Err(error) => errors.push(Error {
                line,
                message: error.to_string(),
            }),
        }
    }
    if !errors.is_empty() {
        return Err(report(errors));
    }
    let mut built = Vec::new();
    let mut lines = Vec::new();
    let client = Client::new();
    let mut keep = Vec::new();
    for (key, label, content) in made {
        let (status, digest) = match content {
            Made::Hit(digest) => ("hit", digest),
            Made::Fetch(image, level) => {
                let url = image.url();
                let pin = Pin {
                    url: &url,
                    sha256: &image.sha256,
                };
                let fetched = fetch::layer(layers, &client, &pin, level)
                    .map_err(|error| format!("ap: {label}: {error}"))?;
                (if fetched { "fetched" } else { "hit" }, image.sha256)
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
        built[index].digest = written.keep().map_err(io)?;
    }
    Ok((built, lines))
}

/// The digest of the layer an agent recorded with `key`, if the store keeps
/// it at `level`. Agents at other levels can share a layer, and the last to
/// put it set its level.
fn stored(
    agents: &::store::Agents,
    layers: &::store::Layers,
    key: &str,
    level: i8,
) -> io::Result<Option<String>> {
    match agents.layer(key)? {
        Some(digest) if layers.level(&digest)? == Some(level) => Ok(Some(digest)),
        _ => Ok(None),
    }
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
            None => self.unread.push(Error { line, message }),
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
    /// lint` rule reads, each once, as two readers of one line can find the
    /// same error. Reading as `ap build` does keeps none.
    fn stopped(&mut self, found: &[Error]) {
        if let Reach::All = self.reach {
            return;
        }
        for error in found {
            let finding = Finding {
                line: error.line,
                level: Level::Error,
                message: error.message.clone(),
            };
            if !self.texts.errors.contains(&finding) {
                self.texts.errors.push(finding);
            }
        }
    }

    /// Keeps each of the skills in `texts`, from the instruction on `line`,
    /// that `harness` takes. Reading as `ap build` does keeps none.
    fn skills(&mut self, line: usize, harness: Harness, texts: &[(String, Vec<u8>)]) {
        if let Reach::All = self.reach {
            return;
        }
        for (name, text) in texts {
            if ap::adapter::unloaded(harness, name).is_none() {
                self.texts.skills.push(SkillText {
                    line,
                    name: name.clone(),
                    text: text.clone(),
                });
            }
        }
    }
}

/// Checks each `PERMISSIONS` rule against the guest paths of `shares`,
/// each with whether it is a directory, and of the persisted state, as a
/// run places it, by SPEC.md's PERMISSIONS. A build can't know a run's
/// `--share`, so a relative rule resolves against the working directory
/// the Agentfile gives.
fn check_rules(
    instructions: &[Instruction],
    settings: &Settings,
    files: &Files,
    shares: &[(String, bool)],
) -> Vec<Error> {
    if files.permissions.is_empty() {
        return Vec::new();
    }
    let kept = |state: State| (files.persist.iter()).any(|persist| persist.state == state);
    let login = Secrets::read(instructions).is_ok_and(|secrets| secrets.auth == Some(Auth::Login));
    let harness = settings.agent.harness;
    let (persisted, _) =
        ap::adapter::persisted(harness, login, kept(State::Sessions), kept(State::Home));
    let directory_shares: Vec<&String> = (shares.iter())
        .filter(|(_, directory)| *directory)
        .map(|(path, _)| path)
        .collect();
    let directory = super::run::working_directory(None, files.workdir.as_ref(), &directory_shares);
    let shares = shares.iter().map(|(path, directory)| Mount {
        path,
        directory: *directory,
        kept: false,
        host: None,
    });
    let persisted = persisted.iter().map(|kept| Mount {
        path: kept.path,
        directory: true,
        kept: true,
        host: None,
    });
    let mounts: Vec<Mount> = shares.chain(persisted).collect();
    super::run::place_rules(&files.permissions, &directory, false, &mounts)
        .err()
        .unwrap_or_default()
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

/// Whether [`read_lock`] read the lockfile, or skipped it with a `not checked`
/// warning.
enum ReadLock {
    Read(Lock),
    Unread(String),
}

/// Reads the lockfile at `path`, shown as it is, through its canonical path
/// in `context`, or returns [`ReadLock::Unread`] when `reach` doesn't read it
/// or the file is past [`lint::MAX_FILE`]. A missing lockfile pins nothing.
fn read_lock(path: &Path, context: &Path, reach: &Reach) -> Result<ReadLock, String> {
    let shown = path.display();
    let name = path.file_name().unwrap_or_default();
    let host = match HostPath::resolve(&name.to_string_lossy(), context, Path::new("/")) {
        Ok(host) => host,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ReadLock::Read(Lock::default()));
        }
        Err(error) => return Err(format!("ap: {shown}: {error}")),
    };
    if !reach.path(&host) {
        return Ok(ReadLock::Unread(
            "not checked: Agentfile.lock links outside the build context, so nothing it pins was read"
                .to_string(),
        ));
    }
    let limit = reach.limit();
    let bytes = read_bounded(&host, limit).map_err(|error| format!("ap: {shown}: {error}"))?;
    if let Some(max) = limit
        && bytes.len() > max
    {
        return Ok(ReadLock::Unread(format!(
            "not checked: {}, so nothing it pins was read",
            add::over_limit("Agentfile.lock", max)
        )));
    }
    let text = String::from_utf8(bytes).map_err(|_| format!("ap: {shown} isn't UTF-8 text"))?;
    Lock::read(&text).map(ReadLock::Read).map_err(|error| {
        let message = agentfile::printable(&error.message);
        format!("{shown}:{}: {message}", error.line)
    })
}

/// Checks the Agentfile against the host, and plans its layers: the OS
/// image's first, lowest first, then the locked harness, one for each `ADD`,
/// `REPO`, `SKILL`, `MCP`, and `PLUGIN` with a local source, in line order,
/// and the harness configuration last.
/// It returns every error it finds, or the plan.
fn plan(
    instructions: &[Instruction],
    resolved: &mut Resolved,
    cached: &Cached,
    dir_name: &str,
) -> Result<Plan, Vec<Error>> {
    let mut errors = Vec::new();
    // The errors of the reads that planning stops at, which stop the
    // reading of what an `ap lint` rule reads too.
    let mut stopping = Vec::new();
    let mut stops = |found: &Vec<Error>| stopping.extend(found.iter().cloned());
    let settings = take(
        &mut errors,
        Settings::read(instructions).inspect_err(&mut stops),
    );
    // The line of the `OS` instruction, if there is one.
    let os_line = instructions
        .iter()
        .find(|instruction| instruction.name == "OS")
        .map(|instruction| instruction.line);
    let sources = take(
        &mut errors,
        Sources::read(instructions).inspect_err(&mut stops),
    );
    let files = take(
        &mut errors,
        Files::read(instructions).inspect_err(&mut stops),
    );
    take(&mut errors, Secrets::read(instructions));
    let network = take(&mut errors, Network::read(instructions));
    let policy = take(&mut errors, Policy::read(instructions));
    let guest = GuestPath::read(instructions, dir_name).inspect_err(&mut stops);
    let guest = take(&mut errors, guest);

    let mut warnings = Vec::new();
    let mut planned = Vec::new();
    // The line of the first `SYSTEM` or `PROMPT`, which the harness
    // configuration comes from.
    let mut text_line = None;
    let mut system = Vec::new();
    let mut prompt = None;
    let fail = |line: usize, message: String| Error { line, message };
    for instruction in instructions {
        let line = instruction.line;
        if NOT_BUILT.contains(&instruction.name.as_str()) {
            errors.push(fail(
                line,
                format!("`{}` is not built yet", instruction.name),
            ));
            continue;
        }
        let Some(text) = &instruction.text else {
            continue;
        };
        text_line.get_or_insert(line);
        let is_system = instruction.name == "SYSTEM";
        let (value, file) = match text {
            Text::Literal(value) => (value.as_bytes().to_vec(), None),
            Text::Path(path) => {
                let Some(host) = resolved.read(path, line) else {
                    resolved.texts.system_unread |= is_system;
                    continue;
                };
                match host.and_then(|host| read_text(&host, resolved.limit())) {
                    Ok(value) => (value, Some(path)),
                    Err(error) => {
                        let error = fail(line, error.to_string());
                        if is_system {
                            resolved.texts.system_unread = true;
                            resolved.stopped(std::slice::from_ref(&error));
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
            system.push(value);
        } else {
            if let Some(path) = file
                && let Some(max) = resolved.limit()
                && value.len() > max
            {
                resolved.unread(line, format!("not checked: {}", add::over_limit(path, max)));
                continue;
            }
            // An empty prompt is no prompt, which leaves runs interactive.
            prompt = (!value.is_empty()).then_some(value);
        }
    }
    for repo in sources.iter().flat_map(|sources| &sources.repo) {
        let message = match &repo.source {
            Source::Local(path) => format!(
                "`REPO` with a local source, `{}`, is not built yet",
                agentfile::print_argument(path)
            ),
            Source::Remote(remote) if remote.subdirectory.is_some() => format!(
                "a `REPO` source can't name a subdirectory, because `REPO` clones a whole repository, but `{}` does",
                remote.repository
            ),
            Source::Remote(_) => continue,
        };
        errors.push(fail(repo.line, message));
    }
    // Checking `ADD` and `SHARE` on the host needs their typed values.
    let (Some(settings), Some(sources), Some(files), Some(guest)) =
        (settings, sources, files, guest)
    else {
        resolved.stopped(&stopping);
        errors.sort_by_key(|error| error.line);
        errors.dedup();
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
        let Source::Remote(remote) = &repo.source else {
            continue;
        };
        if remote.subdirectory.is_some() {
            continue;
        }
        let reference = remote.reference.as_deref().unwrap_or(source::DEFAULT);
        let (Some(guest), Some(locked), Some(cache)) = (
            guest.iter().find(|path| path.line == line),
            cached.lock.source(&remote.repository, reference),
            cached.cache,
        ) else {
            // A source the lock doesn't pin resolves after approval, and
            // the build plans again. With no download cache, the harness
            // fails the plan.
            continue;
        };
        let repo = source::Repo {
            url: remote.repository.clone(),
            resolved: locked.resolved.clone(),
            guest: guest.path.clone(),
            history: repo.history,
            credentials: locked.credentials,
        };
        placed.push(Planned {
            line,
            label: label(instructions, line),
            key: repo.key(),
            level,
            content: Content::Repo(repo, cache.to_path_buf()),
        });
    }
    // Each name that two components may not share, with the line it comes
    // from, which is checked once every line is read.
    let mut names: Vec<(Space, String, usize, &str)> = Vec::new();
    let skills = ap::adapter::skills(settings.agent.harness);
    let nested = ap::adapter::nested_skills(settings.agent.harness);
    let mut left_out = None;
    for skill in &sources.skill {
        let (content, found, key) = match &skill.source {
            Source::Local(path) => {
                let Some(host) = resolved.read(path, skill.line) else {
                    continue;
                };
                let layer = host.and_then(|host| {
                    add::Layer::skills_limited(
                        path,
                        &skill.names,
                        &host,
                        skills,
                        nested,
                        resolved.limit(),
                    )
                });
                match layer {
                    Ok((layer, found)) => {
                        resolved.skills(skill.line, settings.agent.harness, &layer.texts);
                        let warned = layer.warnings.iter();
                        warnings.extend(warned.map(|w| fail(skill.line, w.clone())));
                        let key = layer.key.clone();
                        let found: Vec<_> = found.into_iter().map(|one| one.name).collect();
                        (Content::Add(layer), found, key)
                    }
                    Err(error) => {
                        if !resolved.past_size(skill.line, &error) {
                            let error = fail(skill.line, error.to_string());
                            resolved.stopped(std::slice::from_ref(&error));
                            errors.push(error);
                        }
                        continue;
                    }
                }
            }
            Source::Remote(remote) => {
                let repository = &remote.repository;
                let reference = remote.reference.as_deref().unwrap_or(source::DEFAULT);
                // `ap build` fetches what isn't in the download cache after
                // approval, and plans again.
                let Some(locked) = cached.lock.source(repository, reference) else {
                    left_out.get_or_insert(skill.line);
                    let message = match (cached.unread, &remote.reference) {
                        (Some(unread), _) => unread.to_string(),
                        (None, Some(reference)) => format!(
                            "not checked: Agentfile.lock doesn't pin {repository}@{reference}. Run `ap build` to fetch it"
                        ),
                        (None, None) => format!(
                            "not checked: Agentfile.lock doesn't pin {repository}. Run `ap build` to fetch it"
                        ),
                    };
                    resolved.unread(skill.line, message);
                    continue;
                };
                if locked.credentials && !resolved.reach.credentials(repository) {
                    resolved.unread(
                        skill.line,
                        format!(
                            "not checked: {repository} needs your git credentials, and the Agentfile's approval doesn't cover them. Run `ap build` to approve them"
                        ),
                    );
                    continue;
                }
                let credentials = match locked.credentials {
                    true => Credentials::Yours,
                    false => Credentials::Off,
                };
                let commit = &locked.resolved.commit;
                let fetched = (cached.cache).and_then(|cache| {
                    source::cached(repository, commit, false, cache, credentials)
                });
                let Some(fetched) = fetched else {
                    left_out.get_or_insert(skill.line);
                    // With no download cache, the harness fails the plan.
                    if cached.cache.is_some() {
                        resolved.unread(
                            skill.line,
                            format!(
                                "not checked: the download cache doesn't hold {repository} at {commit}. Run `ap build` to fetch it"
                            ),
                        );
                    }
                    continue;
                };
                let read = source::Skills::read_limited(
                    remote,
                    &locked.resolved.commit,
                    &skill.names,
                    locked.credentials,
                    &fetched,
                    (skills, nested),
                    resolved.limit(),
                );
                match read {
                    Ok(read) => {
                        resolved.skills(skill.line, settings.agent.harness, read.texts());
                        let found = read.names().map(str::to_string).collect();
                        let key = read.key().to_string();
                        (Content::Skills(read), found, key)
                    }
                    Err(error) => {
                        if !resolved.past_size(skill.line, &error) {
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
            if let Some(warning) = ap::adapter::unloaded(settings.agent.harness, &name) {
                warnings.push(fail(skill.line, warning));
            }
            names.push((Space::Skill, name, skill.line, "a skill"));
        }
        placed.push(Planned {
            line: skill.line,
            label: label(instructions, skill.line),
            key,
            level,
            content,
        });
    }
    // The servers the harness registers.
    let mut registered = Vec::new();
    // The plugin data directories, and the `cwd`s in them, that the image
    // has.
    let mut made = Vec::new();
    let harness = settings.agent.harness;
    let mut captured = 0;
    for mcp in &sources.mcp {
        let (line, found) = match mcp {
            Mcp::Remote { line, name, url } => {
                let transport = Transport::Http {
                    url: url.clone(),
                    headers: BTreeMap::new(),
                };
                let name = name.clone();
                (*line, vec![Server { name, transport }])
            }
            Mcp::Declared {
                line,
                source: Source::Remote(remote),
            } => {
                errors.push(fail(
                    *line,
                    format!(
                        "`MCP` with a remote source, `{}`, is not built yet",
                        remote.repository
                    ),
                ));
                continue;
            }
            Mcp::Declared {
                line,
                source: Source::Local(path),
            } => {
                let line = *line;
                captured += 1;
                let dir = format!("{MCP_SOURCES}/{captured}");
                let data = format!("{MCP_DATA}/{}", &::store::sha256(path.as_bytes())[..16]);
                let format = ap::adapter::mcp_format(harness);
                let Some(host) = resolved.read(path, line) else {
                    continue;
                };
                let layer = host.and_then(|host| {
                    add::Layer::mcp_limited(path, &host, &dir, format, resolved.limit())
                });
                let (layer, found) = match layer {
                    Ok(read) => read,
                    Err(error) => {
                        if !resolved.past_size(line, &error) {
                            errors.push(fail(line, error.to_string()));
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
                            if let Transport::Stdio { cwd: Some(cwd), .. } = &server.transport
                                && Path::new(cwd).starts_with(&data)
                            {
                                made.push(cwd.clone());
                            }
                            kept.push(server);
                        }
                        Err(problem) => errors.push(fail(
                            line,
                            format!(
                                "the MCP server `{name}` in `{}` {problem}",
                                agentfile::print_argument(path)
                            ),
                        )),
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
            if server.name == guest::mcp::NAME {
                errors.push(fail(
                    line,
                    format!(
                        "the MCP server `{}` has the name of `ap`'s own MCP server",
                        server.name
                    ),
                ));
                continue;
            }
            names.push((Space::Server, server.name.clone(), line, "an MCP server"));
            match ap::adapter::unregistered(harness, &server) {
                Some(warning) => warnings.push(fail(line, warning)),
                None => {
                    // Without a locked version, `ap build` plans again once
                    // it locks one.
                    let unstarted = locked.and_then(|locked| {
                        ap::adapter::unstarted(harness, &locked.version, &server)
                    });
                    if let Some(error) = unstarted {
                        errors.push(fail(line, error));
                        continue;
                    }
                    if let Some(warning) = ap::adapter::unexpanded(harness, &server) {
                        warnings.push(fail(line, warning));
                    }
                    registered.push(server);
                }
            }
        }
    }
    // Each plugin's name, in order.
    let mut plugins = Vec::new();
    // What the URLs of the servers the harness registers reach.
    let mut hosts: Vec<Blocked> = (registered.iter())
        .filter_map(|server| reached(&server.transport))
        .collect();
    for plugin in &sources.plugin {
        let line = plugin.line;
        let path = match &plugin.source {
            Source::Local(path) => path,
            Source::Remote(remote) => {
                let error = fail(
                    line,
                    format!(
                        "`PLUGIN` with a remote source, `{}`, is not built yet",
                        remote.repository
                    ),
                );
                resolved.stopped(std::slice::from_ref(&error));
                errors.push(error);
                continue;
            }
        };
        let first = plugins.len() + 1;
        let Some(host) = resolved.read(path, line) else {
            continue;
        };
        let layer = host.and_then(|host| {
            add::Layer::plugins_limited(
                path,
                &plugin.names,
                &host,
                harness,
                first,
                resolved.limit(),
            )
        });
        let (layer, found) = match layer {
            Ok(read) => read,
            Err(error) => {
                if !resolved.past_size(line, &error) {
                    let error = fail(line, error.to_string());
                    resolved.stopped(std::slice::from_ref(&error));
                    errors.push(error);
                }
                continue;
            }
        };
        resolved.skills(line, harness, &layer.texts);
        warnings.extend(layer.warnings.iter().map(|w| fail(line, w.clone())));
        for one in found {
            // Claude Code shows a plugin's server as `plugin:<plugin>:<name>`,
            // and Codex by its name alone, as it shows `ap`'s own.
            let own = (one.servers.iter()).any(|server| server.name == guest::mcp::NAME);
            if harness == Harness::Codex && own {
                errors.push(fail(
                    line,
                    format!(
                        "the MCP server `{}` in the plugin `{}` has the name of `ap`'s own MCP \
                         server",
                        guest::mcp::NAME,
                        one.name
                    ),
                ));
            }
            let skills = (one.skills.iter()).map(|skill| (Space::Skill, &skill.name, "a skill"));
            let commands =
                (one.commands.iter()).map(|command| (Space::Skill, &command.name, "a command"));
            let agents = (one.agents.iter()).map(|agent| (Space::Agent, &agent.name, "a subagent"));
            let servers =
                (one.servers.iter()).map(|server| (Space::Server, &server.name, "an MCP server"));
            for (space, name, what) in skills.chain(commands).chain(agents).chain(servers) {
                names.push((space, name.clone(), line, what));
            }
            let started = (one.servers.iter())
                .filter(|server| ap::adapter::unregistered(harness, server).is_none());
            hosts.extend(started.filter_map(|server| reached(&server.transport)));
            names.push((Space::Plugin, one.name.clone(), line, "a plugin"));
            plugins.push(one.name);
        }
        placed.push(Planned {
            line,
            label: label(instructions, line),
            key: layer.key.clone(),
            level,
            content: Content::Add(layer),
        });
    }
    // The first of two components with one name is the one on the earlier
    // line.
    names.sort_by_key(|(_, _, line, _)| *line);
    let mut named: Vec<(Space, String, usize, &str)> = Vec::new();
    for (space, name, line, what) in names {
        let earlier =
            (named.iter()).find(|(other, earlier, ..)| *other == space && *earlier == name);
        match earlier {
            Some((_, _, first, kind)) if *kind == what => errors.push(fail(
                line,
                format!("{what} named `{name}` comes from line {first} too"),
            )),
            Some((_, _, first, kind)) => errors.push(fail(
                line,
                format!("{what} named `{name}` comes from line {first} too, as {kind}"),
            )),
            None => named.push((space, name, line, what)),
        }
    }
    placed.sort_by_key(|layer| layer.line);
    planned.extend(placed);
    // Each share's guest path, and whether it is a directory.
    let mut shares = Vec::new();
    // Whether a share wasn't read, so that where the `PERMISSIONS` rules
    // land isn't known. Its `not checked` warning stands for them.
    let mut unread = false;
    for share in &files.share {
        let Some(host) = resolved.read(&share.source, share.line) else {
            unread = true;
            continue;
        };
        let directory = match host.and_then(|host| host.is_dir()) {
            Ok(directory) => directory,
            Err(error) => {
                errors.push(fail(share.line, error.to_string()));
                continue;
            }
        };
        if let Some(guest) = guest.iter().find(|path| path.line == share.line) {
            shares.push((guest.path.clone(), directory));
        }
    }
    if !unread {
        errors.extend(check_rules(instructions, &settings, &files, &shares));
    }
    if !errors.is_empty() {
        errors.sort_by_key(|error| error.line);
        return Err(errors);
    }
    let line = text_line.unwrap_or(1);
    let mcp = (!sources.mcp.is_empty()).then_some(registered.as_slice());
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
        label: "harness configuration".to_string(),
        key: configuration_key(&image),
        level,
        content: Content::Image(image),
    });
    warnings.sort_by_key(|warning| warning.line);
    // `NETWORK` has no errors here, or the plan has failed.
    let harness_hosts = ap::adapter::reserved(harness).hosts;
    let hints = network.map_or_else(Vec::new, |network| hints(&network, harness_hosts, hosts));
    Ok(Plan {
        layers: planned,
        warnings,
        prompted: prompt.is_some(),
        left_out,
        hints,
    })
}

/// A line for each host in `found`, once each, in alphabetical
/// order, as SPEC.md's Build says under **Network hints**. `network`, with
/// `harness` as the harness's hosts, denies a name that it couldn't
/// allow, and an address as it denies a `SECRET`'s bound host. A host it
/// denies gets the rule for that host alone that would allow it, as `ap
/// run` suggests one for a host it blocked, or a line that says no such
/// rule would. The guest's own loopback never meets the policy, so a host
/// there gets neither.
fn hints(network: &Network, harness: &[&str], found: Vec<Blocked>) -> Vec<String> {
    let hosts: BTreeMap<String, Blocked> = (found.into_iter())
        .map(|blocked| (blocked.host(), blocked))
        .collect();
    let line = |(host, blocked): (String, Blocked)| {
        let denied = match &blocked {
            Blocked::Lookup(name) => {
                name != "localhost" && !net::could_allow(network, harness, name)
            }
            Blocked::Connection { address, .. } => {
                !agentfile::refused(*address) && network.denies(&host)
            }
        };
        if !denied {
            return format!("host {host}");
        }
        match net::allowing(network, harness, &blocked) {
            Some(rule) => {
                format!("host {host}, which NETWORK denies. Allow it with NETWORK {rule}")
            }
            None => {
                format!("host {host}, which NETWORK denies. No rule for this host alone allows it")
            }
        }
    };
    hosts.into_iter().map(line).collect()
}

/// What a remote server's `transport` reaches, as `ap run` reports it
/// blocked: the name in its URL, which it looks up, or else the address,
/// on the URL's port, or its scheme's. `None` for a stdio server, and for a
/// URL whose host no `NETWORK` rule can name, such as one that a `${VAR}`
/// stands for.
fn reached(transport: &Transport) -> Option<Blocked> {
    let (Transport::Http { url, .. }
    | Transport::Sse { url, .. }
    | Transport::WebSocket { url, .. }) = transport
    else {
        return None;
    };
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    match Asked::read(authority).ok()? {
        Asked::Name { name, .. } => Some(Blocked::Lookup(name)),
        Asked::Address { address, port } => {
            // `wss` has the port of `https`, and `ws` that of `http`.
            let secure = ["https", "wss"]
                .iter()
                .any(|it| scheme.eq_ignore_ascii_case(it));
            let scheme = if secure { Scheme::Https } else { Scheme::Http };
            Some(Blocked::Connection {
                name: None,
                address,
                port: port.unwrap_or(scheme.port()),
            })
        }
    }
}

/// The names that two components may not share, as SPEC.md's `PLUGIN`
/// says. A skill and a command share them, because Claude Code runs both as
/// `/<plugin>:<name>`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Space {
    Skill,
    Agent,
    Server,
    Plugin,
}

/// What [`plan`] returns.
struct Plan {
    layers: Vec<Planned>,
    warnings: Vec<Error>,
    /// Whether the agent has a non-empty prompt.
    prompted: bool,
    /// The line of the first remote `SKILL` that the plan left out, because
    /// the lock doesn't pin it or the download cache doesn't hold its
    /// commit, and only a fetch can read its skills.
    left_out: Option<usize>,
    /// What `ap build` prints after the layers, from [`hints`].
    hints: Vec<String>,
}

/// A `REPO` or `SKILL` line with a remote source.
struct RemoteLine {
    line: usize,
    remote: agentfile::Remote,
    /// Whether it keeps the whole history, which only a `REPO` can.
    history: bool,
    /// Whether it is a `SKILL`, whose skills are read from its fetch.
    skill: bool,
}

/// Each `REPO` and `SKILL` with a remote source, in line order.
fn remotes(instructions: &[Instruction]) -> Vec<RemoteLine> {
    let sources = Sources::read(instructions).unwrap_or_default();
    let repos =
        (sources.repo.into_iter()).map(|repo| (repo.line, repo.source, repo.history, false));
    let skills = (sources.skill.into_iter()).map(|skill| (skill.line, skill.source, false, true));
    let mut remotes: Vec<RemoteLine> = repos
        .chain(skills)
        .filter_map(|(line, source, history, skill)| match source {
            Source::Remote(remote) => Some(RemoteLine {
                line,
                remote,
                history,
                skill,
            }),
            Source::Local(_) => None,
        })
        .collect();
    remotes.sort_by_key(|remote| remote.line);
    remotes
}

/// What the lock pins for each `REPO` and `SKILL` with a remote source, in
/// line order, one for each repository and ref. A source the lock doesn't
/// pin resolves, and its commit is fetched into the download cache `cache`,
/// with your git credentials if `approving` approves them. So is the commit
/// of each `SKILL` that the cache doesn't hold, with your credentials when
/// the source needs them. An error comes with its line, and a refusal of
/// your credentials with none.
fn settle_sources(
    instructions: &[Instruction],
    lock: &Lock,
    cache: &Path,
    approving: &mut Approving,
) -> Result<Vec<lock::Source>, (Option<usize>, String)> {
    let mut settled: Vec<lock::Source> = Vec::new();
    // Each `SKILL`'s line, repository, and commit.
    let mut skills = Vec::new();
    for RemoteLine {
        line,
        remote,
        history,
        skill,
    } in remotes(instructions)
    {
        let repository = &remote.repository;
        let reference = remote.reference.as_deref().unwrap_or(source::DEFAULT);
        let failed = |error: io::Error| (Some(line), format!("{repository}: {error}"));
        let earlier = (settled.iter())
            .find(|source| &source.repository == repository && source.reference == reference);
        let commit = match (earlier, lock.source(repository, reference)) {
            (Some(earlier), _) => earlier.resolved.commit,
            (None, locked) => {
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
                        .map_err(|refused| (None, refused))?)
                    .map_err(failed)?,
                };
                let commit = resolved.commit;
                settled.push(lock::Source {
                    repository: repository.clone(),
                    reference: reference.to_string(),
                    resolved,
                    credentials: false,
                });
                commit
            }
        };
        if skill {
            skills.push((line, repository.clone(), commit));
        }
    }
    // A `SKILL`'s skills are read from a fetch of its one commit, which the
    // cache keeps apart by whether your credentials fetched it. A fetch that
    // finds a repository needs them makes each fetch of it again, with them.
    loop {
        let needed = approving.grants.credentials.len();
        for (line, repository, commit) in &skills {
            let fetch = |credentials| source::fetch(repository, commit, false, cache, credentials);
            let fetched = match approving.needs(repository) {
                true => fetch(Credentials::Yours),
                false => approving
                    .anonymous_first(repository, fetch)
                    .map_err(|refused| (None, refused))?,
            };
            fetched.map_err(|error| (Some(*line), format!("{repository}: {error}")))?;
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

/// The warning for an `EFFORT` that the locked harness doesn't take, on the
/// line of the `EFFORT`. The lock is settled, so it locks the harness that
/// `AGENT` names.
fn effort_warning(instructions: &[Instruction], lock: &Lock) -> Option<Error> {
    let settings = Settings::read(instructions).ok()?;
    let locked = lock.harness.as_ref()?;
    let effort = settings.effort?;
    let warning = match settings.agent.harness {
        Harness::Claude => ap::adapter::claude::effort(&locked.version, effort).1,
        Harness::Codex => ap::adapter::codex::effort(&locked.version, effort).1,
        Harness::Antigravity => None,
    };
    let line = instructions
        .iter()
        .find(|instruction| instruction.name == "EFFORT")?
        .line;
    Some(Error {
        line,
        message: warning?,
    })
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
    instructions
        .iter()
        .find(|instruction| instruction.name == "AGENT")
        .map_or(1, |instruction| instruction.line)
}

/// The value of `result`, or `None` after adding its errors to `errors`.
fn take<T>(errors: &mut Vec<Error>, result: Result<T, Vec<Error>>) -> Option<T> {
    result.map_err(|found| errors.extend(found)).ok()
}

/// Reads `file` whole, or with `limit`, at most `limit + 1` bytes.
fn read_file_bounded(file: std::fs::File, limit: Option<usize>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let cap = limit.map_or(u64::MAX, |max| (max as u64).saturating_add(1));
    file.take(cap).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Opens `host` and reads it whole, or with `limit`, at most `limit + 1` bytes.
fn read_bounded(host: &HostPath, limit: Option<usize>) -> io::Result<Vec<u8>> {
    read_file_bounded(host.open()?, limit)
}

/// Reads the file a `SYSTEM` or `PROMPT` path names, through the handle that
/// its checked path opens, or with a `limit`, no more than `limit + 1` bytes.
fn read_text(host: &HostPath, limit: Option<usize>) -> io::Result<Vec<u8>> {
    let file = host.open()?;
    read_file_bounded(file, limit).map_err(|error| {
        io::Error::new(error.kind(), format!("{}: {error}", host.path().display()))
    })
}

/// `server`, from an `MCP` source captured at `dir`, whose plugin data
/// directory is `data`, with the paths in it that name either made absolute,
/// as SPEC.md's MCP section says: `${CLAUDE_PLUGIN_ROOT}` in its stdio
/// `command`, `args`, and `env`, `${PLUGIN_DATA}` in its `args` and `env`,
/// a relative `command`, an argument that `has_file` says is a file in the
/// source, and its `cwd`, with no `.` or `..` part. `PLUGIN_DATA` in its
/// `env` is `data`. A relative `command` has a `/`, and starts with neither
/// `/` nor a variable. The reader has kept a `cwd` inside its root, and made
/// a relative one start with `./`. The error is what is wrong with the
/// server.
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
        let values = std::iter::once(&mut *command)
            .chain(args.iter_mut())
            .chain(env.values_mut());
        for value in values {
            *value = value.replace("${CLAUDE_PLUGIN_ROOT}", dir);
        }
        for value in args.iter_mut().chain(env.values_mut()) {
            *value = value.replace("${PLUGIN_DATA}", data);
        }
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

/// The harness configuration layer, as an uncompressed EROFS image, for
/// the agent's `settings`, whose `POLICY` allows it to call an agent if
/// `calls`: the files the harness's adapter renders, the MCP servers in the
/// file the adapter manages when the Agentfile has an `MCP` line or the
/// agent has `ap`'s own server, each empty directory in `made`, what turns
/// on the `plugins`, by name, for a harness that is told in a file, and the
/// prompt at [`PROMPT`]. What it puts in the agent's home is the agent's,
/// so the harness can change it.
fn configuration(
    (settings, calls): (&Settings, bool),
    system: &[Vec<u8>],
    prompt: Option<&[u8]>,
    mcp: Option<&[Server]>,
    made: &[String],
    plugins: &[String],
) -> io::Result<Vec<u8>> {
    let mut root = erofs::Dir {
        mode: 0o755,
        entries: BTreeMap::new(),
    };
    let files = match settings.agent.harness {
        Harness::Claude => ap::adapter::claude::files(system, settings.mode),
        Harness::Codex => ap::adapter::codex::files(system),
        Harness::Antigravity => ap::adapter::antigravity::files(system),
    };
    for (path, content) in files {
        insert(&mut root, path, text_file(content));
    }
    for (path, content) in
        ap::adapter::extension_files(settings.agent.harness, (settings.os, calls), mcp, plugins)
    {
        insert(&mut root, path, text_file(content));
    }
    for dir in made {
        dir_at(&mut root, dir);
    }
    if let Some(prompt) = prompt {
        insert(&mut root, PROMPT, text_file(prompt.to_vec()));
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

/// Puts `node` at the absolute `path` in `root`, with the directories above
/// it.
fn insert(root: &mut erofs::Dir, path: &str, node: erofs::Node) {
    let path = path.trim_end_matches('/');
    let (above, last) = path.rsplit_once('/').unwrap_or(("", path));
    if !last.is_empty() {
        dir_at(root, above)
            .entries
            .insert(last.as_bytes().to_vec(), node);
    }
}

/// The directory at the absolute `path` in `root`, which it makes, with the
/// directories above it, where they are missing.
fn dir_at<'a>(root: &'a mut erofs::Dir, path: &str) -> &'a mut erofs::Dir {
    let mut dir = root;
    for name in path.split('/').filter(|name| !name.is_empty()) {
        let node = dir
            .entries
            .entry(name.as_bytes().to_vec())
            .or_insert_with(|| {
                erofs::Node::Dir(erofs::Dir {
                    mode: 0o755,
                    entries: BTreeMap::new(),
                })
            });
        let erofs::Node::Dir(next) = node else {
            unreachable!("no file is put where a directory goes");
        };
        dir = next;
    }
    dir
}

/// Where the harness layer puts the harness, which its adapter starts.
pub fn harness_path(harness: Harness) -> String {
    let name = match harness {
        Harness::Claude => "claude",
        Harness::Codex => "codex",
        Harness::Antigravity => ap::adapter::antigravity::BINARY,
    };
    format!("/usr/local/bin/{name}")
}

/// Writes the harness layer into `layers` at `level` as an uncompressed EROFS
/// image, as it is made: the binary in the locked file in the download cache
/// `cache`, as an executable at [`harness_path`], and for Codex its code-mode
/// host and bubblewrap, if it has them, at
/// [`ap::adapter::codex::CODE_MODE_HOST`] and [`ap::adapter::codex::BWRAP`].
/// Claude Code's file is the binary, each of Codex's holds one in one zstd
/// frame, and Antigravity's holds its binary in a gzip-compressed tar archive.
/// Each file is hashed as it is read, and a digest that isn't the locked one
/// is an error. The store's error comes back inside the layer's.
fn harness(
    locked: &Locked,
    cache: &Path,
    layers: &::store::Layers,
    level: i8,
) -> io::Result<io::Result<::store::WrittenLayer>> {
    let path = cache.join(&locked.sha256);
    let shown = path.display();
    let mut root = erofs::Dir {
        mode: 0o755,
        entries: BTreeMap::new(),
    };
    let hash = Rc::new(RefCell::new(Sha256Context::new()));
    match locked.harness {
        Harness::Claude => {
            let file = open_cached(&format!("`{}`", locked.label()), &path)?;
            let size = file.metadata()?.len();
            let content = Hashing {
                file,
                hash: Rc::clone(&hash),
            };
            insert(
                &mut root,
                &harness_path(locked.harness),
                executable(size, Box::new(content)),
            );
        }
        Harness::Codex => {
            let label = format!("`{}`", locked.label());
            let (size, content) = unpacked(&label, &path, &locked.sha256)?;
            insert(
                &mut root,
                &harness_path(locked.harness),
                executable(size, content),
            );
            let companions = [
                (
                    "the code-mode host",
                    &locked.code_mode_host,
                    ap::adapter::codex::CODE_MODE_HOST,
                ),
                ("bubblewrap", &locked.bwrap, ap::adapter::codex::BWRAP),
            ];
            for (what, companion, at) in companions {
                if let Companion::Digest(digest) = companion {
                    let what = format!("{what} of {label}");
                    let (size, content) = unpacked(&what, &cache.join(digest), digest)?;
                    insert(&mut root, at, executable(size, content));
                }
            }
        }
        Harness::Antigravity => {
            let label = format!("`{}`", locked.label());
            let (size, content) = unpacked_targz(
                &label,
                &path,
                &locked.sha256,
                ap::adapter::antigravity::ARCHIVE_MEMBER,
            )?;
            insert(
                &mut root,
                &harness_path(locked.harness),
                executable(size, content),
            );
        }
    }
    let mut writer = match layers.writer(level) {
        Ok(writer) => writer,
        Err(error) => return Ok(Err(error)),
    };
    let mut out = Noting {
        out: &mut writer,
        failed: false,
    };
    match erofs::write(root, &mut out) {
        Ok(()) => {}
        Err(erofs::Error::Io(error)) if out.failed => return Ok(Err(error)),
        Err(erofs::Error::Io(error)) => {
            return Err(io::Error::new(error.kind(), format!("{shown}: {error}")));
        }
        Err(error) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{shown}: {error}"),
            ));
        }
    }
    if locked.harness == Harness::Claude {
        check_digest(&locked.sha256, &path, &hash)?;
    }
    Ok(writer.finish())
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
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{shown} isn't a file"),
        ));
    }
    Ok(file)
}

/// The size of the binary in the zstd frame at `path`, which `what` is
/// installed from and whose digest must be `sha256`, and a reader of it. The
/// frame is read whole and checked before it is unpacked, so only the locked
/// file is. Unpacking it once first gives the binary's size without holding
/// the binary.
fn unpacked(what: &str, path: &Path, sha256: &str) -> io::Result<(u64, Box<dyn Read>)> {
    let hash = Rc::new(RefCell::new(Sha256Context::new()));
    let mut frame = Vec::new();
    Hashing {
        file: open_cached(what, path)?,
        hash: Rc::clone(&hash),
    }
    .read_to_end(&mut frame)?;
    check_digest(sha256, path, &hash)?;
    let unpacking = |error: io::Error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: unpacking {what}: {error}", path.display()),
        )
    };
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
    let hash = Rc::new(RefCell::new(Sha256Context::new()));
    let mut archive = Vec::new();
    Hashing {
        file: open_cached(what, path)?,
        hash: Rc::clone(&hash),
    }
    .read_to_end(&mut archive)?;
    check_digest(sha256, path, &hash)?;
    let unpacking = |error: io::Error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: unpacking {what}: {error}", path.display()),
        )
    };
    let (offset, size) = find_tar_member(GzipReader::new(&archive[..]).map_err(unpacking)?, member)
        .map_err(unpacking)?;
    let mut reader = GzipReader::new(Cursor::new(archive)).map_err(unpacking)?;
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

/// IEEE 802.3 CRC-32 table (reversed polynomial `0xedb8_8320`) used by gzip.
const GZIP_CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn gzip_crc32(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc = GZIP_CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

/// Streams a single RFC 1952 gzip member through `miniz_oxide`, verifying
/// the header, CRC-32, and ISIZE trailer.
struct GzipReader<R> {
    inner: R,
    state: Box<miniz_oxide::inflate::stream::InflateState>,
    input: Vec<u8>,
    pos: usize,
    len: usize,
    crc: u32,
    isize: u32,
    done: bool,
}

impl<R: Read> GzipReader<R> {
    fn new(mut inner: R) -> io::Result<Self> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        let mut header = [0u8; 10];
        inner
            .read_exact(&mut header)
            .map_err(|_| invalid("truncated gzip header"))?;
        if header[0] != 0x1f || header[1] != 0x8b {
            return Err(invalid("not a gzip stream"));
        }
        if header[2] != 8 {
            return Err(invalid("unsupported gzip compression method"));
        }
        let flags = header[3];
        if flags & 0xe0 != 0 {
            return Err(invalid("unknown gzip header flags"));
        }
        if flags & 0x04 != 0 {
            let mut len = [0u8; 2];
            inner
                .read_exact(&mut len)
                .map_err(|_| invalid("truncated gzip extra field"))?;
            let extra = u64::from(u16::from_le_bytes(len));
            if io::copy(&mut inner.by_ref().take(extra), &mut io::sink())? != extra {
                return Err(invalid("truncated gzip extra field"));
            }
        }
        for flag in [0x08u8, 0x10] {
            if flags & flag != 0 {
                let mut byte = [0u8; 1];
                loop {
                    inner
                        .read_exact(&mut byte)
                        .map_err(|_| invalid("truncated gzip header string"))?;
                    if byte[0] == 0 {
                        break;
                    }
                }
            }
        }
        if flags & 0x02 != 0 {
            let mut crc16 = [0u8; 2];
            inner
                .read_exact(&mut crc16)
                .map_err(|_| invalid("truncated gzip header CRC"))?;
        }
        Ok(Self {
            inner,
            state: miniz_oxide::inflate::stream::InflateState::new_boxed(
                miniz_oxide::DataFormat::Raw,
            ),
            input: vec![0; 64 * 1024],
            pos: 0,
            len: 0,
            crc: !0,
            isize: 0,
            done: false,
        })
    }

    fn verify_trailer(&mut self) -> io::Result<()> {
        let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
        let mut trailer = [0u8; 8];
        let buffered = (self.len - self.pos).min(8);
        trailer[..buffered].copy_from_slice(&self.input[self.pos..self.pos + buffered]);
        self.pos += buffered;
        if buffered < 8 {
            self.inner
                .read_exact(&mut trailer[buffered..])
                .map_err(|_| invalid("truncated gzip trailer"))?;
        }
        let expected_crc = u32::from_le_bytes(trailer[0..4].try_into().unwrap());
        let expected_isize = u32::from_le_bytes(trailer[4..8].try_into().unwrap());
        if !self.crc != expected_crc {
            return Err(invalid("gzip CRC-32 mismatch"));
        }
        if self.isize != expected_isize {
            return Err(invalid("gzip length mismatch"));
        }
        let mut extra = [0u8; 1];
        if self.pos < self.len || self.inner.read(&mut extra)? != 0 {
            return Err(invalid("trailing bytes after gzip stream"));
        }
        self.done = true;
        Ok(())
    }
}

impl<R: Read> Read for GzipReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        use miniz_oxide::inflate::stream::inflate;
        use miniz_oxide::{MZError, MZFlush, MZStatus};
        if self.done || out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pos == self.len {
                self.len = self.inner.read(&mut self.input)?;
                self.pos = 0;
            }
            let result = inflate(
                &mut self.state,
                &self.input[self.pos..self.len],
                out,
                MZFlush::None,
            );
            self.pos += result.bytes_consumed;
            if result.bytes_written > 0 {
                self.crc = gzip_crc32(self.crc, &out[..result.bytes_written]);
                self.isize = self.isize.wrapping_add(result.bytes_written as u32);
            }
            match result.status {
                Ok(MZStatus::StreamEnd) => {
                    self.verify_trailer()?;
                    return Ok(result.bytes_written);
                }
                Ok(_) | Err(MZError::Buf) => {
                    if result.bytes_written > 0 {
                        return Ok(result.bytes_written);
                    }
                    if result.bytes_consumed == 0 && self.pos == self.len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "truncated gzip stream",
                        ));
                    }
                }
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "corrupt gzip stream",
                    ));
                }
            }
        }
    }
}

/// Scans a POSIX tar stream to EOF (so a wrapping gzip stream's trailer is
/// verified) and returns `(data_offset, size)` of the single regular file
/// named `wanted` (ignoring leading `./`).
fn find_tar_member(mut reader: impl Read, wanted: &str) -> io::Result<(u64, u64)> {
    const MAX_META: u64 = 64 * 1024;
    let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
    let mut block = [0u8; 512];
    let mut offset = 0u64;
    let mut found: Option<(u64, u64)> = None;
    let mut next_name: Option<String> = None;
    let mut next_size: Option<u64> = None;
    while read_tar_block(&mut reader, &mut block)? {
        offset = offset
            .checked_add(512)
            .ok_or_else(|| invalid("tar archive is too large".to_string()))?;
        if block.iter().all(|&b| b == 0) {
            break;
        }
        verify_tar_checksum(&block)?;
        let header_size = parse_tar_number(&block[124..136])?;
        let typeflag = block[156];
        let padded = header_size
            .checked_next_multiple_of(512)
            .ok_or_else(|| invalid("tar entry size overflow".to_string()))?;
        if typeflag == b'L' || typeflag == b'x' {
            if header_size > MAX_META {
                return Err(invalid("tar metadata entry is too large".to_string()));
            }
            let mut meta = vec![0u8; header_size as usize];
            reader
                .read_exact(&mut meta)
                .map_err(|_| invalid("truncated tar metadata entry".to_string()))?;
            let pad = padded - header_size;
            if io::copy(&mut reader.by_ref().take(pad), &mut io::sink())? != pad {
                return Err(invalid("truncated tar metadata padding".to_string()));
            }
            offset = offset
                .checked_add(padded)
                .ok_or_else(|| invalid("tar archive is too large".to_string()))?;
            if typeflag == b'L' {
                let end = meta.iter().position(|&b| b == 0).unwrap_or(meta.len());
                let name = String::from_utf8(meta[..end].to_vec())
                    .map_err(|_| invalid("non-UTF-8 tar long name".to_string()))?;
                next_name = Some(name);
            } else {
                parse_pax_header(&meta, &mut next_name, &mut next_size)?;
            }
            continue;
        }
        let size = next_size.take().unwrap_or(header_size);
        let padded = size
            .checked_next_multiple_of(512)
            .ok_or_else(|| invalid("tar entry size overflow".to_string()))?;
        let name = match next_name.take() {
            Some(name) => name,
            None => tar_entry_name(&block)?,
        };
        let mut normalized = name.as_str();
        while let Some(rest) = normalized.strip_prefix("./") {
            normalized = rest;
        }
        if normalized == wanted {
            if typeflag != b'0' && typeflag != 0 {
                return Err(invalid(format!(
                    "tar entry `{wanted}` isn't a regular file"
                )));
            }
            if found.is_some() {
                return Err(invalid(format!(
                    "tar archive contains more than one `{wanted}`"
                )));
            }
            found = Some((offset, size));
        }
        if io::copy(&mut reader.by_ref().take(padded), &mut io::sink())? != padded {
            return Err(invalid("truncated tar entry".to_string()));
        }
        offset = offset
            .checked_add(padded)
            .ok_or_else(|| invalid("tar archive is too large".to_string()))?;
    }
    io::copy(&mut reader, &mut io::sink())?;
    found.ok_or_else(|| invalid(format!("tar archive doesn't contain `{wanted}`")))
}

fn read_tar_block(reader: &mut impl Read, block: &mut [u8; 512]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < 512 {
        match reader.read(&mut block[filled..])? {
            0 if filled == 0 => return Ok(false),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "truncated tar block",
                ));
            }
            n => filled += n,
        }
    }
    Ok(true)
}

fn verify_tar_checksum(block: &[u8; 512]) -> io::Result<()> {
    let expected = parse_tar_number(&block[148..156])?;
    let mut sum = 0u64;
    for (index, &byte) in block.iter().enumerate() {
        sum += u64::from(if (148..156).contains(&index) {
            b' '
        } else {
            byte
        });
    }
    if sum != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "tar header checksum mismatch",
        ));
    }
    Ok(())
}

fn parse_tar_number(field: &[u8]) -> io::Result<u64> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid tar header number");
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        let mut value = u64::from(field[0] & 0x7f);
        for &byte in &field[1..] {
            value = value
                .checked_shl(8)
                .ok_or_else(invalid)?
                .checked_add(u64::from(byte))
                .ok_or_else(invalid)?;
        }
        return Ok(value);
    }
    let text = std::str::from_utf8(field).map_err(|_| invalid())?;
    let trimmed = text.trim_matches(|c: char| c == '\0' || c == ' ');
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|_| invalid())
}

fn tar_entry_name(block: &[u8; 512]) -> io::Result<String> {
    fn cstr(slice: &[u8]) -> io::Result<&str> {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        std::str::from_utf8(&slice[..end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 tar entry name"))
    }
    let name = cstr(&block[0..100])?;
    let ustar = &block[257..263] == b"ustar\0" || &block[257..263] == b"ustar ";
    if ustar {
        let prefix = cstr(&block[345..500])?;
        if !prefix.is_empty() {
            return Ok(format!("{prefix}/{name}"));
        }
    }
    Ok(name.to_owned())
}

fn parse_pax_header(
    data: &[u8],
    name: &mut Option<String>,
    size: &mut Option<u64>,
) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid PAX extended header");
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ').ok_or_else(invalid)?;
        let len: usize = std::str::from_utf8(&rest[..space])
            .map_err(|_| invalid())?
            .parse()
            .map_err(|_| invalid())?;
        if len <= space + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            return Err(invalid());
        }
        let record = &rest[space + 1..len - 1];
        if let Some(eq) = record.iter().position(|&b| b == b'=') {
            let key = &record[..eq];
            let value = std::str::from_utf8(&record[eq + 1..]).map_err(|_| invalid())?;
            if key == b"path" {
                *name = Some(value.to_owned());
            } else if key == b"size" {
                *size = Some(value.parse::<u64>().map_err(|_| invalid())?);
            }
        }
        rest = &rest[len..];
    }
    Ok(())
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

/// A writer that notes whether a write to `out` failed, so that an error of
/// the store isn't taken for one of what is written to it.
struct Noting<'a> {
    out: &'a mut dyn Write,
    failed: bool,
}

impl Write for Noting<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.write(buf).inspect_err(|_| self.failed = true)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush().inspect_err(|_| self.failed = true)
    }
}

/// The harness layer's key. Its image is a function of the harness and its
/// files' digests.
fn harness_key(locked: &Locked) -> String {
    let mut hash = Sha256Context::new();
    hash.update(b"harness\0");
    hash.update(lock::name(locked.harness).as_bytes());
    hash.update(b"\0");
    hash.update(locked.sha256.as_bytes());
    if let Companion::Digest(host) = &locked.code_mode_host {
        hash.update(b"\0");
        hash.update(host.as_bytes());
    }
    if let Companion::Digest(bwrap) = &locked.bwrap {
        hash.update(b"\0bwrap\0");
        hash.update(bwrap.as_bytes());
    }
    ::store::hex(hash.finish())
}

/// An OS layer's key, from its name and the digest it is pinned to.
fn os_key(image: &lock::Image) -> String {
    let mut hash = Sha256Context::new();
    hash.update(format!("OS {}\0", image.layer.name()).as_bytes());
    hash.update(image.sha256.as_bytes());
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
        Reach::Approved(Some(Grants::from_str(listed).unwrap()))
    }

    fn not_checked(line: usize, why: &str) -> Finding {
        Finding {
            line,
            level: Level::Warning,
            message: format!("not checked: {why}"),
        }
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
    /// directory, across two `SKILL` lines, or across `SKILL` and `PLUGIN`
    /// lines) emits no duplicate-name error in `Reading::findings`, keeps
    /// warnings from other lines, and still passes the oversized skill text to
    /// `Reading::texts`, while `Reach::All` still reports the errors.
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
        assert_eq!(bounded.findings.len(), 1, "{:?}", bounded.findings);
        assert_eq!(bounded.findings[0].line, 3);
        assert_eq!(bounded.findings[0].level, Level::Warning);
        assert!(
            bounded.findings[0].message.contains("`synced`"),
            "{:?}",
            bounded.findings[0]
        );
        assert!(
            bounded
                .texts
                .skills
                .iter()
                .any(|s| s.line == 2 && s.name == "dup" && s.text.len() > lint::MAX_FILE),
            "oversized skill text missing from Reading::texts"
        );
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
        assert_eq!(bounded.findings.len(), 1, "{:?}", bounded.findings);
        assert_eq!(bounded.findings[0].line, 3);
        assert_eq!(bounded.findings[0].level, Level::Warning);
        assert!(
            bounded
                .texts
                .skills
                .iter()
                .any(|s| s.line == 2 && s.name == "dup" && s.text.len() > lint::MAX_FILE),
            "oversized remote skill text missing from Reading::texts"
        );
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

        // 3. Across two `SKILL` lines (local + local and remote + local) and across
        //    `SKILL` and `PLUGIN` lines in both directions + warning on another line.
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
                ("s-deploy/deploy/SKILL.md", &small("deploy")),
                ("s-check/check/SKILL.md", &big("check")),
                (
                    "p-small/.claude-plugin/plugin.json",
                    b"{\"name\":\"p-small\"}\n",
                ),
                ("p-small/skills/check/SKILL.md", &small("check")),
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
SKILL ./s-deploy
SKILL ./s-check
PLUGIN ./p-small
SKILL ./warn
";
        let bounded = reading(&root, agentfile, Some(&lockfile), Reach::Approved(None));
        let all = reading(&root, agentfile, Some(&lockfile), Reach::All);
        assert_eq!(bounded.findings.len(), 1, "{:?}", bounded.findings);
        assert_eq!(bounded.findings[0].line, 9);
        assert_eq!(bounded.findings[0].level, Level::Warning);
        for (line, name) in [(2, "dup"), (4, "dup"), (5, "deploy"), (7, "check")] {
            assert!(
                bounded
                    .texts
                    .skills
                    .iter()
                    .any(|s| s.line == line && s.name == name && s.text.len() > lint::MAX_FILE),
                "missing oversized text for {name} on line {line}"
            );
        }
        assert!(
            all.findings
                .iter()
                .all(|finding| finding.level == Level::Error),
            "{:?}",
            all.findings
        );
        assert_eq!(all.findings.len(), 4, "{:?}", all.findings);

        // 4. Translated `PLUGIN` with nested skills (`rendering.nested = true`
        //    under `AGENT codex`) and nested `SKILL` (local and remote): an
        //    oversized skill emits no duplicate error, keeps plugin warnings,
        //    and stays in `Reading::texts`.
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
                ("s-inner/inner/SKILL.md", &small("inner")),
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
SKILL ./s-inner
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
        for (line, name) in [(2, "inner"), (4, "parent"), (5, "parent")] {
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
        assert_eq!(all.findings.len(), 2, "{:?}", all.findings);
        assert!(
            all.findings.iter().any(|f| f.line == 3
                && f.message
                    .contains("a skill named `inner` comes from line 2 too")),
            "{:?}",
            all.findings
        );
        assert!(
            all.findings.iter().any(|f| f.line == 5
                && f.message
                    .contains("a skill named `parent` comes from line 4 too")),
            "{:?}",
            all.findings
        );
    }
}
