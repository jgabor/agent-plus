//! `Agentfile.lock`, from SPEC.md's Build section, in the Agentfile's line
//! syntax and with its argument reader, as the store's records are:
//!
//! ```text
//! LOCK 1
//! HARNESS claude 2.1.3 x86_64 0b1f63c4… arm64 9c2e81d7…
//! ```
//!
//! `LOCK 1` is the format header, written as the first line. Headerless
//! pre-v0.1.0 lockfiles are accepted as legacy input and converted to `LOCK 1`
//! on the next successful write.
//!
//! `HARNESS` holds the harness, its exact version, and for each architecture
//! that a guest can have, its name and then the SHA-256 digest of the file the
//! harness is installed from there, or `-` when its publisher has none. For
//! Codex, that digest is followed by the digest of the file its code-mode
//! host is installed from, and then of the file its bubblewrap is installed
//! from, each `-` for a release that publishes none. A Codex architecture that
//! ends before either was written before `ap` installed it. An architecture
//! that isn't there is one that `ap` couldn't ask the publisher about.
//!
//! ```text
//! OS minimal 13-ap.2 x86_64 92bc91d05… arm64 64a77f9ff…
//! OS standard 13-ap.9 x86_64 ead7e739d… arm64 789c1b31c…
//! ```
//!
//! Each `OS` line holds one layer of the OS image, as [`OsLayer`] names it,
//! its version, and its SHA-256 digest for each architecture, which
//! [`Image::url`] downloads. A lock holds the layers of one tier, each once. A
//! build uses them when they are the layers of the Agentfile's tier, and
//! otherwise the layers `ap` pins for it, [`pinned`].
//!
//! On both, a digest with no architecture before it is x86_64's, from a lock
//! that held no other.
//!
//! ```text
//! SOURCE https://github.com/torvalds/linux v6.12 refs/tags/v6.12 adc218676…
//! SOURCE https://github.com/me/private HEAD refs/heads/main 5f0c6e1b2… credentials
//! ```
//!
//! `SOURCE` holds a remote source's repository, the ref the Agentfile names,
//! or `HEAD` for none, the full name of the ref it resolved through, or `-`
//! for a commit, and the commit, and then `credentials` if fetching it
//! needed your git credentials. Each repository and ref has one line, in the
//! order the Agentfile first names them. Another repository, which the entry
//! of a plugin that a `PLUGIN` picks from its marketplace names, comes after
//! the marketplace.
//!
//! ```text
//! MODEL opus claude-opus-5-5
//! MODEL - gpt-5.5
//! ```
//!
//! `MODEL` holds the name the Agentfile's `MODEL` gives, or `-` for an
//! Agentfile with none, and then the model that a session's harness reported
//! (1 to 256 bytes of printable ASCII, with no space). A lockfile holds one
//! `MODEL` line at most. Any other line is an error.
//!
//! [`settle`] resolves what `AGENT` names, and downloads the harness into the
//! download cache, from the [`ORIGINS`] each harness is published at.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use ::store::is_digest;
use agentfile::{Agent, Harness, Os, print_argument, read_arguments};
use extensions::json::{self, Value};

use graviola::hashing::sha2::Sha256Context;

use crate::add;
use crate::fetch::{self, Arch, Client, Pin};
use crate::paths::{self, HostPath};
use crate::store::{self, Store};

/// Where Anthropic publishes Claude Code. `<base>/<channel>` holds a
/// channel's version, such as `2.1.311`, `<base>/<version>/manifest.json` the
/// SHA-256 digest of each platform's file, and
/// `<base>/<version>/<platform>/claude` the file.
pub const ANTHROPIC: &str = "https://downloads.claude.ai/claude-code-releases";

/// Where OpenAI publishes Codex's releases in GitHub's API.
/// `<api>/releases/latest` is the newest release, and
/// `<api>/releases/tags/rust-v<version>` a version's. Each lists its assets,
/// with the SHA-256 digest of each.
pub const OPENAI_API: &str = "https://api.github.com/repos/openai/codex";

/// Where OpenAI publishes Codex's files.
/// `<base>/releases/download/rust-v<version>/<asset>` is a release's asset.
pub const OPENAI: &str = "https://github.com/openai/codex";

/// Where Google publishes Antigravity's releases in GitHub's API.
/// `<api>/releases/latest` is the newest release, and
/// `<api>/releases/tags/<version>` a version's. Each lists its assets, with
/// the SHA-256 digest of each.
pub const ANTIGRAVITY_API: &str = "https://api.github.com/repos/google-antigravity/antigravity-cli";

/// Where Google publishes Antigravity's files.
/// `<base>/releases/download/<version>/<asset>` is a release's asset.
pub const ANTIGRAVITY: &str = "https://github.com/google-antigravity/antigravity-cli";

/// Where OpenCode's releases are in GitHub's API. `<api>/releases/latest` is
/// the newest release, and `<api>/releases/tags/v<version>` a version's. Each
/// lists its assets, with the SHA-256 digest of each.
pub const OPENCODE_API: &str = "https://api.github.com/repos/anomalyco/opencode";

/// Where OpenCode's files are.
/// `<base>/releases/download/v<version>/<asset>` is a release's asset.
pub const OPENCODE: &str = "https://github.com/anomalyco/opencode";

/// What the publisher of `harness` calls each file that a guest of `arch`
/// installs it from, after a version's own URL, in the order of
/// [`Files::all`]. Claude Code's file is the binary. Codex's are static
/// binaries, each in one zstd frame: Codex, the code-mode host that Codex
/// 0.171.0 runs every tool through, which releases publish from 0.143.0, and
/// the bubblewrap that its sandbox runs each command in, which they publish
/// from 0.129.0. Antigravity's and OpenCode's are the glibc binary, in a
/// gzip-compressed tar archive.
fn assets(harness: Harness, arch: Arch) -> &'static [&'static str] {
    match (harness, arch) {
        (Harness::Claude, Arch::X86_64) => &["linux-x64/claude"],
        (Harness::Claude, Arch::Arm64) => &["linux-arm64/claude"],
        (Harness::Codex, Arch::X86_64) => &[
            "codex-x86_64-unknown-linux-musl.zst",
            "codex-code-mode-host-x86_64-unknown-linux-musl.zst",
            "bwrap-x86_64-unknown-linux-musl.zst",
        ],
        (Harness::Codex, Arch::Arm64) => &[
            "codex-aarch64-unknown-linux-musl.zst",
            "codex-code-mode-host-aarch64-unknown-linux-musl.zst",
            "bwrap-aarch64-unknown-linux-musl.zst",
        ],
        (Harness::Antigravity, Arch::X86_64) => &["agy_cli_linux_x64.tar.gz"],
        (Harness::Antigravity, Arch::Arm64) => &["agy_cli_linux_arm64.tar.gz"],
        (Harness::OpenCode, Arch::X86_64) => &["opencode-linux-x64.tar.gz"],
        (Harness::OpenCode, Arch::Arm64) => &["opencode-linux-arm64.tar.gz"],
    }
}

/// The prefix of a Codex release's tag, before its version.
const CODEX_TAG: &str = "rust-v";

/// The prefix of an OpenCode release's tag, before its version.
const OPENCODE_TAG: &str = "v";

/// The most a GitHub release may hold. Codex's are about 350 KiB, most of
/// it the list of assets.
const MAX_RELEASE_BYTES: u64 = 4 * 1024 * 1024;

/// Where [`settle`] resolves and downloads each harness, and for which guest.
pub struct Origins<'a> {
    /// The guest's architecture.
    pub arch: Arch,
    /// Claude Code's releases, as [`ANTHROPIC`].
    pub claude: &'a str,
    /// Codex's releases in GitHub's API, as [`OPENAI_API`].
    pub codex_api: &'a str,
    /// Codex's files, as [`OPENAI`].
    pub codex: &'a str,
    /// Antigravity's releases in GitHub's API, as [`ANTIGRAVITY_API`].
    pub antigravity_api: &'a str,
    /// Antigravity's files, as [`ANTIGRAVITY`].
    pub antigravity: &'a str,
    /// OpenCode's releases in GitHub's API, as [`OPENCODE_API`].
    pub opencode_api: &'a str,
    /// OpenCode's files, as [`OPENCODE`].
    pub opencode: &'a str,
}

/// Where each harness is published, for a guest on this host.
pub const ORIGINS: Origins<'static> = Origins {
    arch: Arch::HOST,
    claude: ANTHROPIC,
    codex_api: OPENAI_API,
    codex: OPENAI,
    antigravity_api: ANTIGRAVITY_API,
    antigravity: ANTIGRAVITY,
    opencode_api: OPENCODE_API,
    opencode: OPENCODE,
};

/// The most a version or a manifest may hold. Both are far smaller.
const MAX_TEXT_BYTES: u64 = 64 * 1024;

/// The most bytes that a build reads of the Agentfile, the lockfile, the
/// `PROMPT` file, and all the `SYSTEM` files, so that none can use up the
/// host's memory before you approve anything. A session reads no more of the
/// lockfile, which an agent can change through a share. No limit that a
/// harness gives for its instructions is higher.
pub const MAX_BUILD_TEXT: usize = 4 << 20;

