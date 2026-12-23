//! `Agentfile.lock`, from SPEC.md's Build section, in the Agentfile's line
//! syntax and with its argument reader, as the store's records are:
//!
//! ```text
//! LOCK 1
//! HARNESS claude 2.1.3 0b1f63c4…
//! ```
//!
//! `LOCK 1` is the format header, written as the first line. Headerless
//! pre-v0.1.0 lockfiles are accepted as legacy input and converted to `LOCK 1`
//! on the next successful write.
//!
//! `HARNESS` holds the harness, its exact version, and the SHA-256 digest of
//! the file it is installed from. For Codex, it then holds the digest of the
//! file its code-mode host is installed from, and then of the file its
//! bubblewrap is installed from, each `-` for a release that publishes none.
//! A Codex line that ends before either was written before `ap` installed
//! it.
//!
//! ```text
//! OS minimal 13-ap.2 92bc91d05…
//! OS standard 13-ap.1 2f49eb187…
//! ```
//!
//! Each `OS` line holds one layer of the OS image, as [`OsLayer`] names it,
//! its version, and its SHA-256 digest, which [`Image::url`] downloads. A
//! lock holds the layers of one tier, each once. A build uses them when
//! they are the layers of the Agentfile's tier, and otherwise the layers
//! `ap` pins for it, [`pinned`].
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
//! [`settle`] resolves what `AGENT` names, downloads the harness into the
//! download cache, and writes the lockfile, from the [`ORIGINS`] each
//! harness is published at.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agentfile::{Agent, Harness, Os, print_argument, read_arguments};
use extensions::json::{self, Value};

use graviola::hashing::sha2::Sha256Context;

use crate::fetch::{self, Client, Pin};
use crate::store::Store;

/// Where Anthropic publishes Claude Code. `<base>/<channel>` holds a
/// channel's version, such as `2.1.311`, `<base>/<version>/manifest.json` the
/// SHA-256 digest of each platform's file, and
/// `<base>/<version>/<platform>/claude` the file.
pub const ANTHROPIC: &str = "https://downloads.claude.ai/claude-code-releases";

/// The platform the guest runs Claude Code on.
const PLATFORM: &str = "linux-x64";

/// Where OpenAI publishes Codex's releases in GitHub's API.
/// `<api>/releases/latest` is the newest release, and
/// `<api>/releases/tags/rust-v<version>` a version's. Each lists its assets,
/// with the SHA-256 digest of each.
pub const OPENAI_API: &str = "https://api.github.com/repos/openai/codex";

/// Where OpenAI publishes Codex's files.
/// `<base>/releases/download/rust-v<version>/<asset>` is a release's asset.
pub const OPENAI: &str = "https://github.com/openai/codex";

/// The asset the guest runs Codex from: the static Linux x86_64 binary, in
/// one zstd frame.
pub const CODEX_ASSET: &str = "codex-x86_64-unknown-linux-musl.zst";

/// The asset the guest runs Codex's code-mode host from, in one zstd frame.
/// Codex 0.171.0 runs every tool through the host, and releases publish it
/// from 0.143.0.
pub const CODEX_HOST_ASSET: &str = "codex-code-mode-host-x86_64-unknown-linux-musl.zst";

/// The asset the guest runs bubblewrap from, in one zstd frame. Codex
/// 0.171.0's sandbox runs each command in it, and releases publish it from
/// 0.129.0.
pub const CODEX_BWRAP_ASSET: &str = "bwrap-x86_64-unknown-linux-musl.zst";

/// Where Google publishes Antigravity's releases in GitHub's API.
/// `<api>/releases/latest` is the newest release, and
/// `<api>/releases/tags/<version>` a version's. Each lists its assets, with
/// the SHA-256 digest of each.
pub const ANTIGRAVITY_API: &str = "https://api.github.com/repos/google-antigravity/antigravity-cli";

/// Where Google publishes Antigravity's files.
/// `<base>/releases/download/<version>/<asset>` is a release's asset.
pub const ANTIGRAVITY: &str = "https://github.com/google-antigravity/antigravity-cli";