/// What `ap` says of the file at `path` when it is over [`MAX_BUILD_TEXT`].
pub fn past_limit(path: &Path) -> String {
    format!(
        "{} is over {} MiB, the most that a build reads",
        path.display(),
        MAX_BUILD_TEXT >> 20
    )
}

/// The longest model name a harness may report, in bytes.
pub const MAX_MODEL_BYTES: usize = 256;

/// The lockfile format version this `ap` writes and accepts.
pub const FORMAT_VERSION: u32 = 1;

/// The format header of a lockfile read from disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// An explicit `LOCK 1` header.
    V1,
    /// A pre-v0.1.0 headerless legacy lockfile.
    Legacy,
}

/// What a lockfile holds for a guest of each architecture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerArch<T> {
    pub x86_64: T,
    pub arm64: T,
}

impl<T> PerArch<T> {
    fn new(mut of: impl FnMut(Arch) -> T) -> PerArch<T> {
        PerArch {
            x86_64: of(Arch::X86_64),
            arm64: of(Arch::Arm64),
        }
    }

    pub fn get(&self, arch: Arch) -> &T {
        match arch {
            Arch::X86_64 => &self.x86_64,
            Arch::Arm64 => &self.arm64,
        }
    }

    fn get_mut(&mut self, arch: Arch) -> &mut T {
        match arch {
            Arch::X86_64 => &mut self.x86_64,
            Arch::Arm64 => &mut self.arm64,
        }
    }
}

impl<'a> PerArch<&'a [String]> {
    /// The fields after each architecture's name in `arguments`, or `None`
    /// when a name has no field after it or is there twice. Fields with no
    /// name before them are x86_64's.
    fn read(arguments: &'a [String]) -> Option<Self> {
        let named = |field: &String| Arch::ALL.into_iter().find(|arch| arch.name() == field);
        let mut fields = PerArch::new(|_| [].as_slice());
        let mut rest = arguments;
        while let Some((first, after)) = rest.split_first() {
            let (arch, of) = named(first).map_or((Arch::X86_64, rest), |arch| (arch, after));
            let end = of.iter().position(|field| named(field).is_some());
            let (own, next) = of.split_at(end.unwrap_or(of.len()));
            if own.is_empty() || !fields.get(arch).is_empty() {
                return None;
            }
            *fields.get_mut(arch) = own;
            rest = next;
        }
        Some(fields)
    }
}

/// What a lockfile pins.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lock {
    pub harness: Option<Locked>,
    /// The OS image's layers, lowest first.
    pub os: Vec<Image>,
    pub sources: Vec<Source>,
    /// The resolved model recorded by a session, if any.
    pub model: Option<Model>,
}

/// The model a session recorded for the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    /// The name that the Agentfile's `MODEL` gives, or `None` for an
    /// Agentfile with none, written as `-`.
    pub name: Option<String>,
    /// The resolved model that the agent's harness reported.
    pub resolved: String,
}

/// What [`record_model`] did with the model a session's harness reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelRecord {
    /// The directory has no lockfile, so nothing was written.
    Missing,
    /// The lockfile doesn't name the agent's harness, or its `MODEL` line
    /// doesn't hold the name the agent was built with (or `-` for none), so
    /// nothing was recorded or compared.
    Unmatched,
    /// The lockfile had no `MODEL` line, and one was written atomically.
    Recorded,
    /// The lockfile already recorded the same model.
    Unchanged,
    /// The lockfile records another model, and was left unchanged.
    Differs { locked: String },
}

/// Whether `model` is a valid reported model name: 1 to 256 bytes of
/// printable ASCII, with no space.
pub fn is_valid_model(model: &str) -> bool {
    (1..=MAX_MODEL_BYTES).contains(&model.len()) && model.bytes().all(|b| b.is_ascii_graphic())
}

/// A layer of an OS image. The guest stacks them in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OsLayer {
    /// The `minimal` tier.
    Minimal,
    /// What the `standard` tier adds to `minimal`.
    Standard,
    /// The Debian packages that the `desktop` tier adds to `standard`.
    Desktop,
    /// Our compositor, which the `desktop` tier adds too.
    Compositor,
}

impl OsLayer {
    const ALL: [OsLayer; 4] = [
        OsLayer::Minimal,
        OsLayer::Standard,
        OsLayer::Desktop,
        OsLayer::Compositor,
    ];

    /// The layers of the image of `os`, lowest first.
    pub fn of(os: Os) -> &'static [OsLayer] {
        let count = match os {
            Os::Minimal => 1,
            Os::Standard => 2,
            Os::Desktop => 4,
        };
        &Self::ALL[..count]
    }

    /// The name of the layer, in its `OS` line, its release, and
    /// `guest/os/pin.toml`.
    pub fn name(self) -> &'static str {
        match self {
            OsLayer::Minimal => Os::Minimal.name(),
            OsLayer::Standard => Os::Standard.name(),
            OsLayer::Desktop => Os::Desktop.name(),
            OsLayer::Compositor => "compositor",
        }
    }

    /// The oldest version of the layer this `ap` builds with. `minimal`
    /// 13-ap.2 added the CA certificates that SPEC.md's OS section promises,
    /// and `compositor` 13-ap.3 the accessibility bus that the built-in MCP
    /// server's `ui_tree` and `ui_act` read. The others start at their first
    /// release.
    pub fn oldest(self) -> &'static str {
        match self {
            OsLayer::Minimal => "13-ap.2",
            OsLayer::Compositor => "13-ap.3",
            OsLayer::Standard | OsLayer::Desktop => "13-ap.1",
        }
    }
}

/// One layer of the OS image a lockfile pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub layer: OsLayer,
    /// The version of the guest's release that publishes it.
    pub version: String,
    /// The SHA-256 digest of the layer, or `None` for an architecture that
    /// the lock has none for.
    pub sha256: PerArch<Option<String>>,
}

/// The layer's line in a lockfile.
impl fmt::Display for Image {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "OS {} {}", self.layer.name(), self.version)?;
        for arch in Arch::ALL {
            if let Some(sha256) = self.sha256.get(arch) {
                write!(f, " {} {sha256}", arch.name())?;
            }
        }
        Ok(())
    }
}

impl Image {
    /// The version of `layer` that this `ap` pins, from `guest/os/pin.toml`.
    pub fn pinned(layer: OsLayer) -> Image {
        Image {
            layer,
            version: fetch::os_version(layer.name()).to_string(),
            sha256: PerArch::new(|arch| Some(fetch::os_on(arch, layer.name()).sha256.to_string())),
        }
    }

    /// This layer, with the digest it lacks for an architecture when it is the
    /// one that this `ap` pins: at its version, with no digest that differs.
    fn completed(&self) -> Image {
        let pinned = Image::pinned(self.layer);
        let differs = |arch| {
            let locked = self.sha256.get(arch);
            locked.is_some() && locked != pinned.sha256.get(arch)
        };
        match self.version != pinned.version || Arch::ALL.into_iter().any(differs) {
            true => self.clone(),
            false => pinned,
        }
    }

    /// The digest of the layer for a guest on this host, which a layer that
    /// isn't [`Image::unsupported`] there has.
    pub fn own(&self) -> &str {
        let own = self.sha256.get(Arch::HOST).as_deref();
        own.expect("the build stops at a layer with no digest")
    }

    /// Where the layer is published for a guest of `arch`. Each version has a
    /// release of its own for each architecture, so this is x86_64's URL in
    /// `guest/os/pin.toml` with this layer's in it, such as
    /// `<base>/os-minimal-arm64-13-ap.2/minimal.erofs`.
    pub fn url(&self, arch: Arch) -> String {
        let name = self.layer.name();
        let arch = match arch {
            Arch::X86_64 => "",
            Arch::Arm64 => "arm64-",
        };
        let pin = fetch::os_on(Arch::X86_64, name);
        pin.url.replacen(
            &format!("/os-{name}-{}/", fetch::os_version(name)),
            &format!("/os-{name}-{arch}{}/", self.version),
            1,
        )
    }

    /// Why a build for a guest of `arch` needs `ap update` to lock another
    /// image: this layer is older than [`OsLayer::oldest`], or it has no
    /// digest for `arch`. A version that isn't `<Debian release>-ap.<n>` counts
    /// as older.
    pub fn unsupported(&self, arch: Arch) -> Option<String> {
        let (name, version) = (self.layer.name(), &self.version);
        let oldest = self.layer.oldest();
        let why = if release(version) < release(oldest) {
            format!("is older than {oldest}, the oldest image `ap` builds with")
        } else if self.sha256.get(arch).is_none() {
            format!("has no digest for {}", arch.name())
        } else {
            return None;
        };
        Some(format!(
            "OS {name} {version} {why}. Run `ap update` to lock the image `ap` pins"
        ))
    }
}

/// The layers this `ap` pins for the image of `os`, lowest first.
pub fn pinned(os: Os) -> Vec<Image> {
    OsLayer::of(os).iter().copied().map(Image::pinned).collect()
}

/// An image's version, `<Debian release>-ap.<n>`, as numbers to compare.
fn release(version: &str) -> Option<(u64, u64)> {
    let (debian, build) = version.split_once("-ap.")?;
    Some((debian.parse().ok()?, build.parse().ok()?))
}