/// The asset the guest runs Antigravity from: the Linux x86_64 glibc
/// binary, in a gzip-compressed tar archive.
pub const ANTIGRAVITY_ASSET: &str = "agy_cli_linux_x64.tar.gz";

/// Where OpenCode's releases are in GitHub's API. `<api>/releases/latest` is
/// the newest release, and `<api>/releases/tags/v<version>` a version's. Each
/// lists its assets, with the SHA-256 digest of each.
pub const OPENCODE_API: &str = "https://api.github.com/repos/anomalyco/opencode";

/// Where OpenCode's files are.
/// `<base>/releases/download/v<version>/<asset>` is a release's asset.
pub const OPENCODE: &str = "https://github.com/anomalyco/opencode";

/// The asset the guest runs OpenCode from: the Linux x86_64 glibc binary, in
/// a gzip-compressed tar archive.
pub const OPENCODE_ASSET: &str = "opencode-linux-x64.tar.gz";

/// Where the guest's releases are published.
/// `<base>/os-<layer>-<version>/<layer>.erofs` is a version of an OS layer,
/// such as `<base>/os-minimal-13-ap.2/minimal.erofs`.
const GUEST: &str = "https://github.com/jgabor/agent-plus-guest/releases/download";

/// The prefix of a Codex release's tag, before its version.
const CODEX_TAG: &str = "rust-v";

/// The prefix of an OpenCode release's tag, before its version.
const OPENCODE_TAG: &str = "v";

/// The most a GitHub release may hold. Codex's are about 350 KiB, most of
/// it the list of assets.
const MAX_RELEASE_BYTES: u64 = 4 * 1024 * 1024;

/// Where [`settle`] resolves and downloads each harness.
pub struct Origins<'a> {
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

/// Where each harness is published.
pub const ORIGINS: Origins<'static> = Origins {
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
    /// The SHA-256 digest of the layer.
    pub sha256: String,
}

impl Image {
    /// The version of `layer` that this `ap` pins, from `guest/os/pin.toml`.
    pub fn pinned(layer: OsLayer) -> Image {
        Image {
            layer,
            version: fetch::os_version(layer.name()).to_string(),
            sha256: fetch::os(layer.name()).sha256.to_string(),
        }
    }

    /// Where the layer is published.
    pub fn url(&self) -> String {
        let name = self.layer.name();
        format!("{GUEST}/os-{name}-{}/{name}.erofs", self.version)
    }