/// A remote source a lockfile pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    /// The URL of the repository.
    pub repository: String,
    /// The ref as the Agentfile names it, or `HEAD` for none.
    pub reference: String,
    /// What it resolved to.
    pub resolved: crate::source::Resolved,
    /// Whether fetching it needed your git credentials.
    pub credentials: bool,
}

/// The harness a lockfile pins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locked {
    pub harness: Harness,
    /// An exact version.
    pub version: String,
    pub files: PerArch<Files>,
}

/// What a lock records of the files that a harness is installed from, for one
/// architecture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Files {
    /// The harness's own program.
    pub program: Recorded,
    /// Codex's code-mode host.
    pub code_mode_host: Recorded,
    /// The bubblewrap that Codex's sandbox runs commands in.
    pub bwrap: Recorded,
}

impl Files {
    /// The files, each from its place in [`Files::all`].
    fn new(of: impl FnMut(usize) -> Recorded) -> Files {
        let [program, code_mode_host, bwrap] = [0, 1, 2].map(of);
        Files {
            program,
            code_mode_host,
            bwrap,
        }
    }

    fn all(&self) -> [&Recorded; 3] {
        [&self.program, &self.code_mode_host, &self.bwrap]
    }

    /// The files that `fields` of a lockfile's line record, for a harness that
    /// is installed from `count` of them, or `None` when they aren't digests
    /// or `-`, or are too many.
    fn read(fields: &[String], count: usize) -> Option<Files> {
        let valid = |field: &String| field == "-" || is_digest(field);
        (fields.len() <= count && fields.iter().all(valid)).then(|| {
            Files::new(|place| match fields.get(place).map(String::as_str) {
                None if place >= count && !fields.is_empty() => Recorded::Unpublished,
                None => Recorded::Unrecorded,
                Some("-") => Recorded::Unpublished,
                Some(digest) => Recorded::Digest(digest.to_string()),
            })
        })
    }

    /// Whether the lock says for each file what its publisher has.
    fn answered(&self) -> bool {
        self.program == Recorded::Unpublished || !self.all().contains(&&Recorded::Unrecorded)
    }
}

/// What a lock records of a file that a harness is installed from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recorded {
    /// The file's SHA-256 digest.
    Digest(String),
    /// The release publishes none, or the harness has no such file.
    Unpublished,
    /// The lock doesn't say, because it is from before `ap` recorded the
    /// file, or `ap` couldn't ask its publisher.
    Unrecorded,
}

impl Recorded {
    pub fn digest(&self) -> Option<&str> {
        match self {
            Recorded::Digest(digest) => Some(digest),
            Recorded::Unpublished | Recorded::Unrecorded => None,
        }
    }
}

/// The digest, or `-` for none, as the lockfile writes it.
impl fmt::Display for Recorded {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.digest().unwrap_or("-"))
    }
}

/// What kind of problem a lockfile [`Error`] reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ErrorKind {
    /// Any malformed or duplicate record error.
    #[default]
    Malformed,
    /// An unsupported lockfile format header, such as `LOCK 2`.
    UnsupportedFormat,
    /// A record name this `ap` doesn't know.
    UnknownRecord,
}

/// A lockfile's error, on the line it is on, from 1.
#[derive(Debug, PartialEq, Eq)]
pub struct Error {
    pub line: usize,
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    /// Whether a later `ap` may support what this error refused.
    pub fn may_need_newer(&self) -> bool {
        matches!(
            self.kind,
            ErrorKind::UnsupportedFormat | ErrorKind::UnknownRecord
        )
    }

    /// The message for `ap`, appending a versioned hint when a later `ap` may
    /// support what was refused.
    pub fn formatted_message(&self) -> String {
        let subject = match self.kind {
            ErrorKind::UnsupportedFormat => Some("this lockfile format"),
            ErrorKind::UnknownRecord => Some("this lockfile record"),
            ErrorKind::Malformed => None,
        };
        crate::with_newer_hint(&self.message, subject)
    }

    /// Formats this error at `shown` (`<path>:<line>: <message>`), escaping
    /// what the lockfile chose and appending the versioned hint when a later
    /// `ap` may support it.
    pub fn format_at(&self, shown: impl std::fmt::Display) -> String {
        crate::diagnostic_at(shown, self.line, self.formatted_message())
    }
}

impl Lock {
    /// Reads the text of a lockfile.
    pub fn read(text: &str) -> Result<Lock, Error> {
        Self::read_with_format(text).map(|(lock, _)| lock)
    }

    /// Reads the text of a lockfile and reports whether it carried an explicit
    /// `LOCK 1` header or was a headerless legacy lockfile.
    pub fn read_with_format(text: &str) -> Result<(Lock, Format), Error> {
        let mut lock = Lock::default();
        let mut seen_header = false;
        let mut seen_record = false;
        for (index, content) in text.split('\n').enumerate() {
            let fail_kind = |kind: ErrorKind, message: String| Error {
                line: index + 1,
                kind,
                message,
            };
            let fail = |message: String| fail_kind(ErrorKind::Malformed, message);
            let content = content.trim();
            if content.is_empty() || content.starts_with('#') {
                continue;
            }
            let (word, rest) = content
                .split_once(char::is_whitespace)
                .unwrap_or((content, ""));
            let name = word.to_ascii_uppercase();
            if !matches!(
                name.as_str(),
                "HARNESS" | "OS" | "SOURCE" | "MODEL" | "LOCK"
            ) {
                return Err(fail_kind(
                    ErrorKind::UnknownRecord,
                    format!("unknown lockfile record `{word}`"),
                ));
            }
            let arguments = read_arguments(rest).map_err(fail)?;
            match name.as_str() {
                "LOCK" if seen_header => {
                    return Err(fail("a second `LOCK`".to_string()));
                }
                "LOCK" if seen_record => {
                    return Err(fail("`LOCK` must be the first record".to_string()));
                }
                "LOCK" => match arguments.as_slice() {
                    [version] if is_positive_integer(version) => match version.parse::<u32>() {
                        Ok(FORMAT_VERSION) => seen_header = true,
                        _ => {
                            return Err(fail_kind(
                                ErrorKind::UnsupportedFormat,
                                format!("unsupported lockfile format `LOCK {version}`"),
                            ));
                        }
                    },
                    _ => {
                        return Err(fail(
                            "`LOCK` takes a positive integer format version".to_string(),
                        ));
                    }
                },
                "HARNESS" if lock.harness.is_some() => {
                    return Err(fail("a second `HARNESS`".to_string()));
                }
                "HARNESS" => {
                    let malformed = || {
                        fail(
                            "`HARNESS` takes a harness, a version, and then `x86_64`, `arm64`, \
                             or both, each before a SHA-256 digest or `-`, and for Codex then \
                             the digests of its code-mode host and its bubblewrap, each or `-`"
                                .to_string(),
                        )
                    };
                    let [name, version, fields @ ..] = arguments.as_slice() else {
                        return Err(malformed());
                    };
                    let fields = PerArch::read(fields)
                        .filter(|_| check_version(version).is_ok())
                        .ok_or_else(malformed)?;
                    let harness = Harness::from_name(name)
                        .ok_or_else(|| fail(format!("`{name}` isn't a harness")))?;
                    let read = |arch| {
                        Files::read(fields.get(arch), assets(harness, arch).len())
                            .ok_or_else(malformed)
                    };
                    let files = PerArch {
                        x86_64: read(Arch::X86_64)?,
                        arm64: read(Arch::Arm64)?,
                    };
                    let digest = |arch| files.get(arch).program.digest().is_some();
                    if !Arch::ALL.into_iter().any(digest) {
                        return Err(malformed());
                    }
                    lock.harness = Some(Locked {
                        harness,
                        version: version.clone(),
                        files,
                    });
                }
                "OS" => {
                    let layer = arguments.first().and_then(|name| {
                        OsLayer::ALL.into_iter().find(|layer| layer.name() == name)
                    });
                    let read = |version: &String, fields| {
                        let fields = PerArch::read(fields)?;
                        let valid = |arch| match fields.get(arch) {
                            [] => true,
                            [sha256] => is_digest(sha256),
                            _ => false,
                        };
                        let any = Arch::ALL.iter().any(|arch| !fields.get(*arch).is_empty());
                        (any && Arch::ALL.into_iter().all(valid) && check_version(version).is_ok())
                            .then(|| PerArch::new(|arch| fields.get(arch).first().cloned()))
                    };
                    let image = match (layer, arguments.as_slice()) {
                        (Some(layer), [_, version, fields @ ..]) => {
                            read(version, fields).map(|sha256| Image {
                                layer,
                                version: version.clone(),
                                sha256,
                            })
                        }
                        _ => None,
                    };
                    let Some(image) = image else {
                        return Err(fail(format!(
                            "`OS` takes a layer, `{}`, `{}`, `{}`, or `{}`, a version, and then \
                             `x86_64`, `arm64`, or both, each before a SHA-256 digest",
                            OsLayer::Minimal.name(),
                            OsLayer::Standard.name(),
                            OsLayer::Desktop.name(),
                            OsLayer::Compositor.name(),
                        )));
                    };
                    if lock.os.iter().any(|locked| locked.layer == image.layer) {
                        return Err(fail(format!("a second `OS {}`", image.layer.name())));
                    }
                    lock.os.push(image);
                    lock.os.sort_by_key(|image| image.layer);
                }
                "SOURCE" => {
                    let (fields, credentials) = match arguments.as_slice() {
                        [fields @ .., last] if last == "credentials" => (fields, true),
                        fields => (fields, false),
                    };
                    let source = match fields {
                        [repository, reference, name, commit] => {
                            let name = match name.as_str() {
                                "-" => Some(None),
                                name if git::is_ref_name(name) => Some(Some(name.to_string())),
                                _ => None,
                            };
                            name.zip(git::Id::from_hex(commit).filter(|_| is_commit(commit)))
                                .map(|(name, commit)| Source {
                                    repository: repository.clone(),
                                    reference: reference.clone(),
                                    resolved: crate::source::Resolved { name, commit },
                                    credentials,
                                })
                        }
                        _ => None,
                    };
                    let Some(source) = source.filter(|source| {
                        !source.repository.is_empty() && !source.reference.is_empty()
                    }) else {
                        return Err(fail(
                            "`SOURCE` takes a repository, a ref, the full name of the ref it \
                             resolved through or `-`, a commit, and an optional `credentials`"
                                .to_string(),
                        ));
                    };
                    if lock.source(&source.repository, &source.reference).is_some() {
                        return Err(fail(format!(
                            "a second `SOURCE` for `{}` at `{}`",
                            source.repository, source.reference
                        )));
                    }
                    lock.sources.push(source);
                }
                "MODEL" if lock.model.is_some() => {
                    return Err(fail("a second `MODEL`".to_string()));
                }
                "MODEL" => match arguments.as_slice() {
                    [name, resolved] if !name.is_empty() && is_valid_model(resolved) => {
                        lock.model = Some(Model {
                            name: (name != "-").then(|| name.clone()),
                            resolved: resolved.clone(),
                        });
                    }
                    _ => {
                        return Err(fail(
                            "`MODEL` takes a model name or `-`, and a resolved model of 1 to 256 \
                             bytes of printable ASCII with no space"
                                .to_string(),
                        ));
                    }
                },
                _ => unreachable!("unknown records return before argument parsing"),
            }
            if name != "LOCK" {
                seen_record = true;
            }
        }
        let format = if seen_header {
            Format::V1
        } else {
            Format::Legacy
        };
        Ok((lock, format))
    }