    /// Why a build can't use this layer: it is older than
    /// [`OsLayer::oldest`]. A version that isn't `<Debian release>-ap.<n>`
    /// counts as older.
    pub fn unsupported(&self) -> Option<String> {
        let oldest = self.layer.oldest();
        (release(&self.version) < release(oldest)).then(|| {
            format!(
                "OS {} {} is older than {oldest}, the oldest image `ap` builds with. \
                 Run `ap update` to lock the image `ap` pins",
                self.layer.name(),
                self.version
            )
        })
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
    /// The SHA-256 digest of the file the harness is installed from.
    pub sha256: String,
    /// Codex's code-mode host.
    pub code_mode_host: Companion,
    /// The bubblewrap that Codex's sandbox runs commands in.
    pub bwrap: Companion,
}

/// What a lock records of a file that Codex's release publishes, which `ap`
/// installs with Codex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Companion {
    /// The SHA-256 digest of the file it is installed from.
    Digest(String),
    /// The release publishes none, or the harness isn't Codex.
    Unpublished,
    /// The lock is a Codex lock from before `ap` installed it, so it doesn't
    /// say.
    Unrecorded,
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
                    let companion = |field: Option<&String>| match field.map(String::as_str) {
                        None => Some(Companion::Unrecorded),
                        Some("-") => Some(Companion::Unpublished),
                        Some(digest) if is_digest(digest) => {
                            Some(Companion::Digest(digest.to_string()))
                        }
                        Some(_) => None,
                    };
                    let parsed = arguments.first().and_then(|name| Harness::from_name(name));
                    let companions = match arguments.as_slice() {
                        [_, _, _] if parsed != Some(Harness::Codex) => {
                            Some((Companion::Unpublished, Companion::Unpublished))
                        }
                        [_, _, _, rest @ ..]
                            if parsed == Some(Harness::Codex) && rest.len() <= 2 =>
                        {
                            companion(rest.first()).zip(companion(rest.get(1)))
                        }
                        _ => None,
                    };
                    match (arguments.as_slice(), companions) {
                        ([harness, version, sha256, ..], Some((code_mode_host, bwrap)))
                            if check_version(version).is_ok() && is_digest(sha256) =>
                        {
                            let harness = parsed
                                .ok_or_else(|| fail(format!("`{harness}` isn't a harness")))?;
                            lock.harness = Some(Locked {
                                harness,
                                version: version.clone(),
                                sha256: sha256.clone(),
                                code_mode_host,
                                bwrap,
                            });
                        }
                        _ => {
                            return Err(fail(
                                "`HARNESS` takes a harness, a version, and a SHA-256 digest, \
                                 and for Codex then the digests of its code-mode host and its \
                                 bubblewrap, each or `-`"
                                    .to_string(),
                            ));
                        }
                    }
                }
                "OS" => {
                    let layer = arguments.first().and_then(|name| {
                        OsLayer::ALL.into_iter().find(|layer| layer.name() == name)
                    });
                    let image = match (layer, arguments.as_slice()) {
                        (Some(layer), [_, version, sha256])
                            if check_version(version).is_ok() && is_digest(sha256) =>
                        {
                            Image {
                                layer,
                                version: version.clone(),
                                sha256: sha256.clone(),
                            }
                        }
                        _ => {
                            return Err(fail(format!(
                                "`OS` takes a layer, `{}`, `{}`, `{}`, or `{}`, a version, and a SHA-256 digest",
                                OsLayer::Minimal.name(),
                                OsLayer::Standard.name(),
                                OsLayer::Desktop.name(),
                                OsLayer::Compositor.name(),
                            )));
                        }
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
    /// lock records, when they are that image's layers, or else the ones
    /// `ap` pins for it.
    pub fn image(&self, os: Os) -> Vec<Image> {
        let locked: Vec<OsLayer> = self.os.iter().map(|image| image.layer).collect();
        match locked == OsLayer::of(os) {
            true => self.os.clone(),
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

    /// Replaces the lockfile at `path` with this lock.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        write(path, &self.text())
    }

    /// The text of the lockfile.
    pub fn text(&self) -> String {
        let mut text = format!("LOCK {FORMAT_VERSION}\n");
        text.push_str(&self.harness_text());
        for image in &self.os {
            text.push_str(&format!(
                "OS {} {} {}\n",
                image.layer.name(),
                image.version,
                image.sha256
            ));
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
        match &self.harness {
            Some(locked) => {
                // A field that a lock doesn't record ends the line.
                let companions: String = match locked.harness {
                    Harness::Claude | Harness::Antigravity | Harness::OpenCode => String::new(),
                    Harness::Codex => [&locked.code_mode_host, &locked.bwrap]
                        .into_iter()
                        .map_while(|companion| match companion {
                            Companion::Digest(digest) => Some(format!(" {digest}")),
                            Companion::Unpublished => Some(" -".to_string()),
                            Companion::Unrecorded => None,
                        })
                        .collect(),
                };
                format!(
                    "HARNESS {} {} {}{companions}\n",
                    locked.harness.name(),
                    locked.version,
                    locked.sha256
                )
            }
            None => String::new(),
        }
    }
}

/// Settles the harness that `agent` names, and returns whether `lock`
/// changed. A lock that resolves `agent` is kept. A Codex lock that would,
/// but doesn't record the code-mode host or bubblewrap, resolves the version
/// it locks again, and a digest for Codex's file, or for a code-mode host the
/// lock records, that isn't the lock's is an error. Any other resolves again:
/// a channel resolves to the exact version the harness's publisher
/// publishes for it, and the lock gets that version and the digest the
/// publisher publishes for its file, and for Codex's code-mode host and
/// bubblewrap. Each
/// file is downloaded from `origins` into `cache`, unless `cache` holds it or
/// `stored` says the store has the harness layer. A file whose digest
/// isn't the lock's is an error, and isn't stored. A changed lock checks a
/// file the cache already holds, and only then replaces the lockfile `path`.
pub fn settle(
    path: &Path,
    lock: &mut Lock,
    agent: &Agent,
    client: &Client,
    origins: &Origins,
    cache: &Path,
    stored: impl Fn(&Locked) -> bool,
) -> io::Result<bool> {
    let locked = match &lock.harness {
        Some(locked) if locked.resolves(agent) => locked.clone(),
        Some(locked) if locked.pins(agent) => {
            let missing = match locked.code_mode_host {
                Companion::Unrecorded => "the code-mode host",
                _ => "bubblewrap",
            };
            let again = |error: io::Error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "Agentfile.lock doesn't record {missing} of `{}`, \
                         so `ap` resolves it again: {error}",
                        locked.label()
                    ),
                )
            };
            let resolved =
                resolve_codex(&locked.version, client, origins.codex_api).map_err(again)?;
            let changed = |what: &str, given: &str, locked: &str| {
                again(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "GitHub gives {what} the digest {given}, not the {locked} that the lock locks"
                    ),
                ))
            };
            if resolved.sha256 != locked.sha256 {
                return Err(changed("its file", &resolved.sha256, &locked.sha256));
            }
            let shown = |companion: &Companion| match companion {
                Companion::Digest(digest) => digest.clone(),
                _ => "-".to_string(),
            };
            if locked.code_mode_host != Companion::Unrecorded
                && resolved.code_mode_host != locked.code_mode_host
            {
                return Err(changed(
                    "its code-mode host",
                    &shown(&resolved.code_mode_host),
                    &shown(&locked.code_mode_host),
                ));
            }
            resolved
        }
        _ => match agent.harness {
            Harness::Claude => resolve(agent, client, origins.claude)?,
            Harness::Codex => resolve_codex(&agent.version, client, origins.codex_api)?,
            Harness::Antigravity => resolve_one_asset(
                agent,
                "Antigravity",
                ("", ANTIGRAVITY_ASSET),
                client,
                origins.antigravity_api,
            )?,
            Harness::OpenCode => resolve_one_asset(
                agent,
                "OpenCode",
                (OPENCODE_TAG, OPENCODE_ASSET),
                client,
                origins.opencode_api,
            )?,
        },
    };
    let store = Store::flat(cache);
    let changed = lock.harness.as_ref() != Some(&locked);
    let stored = stored(&locked);
    for (what, sha256, url) in files(&locked, origins) {
        let file = store.path(sha256)?;
        // The build checks that whatever is at the path is the locked file,
        // but only after a changed lock is written.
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
    if !changed {
        return Ok(false);
    }
    if lock.harness.as_ref().map(|earlier| earlier.harness) != Some(locked.harness) {
        lock.model = None;
    }
    lock.harness = Some(locked);
    write(path, &lock.text())?;
    Ok(true)
}

/// Records or compares the model `reported` by a session's harness against
/// the lockfile at `path`, for an agent built with `harness` and `configured`
/// (`None` when the Agentfile has no `MODEL`).
///
/// Refuses a `reported` model that fails [`is_valid_model`], or a `configured`
/// name that is empty or `-`. Reads `path` non-blockingly as a regular file,
/// and writes any new `MODEL` line atomically without following a symlink at
/// `path`.
pub fn record_model(
    path: &Path,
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
    let mut file = match open_regular(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ModelRecord::Missing),
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(failed)?;
    let mut lock = Lock::read(&text)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.format_at(shown)))?;
    if lock.harness.as_ref().map(|locked| locked.harness) != Some(harness) {
        return Ok(ModelRecord::Unmatched);
    }
    match &lock.model {
        None => {
            lock.model = Some(Model {
                name: configured.map(str::to_string),
                resolved: reported.to_string(),
            });
            lock.write(path)?;
            Ok(ModelRecord::Recorded)
        }
        Some(existing) if existing.name.as_deref() != configured => Ok(ModelRecord::Unmatched),
        Some(existing) if existing.resolved == reported => Ok(ModelRecord::Unchanged),
        Some(existing) => Ok(ModelRecord::Differs {
            locked: existing.resolved.clone(),
        }),
    }
}