    /// What the lock pins for `reference` in `repository`.
    pub fn source(&self, repository: &str, reference: &str) -> Option<&Source> {
        self.sources
            .iter()
            .find(|source| source.repository == repository && source.reference == reference)
    }

    /// The layers of the OS image of `os` that a build uses: the ones the
    /// lock records, when they are that image's layers, each
    /// [`Image::completed`], or else the ones `ap` pins for it.
    pub fn image(&self, os: Os) -> Vec<Image> {
        let locked: Vec<OsLayer> = self.os.iter().map(|image| image.layer).collect();
        match locked == OsLayer::of(os) {
            true => self.os.iter().map(Image::completed).collect(),
            false => pinned(os),
        }
    }

    /// Keeps the recorded `MODEL` line while the lockfile's harness is
    /// `harness` (at any version) and its name is `configured` (`None` for
    /// `-`). Otherwise drops it. Returns whether a `MODEL` line was dropped.
    pub fn retain_model(&mut self, harness: Harness, configured: Option<&str>) -> bool {
        let keep = self
            .harness
            .as_ref()
            .is_some_and(|locked| locked.harness == harness)
            && self
                .model
                .as_ref()
                .is_some_and(|model| model.name.as_deref() == configured);
        if !keep && self.model.is_some() {
            self.model = None;
            return true;
        }
        false
    }

    /// Forgets what `ap update` resolves again: every source, the recorded
    /// model, and the harness when `agent` names a channel. An exact version
    /// keeps the digest its lock records. The OS image stays until the build
    /// replaces it.
    pub fn forget(&mut self, agent: &Agent) {
        self.sources.clear();
        self.model = None;
        if !is_exact(&agent.version) {
            self.harness = None;
        }
    }

    /// Whether this lock can replace `now`, which the lockfile holds, and lose
    /// no pin that another `ap`, or a `git pull`, wrote there since it held
    /// `earlier`. The harness, the OS image, and the sources are each what
    /// they were, or what this lock has.
    pub fn replaces(&self, now: &Lock, earlier: &Lock) -> bool {
        (now.harness == earlier.harness || now.harness == self.harness)
            && (now.os == earlier.os || now.os == self.os)
            && (now.sources == earlier.sources || now.sources == self.sources)
    }

    /// The text of the lockfile.
    pub fn text(&self) -> String {
        let mut text = format!("LOCK {FORMAT_VERSION}\n");
        text.push_str(&self.harness_text());
        for image in &self.os {
            text.push_str(&format!("{image}\n"));
        }
        for source in &self.sources {
            let name = source.resolved.name.as_deref().unwrap_or("-");
            text.push_str(&format!(
                "SOURCE {} {} {} {}{}\n",
                print_argument(&source.repository),
                print_argument(&source.reference),
                print_argument(name),
                source.resolved.commit,
                if source.credentials {
                    " credentials"
                } else {
                    ""
                }
            ));
        }
        if let Some(model) = &self.model {
            let name = model.name.as_deref().unwrap_or("-");
            text.push_str(&format!(
                "MODEL {} {}\n",
                print_argument(name),
                print_argument(&model.resolved),
            ));
        }
        text
    }

    fn harness_text(&self) -> String {
        let Some(locked) = &self.harness else {
            return String::new();
        };
        let mut text = format!("HARNESS {} {}", locked.harness.name(), locked.version);
        for arch in Arch::ALL {
            let files = locked.files.get(arch).all();
            // A field that a lock doesn't record ends the architecture's.
            let recorded = (files.iter().take(assets(locked.harness, arch).len()))
                .take_while(|file| ***file != Recorded::Unrecorded);
            for (place, file) in recorded.enumerate() {
                if place == 0 {
                    text.push_str(&format!(" {}", arch.name()));
                }
                text.push_str(&format!(" {file}"));
            }
        }
        text.push('\n');
        text
    }
}

/// Settles the harness that `agent` names, and returns whether `lock`
/// changed. A lock that names it is [`Locked::completed`]. Any other resolves
/// again: a channel resolves to the exact version the harness's publisher
/// publishes for it, and the lock gets that version and the digest the
/// publisher publishes for each of its files, for a guest of each
/// architecture. One that `origins`' guest needs and the publisher doesn't
/// have is an error. Each file for that guest is downloaded into `cache`,
/// unless `cache` holds it or `stored` says the store has the harness layer. A
/// file whose digest isn't the lock's is an error, and isn't stored. A changed
/// lock checks a file the cache already holds, and it is the caller's to write.
pub fn settle(
    lock: &mut Lock,
    agent: &Agent,
    client: &Client,
    origins: &Origins,
    cache: &Path,
    stored: impl Fn(&Locked) -> bool,
) -> io::Result<bool> {
    let locked = match &lock.harness {
        Some(locked) if locked.pins(agent) => locked.completed(client, origins)?,
        _ => resolve(agent, client, origins)?,
    };
    if let Some(place) = locked.lacks(origins.arch) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "resolving `AGENT {}:{}`: {} {} has no SHA-256 digest for {}, its file for {}",
                agent.harness.name(),
                agent.version,
                crate::adapter::name(locked.harness),
                locked.version,
                assets(locked.harness, origins.arch)[place],
                origins.arch.name(),
            ),
        ));
    }
    let store = Store::flat(cache);
    let changed = lock.harness.as_ref() != Some(&locked);
    let stored = stored(&locked);
    for (what, sha256, url) in files(&locked, origins) {
        let file = store.path(sha256)?;
        // The build checks that whatever is at the path is the locked file,
        // but only after the caller writes a changed lock.
        let cached = fs::symlink_metadata(&file).is_ok();
        if cached && changed && !stored {
            check_file(&file, sha256, &what)?;
        }
        if !cached && !stored {
            check_version(&locked.version)?;
            fetch::fetch(&store, client, &Pin { url: &url, sha256 }).map_err(|error| {
                io::Error::new(error.kind(), format!("downloading {what}: {error}"))
            })?;
        }
    }
    lock.harness = Some(locked);
    Ok(changed)
}