/// The files `locked` is installed from: what each is, its digest, and the
/// URL `origins` publishes it at.
fn files<'a>(locked: &'a Locked, origins: &Origins) -> Vec<(String, &'a str, String)> {
    let version = &locked.version;
    let label = locked.label();
    // A release on GitHub, whose tag is `tag` and then its version.
    let release = |base: &str, tag: &str, asset: &str| {
        format!("{base}/releases/download/{tag}{version}/{asset}")
    };
    match locked.harness {
        Harness::Claude => vec![(
            format!("`{label}`"),
            &locked.sha256,
            format!("{}/{version}/{PLATFORM}/claude", origins.claude),
        )],
        Harness::Codex => {
            let url = |asset: &str| release(origins.codex, CODEX_TAG, asset);
            let mut files = vec![(format!("`{label}`"), &*locked.sha256, url(CODEX_ASSET))];
            if let Companion::Digest(host) = &locked.code_mode_host {
                files.push((
                    format!("the code-mode host of `{label}`"),
                    host,
                    url(CODEX_HOST_ASSET),
                ));
            }
            if let Companion::Digest(bwrap) = &locked.bwrap {
                files.push((
                    format!("bubblewrap of `{label}`"),
                    bwrap,
                    url(CODEX_BWRAP_ASSET),
                ));
            }
            files
        }
        Harness::Antigravity => vec![(
            format!("`{label}`"),
            &locked.sha256,
            release(origins.antigravity, "", ANTIGRAVITY_ASSET),
        )],
        Harness::OpenCode => vec![(
            format!("`{label}`"),
            &locked.sha256,
            release(origins.opencode, OPENCODE_TAG, OPENCODE_ASSET),
        )],
    }
}

/// Opens `path` non-blockingly for reading and checks that it is a regular
/// file, so a FIFO or directory fails instead of blocking or misreading.
fn open_regular(path: &Path) -> io::Result<fs::File> {
    let shown = path.display();
    let failed = |error: io::Error| io::Error::new(error.kind(), format!("{shown}: {error}"));
    // Nonblocking, so that a FIFO fails the check instead of waiting.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(failed)?;
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{shown} isn't a file"),
        ));
    }
    Ok(file)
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

/// The exact version and digest that Anthropic publishes for what `agent`
/// names.
fn resolve(agent: &Agent, client: &Client, base: &str) -> io::Result<Locked> {
    let failed = |error: io::Error| {
        io::Error::new(
            error.kind(),
            format!("resolving `AGENT claude:{}`: {error}", agent.version),
        )
    };
    check_version(&agent.version)?;
    let version = match is_exact(&agent.version) {
        true => agent.version.clone(),
        false => {
            let url = format!("{base}/{}", agent.version);
            let version = fetch::text(client, &url, MAX_TEXT_BYTES).map_err(failed)?;
            let version = version.trim();
            if !is_exact(version) || check_version(version).is_err() {
                return Err(failed(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Anthropic sent a version that isn't one".to_string(),
                )));
            }
            version.to_string()
        }
    };
    let url = format!("{base}/{version}/manifest.json");
    let manifest = fetch::text(client, &url, MAX_TEXT_BYTES).map_err(failed)?;
    let sha256 = checksum(&manifest, PLATFORM).ok_or_else(|| {
        failed(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the manifest of Claude Code {version} has no digest for {PLATFORM}"),
        ))
    })?;
    Ok(Locked {
        harness: Harness::Claude,
        version,
        sha256,
        code_mode_host: Companion::Unpublished,
        bwrap: Companion::Unpublished,
    })
}