/// Records or compares the model `reported` by a session's harness against
/// the lockfile at `path`, for an agent built with `harness` and `configured`
/// (`None` when the Agentfile has no `MODEL`).
///
/// Refuses a `reported` model that fails [`is_valid_model`], or a `configured`
/// name that is empty or `-`. Opens the directory that holds `path`, which is
/// canonical, and fails if a symlink is on the way there. Reads the lockfile
/// in it non-blockingly as a regular file, refuses one over
/// [`MAX_BUILD_TEXT`], and writes any new `MODEL` line there atomically
/// without following a symlink at `path`. Fails instead of writing one unless
/// [`paths::directory_id`] gives `directory_id` for that directory.
pub fn record_model(
    path: &Path,
    directory_id: Option<&str>,
    harness: Harness,
    configured: Option<&str>,
    reported: &str,
) -> io::Result<ModelRecord> {
    if !is_valid_model(reported) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a reported model must be 1 to 256 bytes of printable ASCII with no space",
        ));
    }
    if configured.is_some_and(|name| name.is_empty() || name == "-") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a configured model name can't be empty or `-`",
        ));
    }
    let shown = path.display();
    let failed = |error: io::Error| io::Error::new(error.kind(), format!("{shown}: {error}"));
    let opened = HostPath::recorded(path.to_owned())
        .open_parent()
        .and_then(|(dir, name)| {
            let opened = paths::open_in(&dir, &name).map_err(failed)?;
            let file = paths::regular(opened, path)?;
            Ok((dir, name, file))
        });
    let (dir, name, file) = match opened {
        Ok(opened) => opened,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ModelRecord::Missing),
        Err(error) => return Err(error),
    };
    let bytes = add::read_bounded(file, MAX_BUILD_TEXT).map_err(failed)?;
    if bytes.len() > MAX_BUILD_TEXT {
        return Err(io::Error::other(past_limit(path)));
    }
    let text = str::from_utf8(&bytes)
        .map_err(|error| failed(io::Error::new(io::ErrorKind::InvalidData, error)))?;
    let mut lock = Lock::read(text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.format_at(&shown)))?;
    if lock.harness.as_ref().map(|locked| locked.harness) != Some(harness) {
        return Ok(ModelRecord::Unmatched);
    }
    match &lock.model {
        None => {
            let found = paths::directory_id(&dir).map_err(failed)?;
            if directory_id != Some(found.as_str()) {
                return Err(failed(io::Error::other(
                    "can't tell that this directory is the one the agent was built from. If it is, build the agent again",
                )));
            }
            lock.model = Some(Model {
                name: configured.map(str::to_string),
                resolved: reported.to_string(),
            });
            paths::replace_in(&dir, &name, lock.text().as_bytes()).map_err(failed)?;
            Ok(ModelRecord::Recorded)
        }
        Some(existing) if existing.name.as_deref() != configured => Ok(ModelRecord::Unmatched),
        Some(existing) if existing.resolved == reported => Ok(ModelRecord::Unchanged),
        Some(existing) => Ok(ModelRecord::Differs {
            locked: existing.resolved.clone(),
        }),
    }
}

/// The files `locked` is installed from for the guest of `origins`: what each
/// is, its digest, and the URL `origins` publishes it at.
fn files<'a>(locked: &'a Locked, origins: &Origins) -> Vec<(String, &'a str, String)> {
    let version = &locked.version;
    // A release on GitHub, whose tag is `tag` and then its version.
    let release = |base: &str, tag: &str| format!("{base}/releases/download/{tag}{version}");
    let base = match locked.harness {
        Harness::Claude => format!("{}/{version}", origins.claude),
        Harness::Codex => release(origins.codex, CODEX_TAG),
        Harness::Antigravity => release(origins.antigravity, ""),
        Harness::OpenCode => release(origins.opencode, OPENCODE_TAG),
    };
    let files = locked.files.get(origins.arch).all();
    (assets(locked.harness, origins.arch).iter().zip(files))
        .enumerate()
        .filter_map(|(place, (asset, file))| {
            let sha256 = file.digest()?;
            Some((locked.file(place), sha256, format!("{base}/{asset}")))
        })
        .collect()
}

/// Opens `path` non-blockingly for reading and checks that it is a regular
/// file, so a FIFO or directory fails instead of blocking or misreading.
fn open_regular(path: &Path) -> io::Result<fs::File> {
    // Nonblocking, so that a FIFO fails the check instead of waiting.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(|error| paths::with_path(path, error))?;
    paths::regular(opened, path)
}

/// Checks that `path` is a file with the digest `sha256`, which is `what`'s.
fn check_file(path: &Path, sha256: &str, what: &str) -> io::Result<()> {
    let shown = path.display();
    let failed = |error: io::Error| io::Error::new(error.kind(), format!("{shown}: {error}"));
    let mut file = open_regular(path)?;
    let mut hash = Sha256Context::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(failed)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    let actual = ::store::hex(hash.finish());
    if actual != sha256 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{shown} has digest {actual}, not the {sha256} of {what}"),
        ));
    }
    Ok(())
}

/// The exact version that the publisher of the harness that `agent` names
/// publishes for it, at `origins`, and what it lists of each file, for a guest
/// of each architecture. A file that it lists with no digest is
/// [`Recorded::Unrecorded`], and so is each file after it, because there the
/// lockfile's line ends. Only a version that it doesn't have gives a
/// `NotFound` error.
fn resolve(agent: &Agent, client: &Client, origins: &Origins) -> io::Result<Locked> {
    let (harness, asked) = (agent.harness, &*agent.version);
    check_version(asked)?;
    let github = |tag, api| github_release(harness, tag, asked, client, api);
    let release = match harness {
        Harness::Claude => claude_release(asked, client, origins.claude),
        Harness::Codex => github(CODEX_TAG, origins.codex_api),
        Harness::Antigravity => github("", origins.antigravity_api),
        Harness::OpenCode => github(OPENCODE_TAG, origins.opencode_api),
    };
    let (version, listed) = release.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("resolving `AGENT {}:{asked}`: {error}", harness.name()),
        )
    })?;
    Ok(Locked {
        harness,
        version,
        files: PerArch::new(|arch| {
            let mut ended = false;
            Files::new(|place| {
                let file = (assets(harness, arch).get(place))
                    .map_or(Recorded::Unpublished, |asset| listed(asset));
                ended |= file == Recorded::Unrecorded;
                if ended { Recorded::Unrecorded } else { file }
            })
        }),
    })
}

/// An exact version, and what its publisher lists of the file that
/// [`assets`] names.
type Release = (String, Box<dyn Fn(&str) -> Recorded>);

/// What `entry`, a publisher's entry for a file, says of its digest, which is
/// after `prefix` in its `key`.
fn listed(entry: Option<&Value>, key: &str, prefix: &str) -> Recorded {
    let Some(entry) = entry else {
        return Recorded::Unpublished;
    };
    (entry.get(key).and_then(Value::as_str))
        .and_then(|digest| digest.strip_prefix(prefix))
        .filter(|digest| is_digest(digest))
        .map_or(Recorded::Unrecorded, |digest| {
            Recorded::Digest(digest.to_string())
        })
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// The Claude Code that `asked` names, an exact version or a channel, which
/// Anthropic publishes at `base`.
fn claude_release(asked: &str, client: &Client, base: &str) -> io::Result<Release> {
    let version = match is_exact(asked) {
        true => asked.to_string(),
        false => {
            let version = fetch::text(client, &format!("{base}/{asked}"), MAX_TEXT_BYTES)?;
            let version = version.trim();
            if !is_exact(version) || check_version(version).is_err() {
                return Err(invalid("Anthropic sent a version that isn't one"));
            }
            version.to_string()
        }
    };
    let url = format!("{base}/{version}/manifest.json");
    let platforms = platforms(&fetch::text(client, &url, MAX_TEXT_BYTES)?)
        .ok_or_else(|| invalid("Anthropic sent a manifest that lists no platforms"))?;
    let release = move |asset: &str| {
        let platform = asset.split('/').next().unwrap_or(asset);
        listed(platforms.get(platform), "checksum", "")
    };
    Ok((version, Box::new(release)))
}

/// The `platforms` of a Claude Code manifest, which names each platform's
/// file.
fn platforms(manifest: &str) -> Option<Value> {
    json::parse(manifest)?
        .get("platforms")
        .filter(|platforms| platforms.as_object().is_some())
        .cloned()
}

/// The release that GitHub's API at `api` publishes for the `harness` that
/// `asked` names, an exact version or a channel, under a tag that starts with
/// `tag_prefix`. Such a harness publishes one channel, `latest`, its newest
/// release.
fn github_release(
    harness: Harness,
    tag_prefix: &str,
    asked: &str,
    client: &Client,
    api: &str,
) -> io::Result<Release> {
    let url = match asked {
        version if is_exact(version) => format!("{api}/releases/tags/{tag_prefix}{version}"),
        "latest" => format!("{api}/releases/latest"),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} publishes no channel but `latest`",
                    crate::adapter::name(harness)
                ),
            ));
        }
    };
    let release = json::parse(&fetch::text(client, &url, MAX_RELEASE_BYTES)?)
        .ok_or_else(|| invalid("GitHub sent a release that isn't JSON"))?;
    let version = (release.get("tag_name").and_then(Value::as_str))
        .and_then(|tag| tag.strip_prefix(tag_prefix))
        .filter(|version| is_exact(version) && check_version(version).is_ok())
        .filter(|version| !is_exact(asked) || *version == asked)
        .ok_or_else(|| invalid("GitHub sent a release that isn't the one asked for"))?
        .to_string();
    let assets = (release.get("assets").and_then(Value::as_array))
        .ok_or_else(|| invalid("GitHub sent a release that lists no assets"))?
        .to_vec();
    let release = move |name: &str| {
        let named = |asset: &&Value| asset.get("name").and_then(Value::as_str) == Some(name);
        listed(assets.iter().find(named), "digest", "sha256:")
    };
    Ok((version, Box::new(release)))
}

/// Whether a version is exact. One that starts with a digit is, and any
/// other names a channel.
pub fn is_exact(version: &str) -> bool {
    version.starts_with(|c: char| c.is_ascii_digit())
}