/// The exact version and digests that GitHub's API at `api` publishes for
/// the Codex that `asked` names, an exact version or a channel. Codex publishes
/// one channel, `latest`, its newest release.
fn resolve_codex(asked: &str, client: &Client, api: &str) -> io::Result<Locked> {
    let release = resolve_github_release(Harness::Codex, "Codex", CODEX_TAG, asked, client, api)?;
    let sha256 = release.digest(CODEX_ASSET)?;
    let companion = |name: &str| match release.asset(name) {
        Some(_) => release.digest(name).map(Companion::Digest),
        None => Ok(Companion::Unpublished),
    };
    let (code_mode_host, bwrap) = (companion(CODEX_HOST_ASSET)?, companion(CODEX_BWRAP_ASSET)?);
    Ok(Locked {
        harness: Harness::Codex,
        version: release.version,
        sha256,
        code_mode_host,
        bwrap,
    })
}

/// The exact version and digest that GitHub's API at `api` publishes for the
/// harness that `agent` names, shown as `display`, whose releases each hold
/// it in the one asset `asset`, under a tag that starts with `tag_prefix`.
/// Such a harness publishes one channel, `latest`, its newest release.
fn resolve_one_asset(
    agent: &Agent,
    display: &'static str,
    (tag_prefix, asset): (&str, &str),
    client: &Client,
    api: &str,
) -> io::Result<Locked> {
    let (harness, asked) = (agent.harness, &agent.version);
    let release = resolve_github_release(harness, display, tag_prefix, asked, client, api)?;
    let sha256 = release.digest(asset)?;
    Ok(Locked {
        harness,
        version: release.version,
        sha256,
        code_mode_host: Companion::Unpublished,
        bwrap: Companion::Unpublished,
    })
}

/// A GitHub release fetched for a harness whose only channel is `latest`.
struct GitHubRelease {
    harness: &'static str,
    display: &'static str,
    asked: String,
    version: String,
    assets: Vec<Value>,
}

impl GitHubRelease {
    fn asset(&self, name: &str) -> Option<&Value> {
        self.assets
            .iter()
            .find(|asset| asset.get("name").and_then(Value::as_str) == Some(name))
    }

    fn digest(&self, name: &str) -> io::Result<String> {
        self.asset(name)
            .and_then(|asset| asset.get("digest")?.as_str()?.strip_prefix("sha256:"))
            .filter(|digest| is_digest(digest))
            .map(str::to_string)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "resolving `AGENT {}:{}`: {} {} has no SHA-256 digest for {name}",
                        self.harness, self.asked, self.display, self.version
                    ),
                )
            })
    }
}

/// Fetches a GitHub release at `api` for `harness`, whose tag starts with
/// `tag_prefix` and whose only channel is `latest`.
fn resolve_github_release(
    harness: Harness,
    display: &'static str,
    tag_prefix: &str,
    asked: &str,
    client: &Client,
    api: &str,
) -> io::Result<GitHubRelease> {
    let harness_name = harness.name();
    let failed = |error: io::Error| {
        io::Error::new(
            error.kind(),
            format!("resolving `AGENT {harness_name}:{asked}`: {error}"),
        )
    };
    let invalid = |what: String| failed(io::Error::new(io::ErrorKind::InvalidData, what));
    check_version(asked)?;
    let url = match asked {
        version if is_exact(version) => format!("{api}/releases/tags/{tag_prefix}{version}"),
        "latest" => format!("{api}/releases/latest"),
        _ => {
            return Err(failed(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{display} publishes no channel but `latest`"),
            )));
        }
    };
    let release = fetch::text(client, &url, MAX_RELEASE_BYTES).map_err(failed)?;
    let release = json::parse(&release)
        .ok_or_else(|| invalid("GitHub sent a release that isn't JSON".to_string()))?;
    let version = (release.get("tag_name").and_then(Value::as_str))
        .and_then(|tag| tag.strip_prefix(tag_prefix))
        .filter(|version| is_exact(version) && check_version(version).is_ok())
        .filter(|version| !is_exact(asked) || *version == asked)
        .ok_or_else(|| invalid("GitHub sent a release that isn't the one asked for".to_string()))?
        .to_string();
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .map(<[_]>::to_vec)
        .unwrap_or_default();
    Ok(GitHubRelease {
        harness: harness_name,
        display,
        asked: asked.to_string(),
        version,
        assets,
    })
}