/// Checks that a version or a channel can go in a URL's path as one segment.
fn check_version(version: &str) -> io::Result<()> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._+-".contains(&b);
    if version.is_empty() || version.starts_with('.') || !version.bytes().all(allowed) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{version}` isn't a version or a channel"),
        ));
    }
    Ok(())
}

/// Replaces the file at `path` with `text`. The file appears complete, or
/// not at all, and a symlink at `path` is replaced, not followed.
pub fn write(path: &Path, text: &str) -> io::Result<()> {
    store::replace(path, 0o666, |file| file.write_all(text.as_bytes()))
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))
}

impl Locked {
    /// Whether this is a resolution of what `AGENT` names that a build on this
    /// host can install: [`Locked::pins`] it, and [`Locked::lacks`] nothing.
    pub fn resolves(&self, agent: &Agent) -> bool {
        self.pins(agent) && self.lacks(Arch::HOST).is_none()
    }

    /// Whether this locks the harness that `AGENT` names, and the same version
    /// unless `AGENT` names a channel. A version that starts with a digit is
    /// exact, and any other is a channel.
    fn pins(&self, agent: &Agent) -> bool {
        self.harness == agent.harness
            && (!is_exact(&agent.version) || agent.version == self.version)
    }

    /// What this records for a guest on this host.
    pub fn own(&self) -> &Files {
        self.files.get(Arch::HOST)
    }

    /// The place in [`Files::all`] of the first file that a guest of `arch`
    /// needs and this has no digest for. It doesn't need a file that the
    /// release publishes for neither architecture.
    fn lacks(&self, arch: Arch) -> Option<usize> {
        let (own, other) = (
            self.files.get(arch).all(),
            self.files.get(arch.other()).all(),
        );
        own.iter()
            .zip(other)
            .enumerate()
            .position(|(place, (own, other))| match own {
                Recorded::Digest(_) => false,
                Recorded::Unpublished => place == 0 || other.digest().is_some(),
                Recorded::Unrecorded => true,
            })
    }

    /// This lock, with what it doesn't record of a file, for a guest of either
    /// architecture, as the publisher at `origins` lists it for the version it
    /// locks. A lock that lacks nothing resolves nothing again. The guest of
    /// `origins` needs only its own files, so when this lacks none of them, a
    /// publisher that can't be asked changes nothing, and one that no longer
    /// has the version has no other file.
    fn completed(&self, client: &Client, origins: &Origins) -> io::Result<Locked> {
        let other = origins.arch.other();
        let lacks = self.lacks(origins.arch);
        if lacks.is_none() && self.files.get(other).answered() {
            return Ok(self.clone());
        }
        let agent = Agent {
            harness: self.harness,
            version: self.version.clone(),
        };
        let completed =
            resolve(&agent, client, origins).and_then(|published| self.filled(&published));
        match (lacks, completed) {
            (_, Ok(completed)) => Ok(completed),
            (Some(place), Err(error)) => Err(io::Error::new(
                error.kind(),
                format!(
                    "Agentfile.lock doesn't record {} for {}, so `ap` resolves it again: {error}",
                    self.file(place),
                    origins.arch.name()
                ),
            )),
            (None, Err(error)) => {
                let mut kept = self.clone();
                if error.kind() == io::ErrorKind::NotFound {
                    let recorded = self.files.get(other).all();
                    *kept.files.get_mut(other) = Files::new(|place| match recorded[place] {
                        Recorded::Unrecorded => Recorded::Unpublished,
                        recorded => recorded.clone(),
                    });
                }
                Ok(kept)
            }
        }
    }

    /// This lock, with each digest it lacks from `published`, the same version
    /// as its publisher lists it now. A file that this records and the
    /// publisher gives another digest, or none, is an error.
    fn filled(&self, published: &Locked) -> io::Result<Locked> {
        for arch in Arch::ALL {
            let recorded = self.files.get(arch).all();
            let other = self.files.get(arch.other()).all();
            let given = published.files.get(arch).all();
            for (place, what) in ["file", "code-mode host", "bubblewrap"].iter().enumerate() {
                let open = match recorded[place] {
                    Recorded::Digest(_) => false,
                    // The publisher can add a file that it had for only one.
                    Recorded::Unpublished => other[place].digest().is_some(),
                    Recorded::Unrecorded => true,
                };
                if !open && recorded[place] != given[place] {
                    let publisher = match self.harness {
                        Harness::Claude => "Anthropic",
                        Harness::Codex | Harness::Antigravity | Harness::OpenCode => "GitHub",
                    };
                    return Err(invalid(&format!(
                        "{publisher} gives its {what} the digest {}, not the {} that the lock \
                         locks for {}",
                        given[place],
                        recorded[place],
                        arch.name()
                    )));
                }
            }
        }
        Ok(published.clone())
    }

    /// How an error names the file at `place` in [`Files::all`].
    fn file(&self, place: usize) -> String {
        let what = ["", "the code-mode host of ", "bubblewrap of "][place];
        format!("{what}`{}`", self.label())
    }

    /// The `AGENT` line this resolves to, such as `AGENT claude:2.1.3`.
    pub fn label(&self) -> String {
        format!("AGENT {}:{}", self.harness.name(), self.version)
    }
}

/// The version in a [`Locked::label`] for `harness`, or `None` if `label`
/// isn't one.
pub fn labeled_version(label: &str, harness: Harness) -> Option<&str> {
    label
        .strip_prefix("AGENT ")?
        .strip_prefix(harness.name())?
        .strip_prefix(':')
}

/// The download cache for these values of `XDG_CACHE_HOME` and `HOME`, or
/// `None` if neither gives an absolute path. The XDG spec treats an empty or
/// relative `XDG_CACHE_HOME` as unset.
pub fn cache(xdg_cache_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    fn absolute(value: Option<&OsStr>) -> Option<&Path> {
        value.map(Path::new).filter(|path| path.is_absolute())
    }
    match absolute(xdg_cache_home) {
        Some(cache) => Some(cache.join("ap")),
        None => Some(absolute(home)?.join(".cache/ap")),
    }
}

/// Removes what killed builds left unfinished in the download cache `cache`,
/// and nothing that a live one is fetching. What it can't remove stays, for a
/// later build.
pub fn clean(cache: &Path) {
    let _ = ::store::remove_unfinished(cache);
    crate::source::clean(cache);
}

/// Whether `text` is a positive base-10 integer with no leading zero.
fn is_positive_integer(text: &str) -> bool {
    let mut bytes = text.bytes();
    matches!(bytes.next(), Some(b'1'..=b'9')) && bytes.all(|b| b.is_ascii_digit())
}

/// Whether `text` is a SHA-1 commit in lowercase hex, as the lock writes it.
fn is_commit(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Manifests that a scan for strings reads wrongly: one escapes the
    /// platform's key, and one puts an object before the checksum.
    #[test]
    fn checksum_reads_the_manifest_as_json() {
        let digest = "2".repeat(64);
        let escaped =
            format!(r#"{{ "platforms": {{ "linux\u002dx64": {{ "checksum": "{digest}" }} }} }}"#);
        let nested = format!(
            r#"{{
  "platforms": {{
    "linux-x64": {{
      "signature": {{ "kind": "none" }},
      "checksum": "{digest}"
    }}
  }}
}}"#
        );
        for manifest in [escaped, nested] {
            let platforms = platforms(&manifest).unwrap();
            assert_eq!(
                listed(platforms.get("linux-x64"), "checksum", ""),
                Recorded::Digest(digest.clone()),
                "{manifest}"
            );
        }
    }

    pub(crate) struct Scratch(pub(crate) PathBuf);

    impl Scratch {
        pub(crate) fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("ap-lock-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir.canonicalize().unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn model_line_reads_writes_and_round_trips() {
        let sha = format!("x86_64 {0} arm64 {0}", "a".repeat(64));
        let max_resolved = "m".repeat(MAX_MODEL_BYTES);
        for (input, expected_name, expected_resolved, canonical_model) in [
            (
                "MODEL opus claude-opus-5-5\n",
                Some("opus"),
                "claude-opus-5-5",
                "MODEL opus claude-opus-5-5\n",
            ),
            ("model - gpt-5.5\n", None, "gpt-5.5", "MODEL - gpt-5.5\n"),
            (
                "MODEL \"my model\" \"weird\\\"name\\\\\\\\x\"\n",
                Some("my model"),
                "weird\"name\\x",
                "MODEL \"my model\" \"weird\\\"name\\\\\\\\x\"\n",
            ),
            (
                &format!("MODEL fast {max_resolved}\n"),
                Some("fast"),
                max_resolved.as_str(),
                &format!("MODEL fast {max_resolved}\n"),
            ),
        ] {
            let full = format!("{input}HARNESS claude 2.1.3 {sha}\n");
            let lock = Lock::read(&full).unwrap_or_else(|e| panic!("{input:?}: {e:?}"));
            assert_eq!(
                lock.model,
                Some(Model {
                    name: expected_name.map(str::to_string),
                    resolved: expected_resolved.to_string(),
                }),
                "{input:?}"
            );
            let printed = lock.text();
            assert_eq!(
                printed,
                format!("LOCK 1\nHARNESS claude 2.1.3 {sha}\n{canonical_model}"),
                "{input:?}"
            );
            assert_eq!(
                Lock::read_with_format(&printed).unwrap(),
                (lock, Format::V1),
                "{input:?}"
            );
        }
    }

    #[test]
    fn is_valid_model_enforces_printable_ascii_without_space_and_length() {
        assert!(is_valid_model("a"));
        assert!(is_valid_model("!~"));
        assert!(is_valid_model("claude-opus-5-5"));
        assert!(is_valid_model("anthropic/claude-haiku-5-5"));
        assert!(is_valid_model(&"x".repeat(MAX_MODEL_BYTES)));

        assert!(!is_valid_model(""));
        assert!(!is_valid_model(&"x".repeat(MAX_MODEL_BYTES + 1)));
        assert!(!is_valid_model("claude opus"));
        assert!(!is_valid_model("claude\topus"));
        assert!(!is_valid_model("claude\nopus"));
        assert!(!is_valid_model("claude\ropus"));
        assert!(!is_valid_model("\x1f"));
        assert!(!is_valid_model("\x7f"));
        assert!(!is_valid_model("café"));
        assert!(!is_valid_model("\u{202e}opus"));
    }

    #[test]
    fn model_line_refuses_duplicates_and_malformed_lines() {
        let too_long = "a".repeat(MAX_MODEL_BYTES + 1);
        for bad in [
            "MODEL\n".to_string(),
            "MODEL opus\n".to_string(),
            "MODEL opus claude-opus-5-5 extra\n".to_string(),
            "MODEL \"\" claude-opus-5-5\n".to_string(),
            "MODEL opus \"\"\n".to_string(),
            "MODEL opus \"claude opus\"\n".to_string(),
            "MODEL opus \\u{9}\n".to_string(),
            "MODEL opus \\u{a}\n".to_string(),
            "MODEL opus \\u{7f}\n".to_string(),
            "MODEL opus café\n".to_string(),
            "MODEL \"unterminated claude-opus-5-5\n".to_string(),
            format!("MODEL opus {too_long}\n"),
        ] {
            let error = Lock::read(&bad).unwrap_err();
            assert_eq!(error.line, 1, "{bad:?}: {error:?}");
        }

        for duplicate in [
            "MODEL opus claude-opus-5-5\nMODEL opus claude-opus-5-5\n",
            "MODEL - gpt-5.5\nmodel sonnet claude-sonnet-5-5\n",
        ] {
            let error = Lock::read(duplicate).unwrap_err();
            assert_eq!(error.line, 2, "{duplicate:?}: {error:?}");
            assert_eq!(error.message, "a second `MODEL`");
        }
    }

    #[test]
    fn retain_model_keeps_matching_and_drops_mismatched_lines() {
        let sha = "b".repeat(64);
        let with_claude = |model_line: &str| {
            Lock::read(&format!("HARNESS claude 2.1.3 {sha}\n{model_line}\n")).unwrap()
        };

        // Matching harness and name (named or `-`): kept.
        let mut lock = with_claude("MODEL opus claude-opus-5-5");
        assert!(!lock.retain_model(Harness::Claude, Some("opus")));
        assert!(lock.model.is_some());

        let mut lock = with_claude("MODEL - claude-opus-5-5");
        assert!(!lock.retain_model(Harness::Claude, None));
        assert!(lock.model.is_some());

        // No MODEL line at all: nothing dropped.
        let mut lock = Lock::read(&format!("HARNESS claude 2.1.3 {sha}\n")).unwrap();
        assert!(!lock.retain_model(Harness::Claude, Some("opus")));
        assert!(lock.model.is_none());

        // Changed name, added/removed MODEL, wrong harness, or missing HARNESS: dropped.
        let mut lock = with_claude("MODEL opus claude-opus-5-5");
        assert!(lock.retain_model(Harness::Claude, Some("sonnet")));
        assert!(lock.model.is_none());

        let mut lock = with_claude("MODEL opus claude-opus-5-5");
        assert!(lock.retain_model(Harness::Claude, None));
        assert!(lock.model.is_none());

        let mut lock = with_claude("MODEL - claude-opus-5-5");
        assert!(lock.retain_model(Harness::Claude, Some("opus")));
        assert!(lock.model.is_none());

        let mut lock = with_claude("MODEL opus claude-opus-5-5");
        assert!(lock.retain_model(Harness::Codex, Some("opus")));
        assert!(lock.model.is_none());

        let mut lock = Lock::read("MODEL opus claude-opus-5-5\n").unwrap();
        assert!(lock.retain_model(Harness::Claude, Some("opus")));
        assert!(lock.model.is_none());
    }

    #[test]
    fn forget_drops_model_for_exact_and_channel_versions() {
        let sha = "c".repeat(64);
        for version in ["2.1.3", "latest"] {
            let mut lock = Lock::read(&format!(
                "HARNESS claude 2.1.3 {sha}\nMODEL opus claude-opus-5-5\n"
            ))
            .unwrap();
            lock.forget(&Agent {
                harness: Harness::Claude,
                version: version.to_string(),
            });
            assert!(lock.model.is_none(), "{version}");
            assert_eq!(lock.harness.is_some(), version == "2.1.3", "{version}");
        }
    }

    /// Records a model as an agent that was built from `path`'s directory.
    fn record_model(
        path: &Path,
        harness: Harness,
        configured: Option<&str>,
        reported: &str,
    ) -> io::Result<ModelRecord> {
        let id = paths::directory_id(&fs::File::open(path.parent().unwrap()).unwrap()).unwrap();
        super::record_model(path, Some(&id), harness, configured, reported)
    }

    #[test]
    fn record_model_validates_compares_and_updates_atomically() {
        use std::os::unix::fs::{MetadataExt, symlink};

        let scratch = Scratch::new("record-model");
        let path = scratch.0.join("Agentfile.lock");
        let sha = format!("x86_64 {0} arm64 {0}", "d".repeat(64));
        let os_sha = format!("x86_64 {0} arm64 {0}", "e".repeat(64));
        let commit = "1".repeat(40);
        let base = format!(
            "LOCK 1\n\
             HARNESS claude 2.1.3 {sha}\n\
             OS minimal 13-ap.2 {os_sha}\n\
             SOURCE https://github.com/torvalds/linux v6.12 refs/tags/v6.12 {commit}\n"
        );

        // Missing lockfile writes nothing.
        assert_eq!(
            record_model(&path, Harness::Claude, Some("opus"), "claude-opus-5-5").unwrap(),
            ModelRecord::Missing
        );
        assert!(!path.exists());

        // Invalid reported model and invalid configured name are refused.
        fs::write(&path, &base).unwrap();
        for bad in ["", "bad model", "bad\nmodel", "café", &"x".repeat(257)] {
            let err = record_model(&path, Harness::Claude, Some("opus"), bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        for bad_cfg in ["", "-"] {
            let err =
                record_model(&path, Harness::Claude, Some(bad_cfg), "claude-opus-5-5").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad_cfg:?}");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), base);

        // Wrong harness in lockfile leaves file untouched.
        assert_eq!(
            record_model(&path, Harness::Codex, Some("opus"), "gpt-5.5").unwrap(),
            ModelRecord::Unmatched
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), base);

        // An agent's record from before builds recorded the directory.
        let error = super::record_model(&path, None, Harness::Claude, Some("opus"), "x");
        let error = error.unwrap_err().to_string();
        assert!(error.contains("build the agent again"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), base);

        // First session records MODEL line atomically, leaving no temp file.
        assert_eq!(
            record_model(&path, Harness::Claude, Some("opus"), "claude-opus-5-5").unwrap(),
            ModelRecord::Recorded
        );
        let expected = format!("{base}MODEL opus claude-opus-5-5\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        let entries: Vec<_> = fs::read_dir(&scratch.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["Agentfile.lock"]);

        // Same model leaves the file untouched (same inode).
        let inode = fs::symlink_metadata(&path).unwrap().ino();
        assert_eq!(
            record_model(&path, Harness::Claude, Some("opus"), "claude-opus-5-5").unwrap(),
            ModelRecord::Unchanged
        );
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), inode);

        // Different model reports Differs and leaves the file untouched.
        assert_eq!(
            record_model(&path, Harness::Claude, Some("opus"), "claude-opus-5-6").unwrap(),
            ModelRecord::Differs {
                locked: "claude-opus-5-5".to_string(),
            }
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), inode);

        // Mismatched configured name returns Unmatched without modifying.
        assert_eq!(
            record_model(&path, Harness::Claude, Some("sonnet"), "claude-sonnet-5-5").unwrap(),
            ModelRecord::Unmatched
        );
        assert_eq!(
            record_model(&path, Harness::Claude, None, "claude-opus-5-5").unwrap(),
            ModelRecord::Unmatched
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);

        // Legacy headerless lockfile converts to `LOCK 1` when `record_model` writes.
        let legacy_path = scratch.0.join("legacy.lock");
        let legacy_body = base.strip_prefix("LOCK 1\n").unwrap();
        fs::write(&legacy_path, legacy_body).unwrap();
        assert_eq!(
            record_model(
                &legacy_path,
                Harness::Claude,
                Some("opus"),
                "claude-opus-5-5"
            )
            .unwrap(),
            ModelRecord::Recorded
        );
        assert_eq!(
            fs::read_to_string(&legacy_path).unwrap(),
            format!("LOCK 1\n{legacy_body}MODEL opus claude-opus-5-5\n")
        );

        // Recording for no MODEL writes `-`, and replaces a symlink without touching its target.
        let target = scratch.0.join("target.lock");
        fs::write(&target, &base).unwrap();
        let linked = scratch.0.join("linked.lock");
        symlink(&target, &linked).unwrap();
        assert_eq!(
            record_model(&linked, Harness::Claude, None, "claude-opus-5-5").unwrap(),
            ModelRecord::Recorded
        );
        assert!(
            !fs::symlink_metadata(&linked)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&linked).unwrap(),
            format!("{base}MODEL - claude-opus-5-5\n")
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), base);

        // Malformed lockfile escapes control/bidi characters, and a directory
        // or FIFO returns InvalidData without blocking.
        let bad_lock = scratch.0.join("bad.lock");
        fs::write(&bad_lock, "NOPE\x1b[8m\u{202e} x\n").unwrap();
        let error =
            record_model(&bad_lock, Harness::Claude, Some("opus"), "claude-opus-5-5").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let message = error.to_string();
        assert!(
            !message.contains('\x1b') && !message.contains('\u{202e}'),
            "{message:?}"
        );
        assert!(
            message.contains("\\u{1b}") && message.contains("\\u{202e}"),
            "{message:?}"
        );
        assert_eq!(
            record_model(&scratch.0, Harness::Claude, Some("opus"), "claude-opus-5-5")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let fifo = scratch.0.join("fifo.lock");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            record_model(&fifo, Harness::Claude, Some("opus"), "claude-opus-5-5")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    /// Whether this process has only 512 MiB of address space. Otherwise it
    /// runs the test named `test` again in a process that has, and checks that
    /// it passes there, so the caller has nothing left to do.
    #[cfg(target_os = "linux")]
    pub(crate) fn has_little_memory(test: &str) -> bool {
        const INSIDE: &str = "AP_TEST_HAS_LITTLE_MEMORY";
        if std::env::var_os(INSIDE).is_some() {
            return true;
        }
        let output = std::process::Command::new("sh")
            .args(["-c", "ulimit -v 524288 && exec \"$@\"", "sh"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", test])
            .env(INSIDE, "1")
            .output()
            .unwrap();
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(output.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
        false
    }

    /// A session reads a lockfile that is a sparse GiB long while it has
    /// 512 MiB of address space.
    // spec(MODEL): It refuses a lockfile over 4 MiB, as a build does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_session_refuses_a_lockfile_past_the_limit() {
        const MOST: usize = 4 << 20;
        if !has_little_memory("lock::tests::a_session_refuses_a_lockfile_past_the_limit") {
            return;
        }
        let scratch = Scratch::new("record-model-limit");
        let path = scratch.0.join("Agentfile.lock");
        let record = || record_model(&path, Harness::Claude, None, "claude-opus-5-5");
        let mut text = format!("LOCK 1\nHARNESS claude 2.1.3 x86_64 {}\n", "d".repeat(64));
        text.push_str(&"\n".repeat(MOST - text.len()));

        fs::write(&path, &text).unwrap();
        assert_eq!(record().unwrap(), ModelRecord::Recorded);

        for len in [1 << 30, MOST as u64 + 1] {
            fs::write(&path, &text).unwrap();
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(len).unwrap();
            assert_eq!(
                record().unwrap_err().to_string(),
                format!(
                    "{} is over 4 MiB, the most that a build reads",
                    path.display()
                )
            );
            assert_eq!(fs::metadata(&path).unwrap().len(), len);
        }
    }

    #[test]
    fn harness_lock_round_trips_for_every_harness() {
        let sha = "a".repeat(64);
        let digest = |letter: &str| Recorded::Digest(letter.repeat(64));
        for &harness in Harness::ALL {
            for places in [[0, 1], [0, 0], [1, 0]] {
                let files = places.map(|place| {
                    let program = [digest("a"), Recorded::Unpublished][place].clone();
                    Files::new(|place| match place {
                        0 => program.clone(),
                        _ => Recorded::Unpublished,
                    })
                });
                let [x86_64, arm64] = files;
                let lock = Lock {
                    harness: Some(Locked {
                        harness,
                        version: "1.2.3".to_string(),
                        files: PerArch { x86_64, arm64 },
                    }),
                    ..Lock::default()
                };
                let printed = lock.text();
                assert_eq!(Lock::read(&printed).unwrap(), lock, "{harness:?}");
            }
        }
        let recorded = |first: &str, second: &str, third: &str| Files {
            program: digest(first),
            code_mode_host: digest(second),
            bwrap: digest(third),
        };
        let codex = Lock {
            harness: Some(Locked {
                harness: Harness::Codex,
                version: "0.172.0".to_string(),
                files: PerArch {
                    x86_64: recorded("a", "b", "c"),
                    arm64: recorded("d", "e", "f"),
                },
            }),
            ..Lock::default()
        };
        assert_eq!(Lock::read(&codex.text()).unwrap(), codex);

        let error = Lock::read(&format!("HARNESS bogus 1.2.3 {sha}\n")).unwrap_err();
        assert_eq!(error.line, 1);
        assert_eq!(error.kind, ErrorKind::Malformed);
        assert_eq!(error.message, "`bogus` isn't a harness");
    }

    #[test]
    fn lockfile_compatibility_errors_carry_structured_kinds_and_versioned_hints() {
        let sha = "a".repeat(64);
        for (input, expected_format) in [
            ("LOCK 1\n".to_string(), Format::V1),
            (
                format!("# header comment\n\nlock 1\nHARNESS claude 2.1.3 {sha}\n"),
                Format::V1,
            ),
            (format!("HARNESS claude 2.1.3 {sha}\n"), Format::Legacy),
            (String::new(), Format::Legacy),
            ("# comments only\n".to_string(), Format::Legacy),
        ] {
            let (lock, format) = Lock::read_with_format(&input).unwrap();
            assert_eq!(format, expected_format, "{input:?}");
            let printed = lock.text();
            assert!(printed.starts_with("LOCK 1\n"), "{printed:?}");
            assert_eq!(
                Lock::read_with_format(&printed).unwrap(),
                (lock, Format::V1)
            );
        }

        for (input, expected_line, expected_kind, token, hint_tail) in [
            (
                "LOCK 2\n",
                1,
                ErrorKind::UnsupportedFormat,
                "LOCK 2",
                "later `ap` may support this lockfile format",
            ),
            (
                "# comment\n\nlock 99\n",
                3,
                ErrorKind::UnsupportedFormat,
                "LOCK 99",
                "later `ap` may support this lockfile format",
            ),
            (
                "LOCK 999999999999999999999999999999\n",
                1,
                ErrorKind::UnsupportedFormat,
                "LOCK 999999999999999999999999999999",
                "later `ap` may support this lockfile format",
            ),
            (
                "LOCK 2\nFUTURE foo bar\n",
                1,
                ErrorKind::UnsupportedFormat,
                "LOCK 2",
                "later `ap` may support this lockfile format",
            ),
            (
                "FUTURE foo bar\n",
                1,
                ErrorKind::UnknownRecord,
                "FUTURE",
                "later `ap` may support this lockfile record",
            ),
            (
                "LOCK 1\nFUTURE foo bar\n",
                2,
                ErrorKind::UnknownRecord,
                "FUTURE",
                "later `ap` may support this lockfile record",
            ),
            (
                "FUTURE \"unclosed\n",
                1,
                ErrorKind::UnknownRecord,
                "FUTURE",
                "later `ap` may support this lockfile record",
            ),
        ] {
            let error = Lock::read(input).unwrap_err();
            assert_eq!(error.line, expected_line, "{input:?}");
            assert_eq!(error.kind, expected_kind, "{input:?}");
            assert!(error.may_need_newer(), "{input:?}");
            let formatted = error.format_at("Agentfile.lock");
            assert!(formatted.contains(token), "{formatted}");
            assert!(formatted.contains(crate::VERSION), "{formatted}");
            assert!(formatted.contains(hint_tail), "{formatted}");
        }

        for (malformed, expected_line) in [
            ("LOCK\n".to_string(), 1),
            ("LOCK 0\n".to_string(), 1),
            ("LOCK 01\n".to_string(), 1),
            ("LOCK -1\n".to_string(), 1),
            ("LOCK abc\n".to_string(), 1),
            ("LOCK 1 2\n".to_string(), 1),
            ("LOCK +2\n".to_string(), 1),
            ("LOCK 1\nLOCK 1\n".to_string(), 2),
            ("LOCK 1\nLOCK 2\n".to_string(), 2),
            (format!("HARNESS claude 2.1.3 {sha}\nLOCK 1\n"), 2),
            (format!("HARNESS claude 2.1.3 {sha}\nLOCK 2\n"), 2),
            ("MODEL opus\n".to_string(), 1),
            (
                "MODEL opus claude-opus-5-5\nMODEL opus claude-opus-5-5\n".to_string(),
                2,
            ),
            ("MODEL \"unterminated\n".to_string(), 1),
        ] {
            let error = Lock::read(&malformed).unwrap_err();
            assert_eq!(error.line, expected_line, "{malformed:?}");
            assert_eq!(error.kind, ErrorKind::Malformed, "{malformed:?}");
            assert!(!error.may_need_newer(), "{malformed:?}");
            let formatted = error.format_at("Agentfile.lock");
            assert!(!formatted.contains(crate::VERSION), "{formatted}");
            assert!(!formatted.contains("later `ap` may support"), "{formatted}");
        }
    }
}