/// Whether a version is exact. One that starts with a digit is, and any
/// other names a channel.
fn is_exact(version: &str) -> bool {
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

/// The digest a Claude Code manifest gives for `platform`'s file: the
/// `checksum` of `platform` in its `platforms`.
fn checksum(manifest: &str, platform: &str) -> Option<String> {
    let manifest = json::parse(manifest)?;
    let digest = manifest.get("platforms")?.get(platform)?.get("checksum")?;
    digest
        .as_str()
        .filter(|digest| is_digest(digest))
        .map(str::to_string)
}

/// Replaces the file at `path` with `text`. The file appears complete, or
/// not at all, and a symlink at `path` is replaced, not followed.
pub fn write(path: &Path, text: &str) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let shown = path.display();
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let (partial, mut file) = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let partial = dir.join(format!(".{name}.{}.{id}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
        {
            Ok(file) => break (partial, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io::Error::new(error.kind(), format!("{shown}: {error}"))),
        }
    };
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&partial, path));
    if let Err(error) = written {
        let _ = fs::remove_file(&partial);
        return Err(io::Error::new(error.kind(), format!("{shown}: {error}")));
    }
    Ok(())
}

impl Locked {
    /// Whether this is a resolution of what `AGENT` names: the same harness,
    /// and the same version unless `AGENT` names a channel. A version that
    /// starts with a digit is exact, and any other is a channel.
    /// A Codex lock that doesn't record the code-mode host or bubblewrap
    /// resolves nothing.
    pub fn resolves(&self, agent: &Agent) -> bool {
        self.pins(agent)
            && self.code_mode_host != Companion::Unrecorded
            && self.bwrap != Companion::Unrecorded
    }

    /// Whether this locks the harness and version that `AGENT` names, as
    /// [`Locked::resolves`] says, whatever it records of the code-mode host
    /// and bubblewrap.
    fn pins(&self, agent: &Agent) -> bool {
        self.harness == agent.harness
            && (!is_exact(&agent.version) || agent.version == self.version)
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

fn is_digest(text: &str) -> bool {
    text.len() == 64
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
            assert_eq!(
                checksum(&manifest, "linux-x64"),
                Some(digest.clone()),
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
        let sha = "a".repeat(64);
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

    #[test]
    fn record_model_validates_compares_and_updates_atomically() {
        use std::os::unix::fs::{MetadataExt, symlink};

        let scratch = Scratch::new("record-model");
        let path = scratch.0.join("Agentfile.lock");
        let sha = "d".repeat(64);
        let os_sha = "e".repeat(64);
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

    #[test]
    fn harness_lock_round_trips_for_every_harness() {
        let sha = "a".repeat(64);
        let host_sha = "b".repeat(64);
        let bwrap_sha = "c".repeat(64);
        for &harness in Harness::ALL {
            let lock = Lock {
                harness: Some(Locked {
                    harness,
                    version: "1.2.3".to_string(),
                    sha256: sha.clone(),
                    code_mode_host: Companion::Unpublished,
                    bwrap: Companion::Unpublished,
                }),
                ..Lock::default()
            };
            let printed = lock.text();
            assert_eq!(Lock::read(&printed).unwrap(), lock, "{harness:?}");
        }
        let codex = Lock {
            harness: Some(Locked {
                harness: Harness::Codex,
                version: "0.172.0".to_string(),
                sha256: sha.clone(),
                code_mode_host: Companion::Digest(host_sha),
                bwrap: Companion::Digest(bwrap_sha),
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
