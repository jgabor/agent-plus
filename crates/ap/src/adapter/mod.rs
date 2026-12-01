//! The harness adapters, from SPEC.md's AGENT section. An adapter says where
//! the harness's configuration goes, which first-run state it prepares, and
//! what its command line holds. `ap build` puts the files it renders in the
//! agent's final layer, and `ap run` starts the harness with its arguments.

pub mod claude;
pub mod codex;

use agentfile::{Auth, Harness, Reserved};
use extensions::mcp::{Format, Server};
use guest::agent::BUNDLE_VARIABLES;

/// The variables `ap` sets for every run, after `ENV`, from SPEC.md's ENV
/// section.
pub const RUN: [&str; 3] = ["HOME", "USER", "LOGNAME"];

/// What the adapter for `harness` keeps for itself: the variables `ap` and
/// it set, which include the ones the guest points at the run's certificate
/// authority, the ones the harness reads for sign-in, the one `AUTH key`
/// reads, and the harness's own hosts.
pub fn reserved(harness: Harness) -> Reserved<'static> {
    let (name, set, sign_in, key, hosts) = match harness {
        Harness::Claude => (
            "Claude Code",
            claude::SET,
            claude::SIGN_IN,
            claude::KEY,
            claude::HOSTS,
        ),
        Harness::Codex => (
            "Codex",
            codex::SET,
            codex::SIGN_IN,
            codex::KEY,
            codex::HOSTS,
        ),
    };
    Reserved {
        harness: name,
        set: RUN
            .iter()
            .chain(&BUNDLE_VARIABLES)
            .chain(set)
            .copied()
            .collect(),
        sign_in,
        key,
        hosts,
    }
}

/// The directory where `harness` reads skills, from SPEC.md's SKILL
/// section. Skills are in the Agent Skills format for both, so a `SKILL`
/// layer puts each one there as it is.
pub fn skills(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => claude::SKILLS,
        Harness::Codex => codex::SKILLS,
    }
}

/// The warning for a skill named `name` when `harness` won't load it:
/// Claude Code skips one named `synced`.
pub fn unloaded(harness: Harness, name: &str) -> Option<String> {
    match harness {
        Harness::Claude => (name == claude::SYNCED).then(|| {
            format!(
                "Claude Code keeps the skill name `{name}` for skills it downloads from \
                 claude.ai, so it skips this one"
            )
        }),
        Harness::Codex => None,
    }
}

/// Where `harness` keeps its conversation history, by guest path, from
/// SPEC.md's `PERSIST` table. A run with `PERSIST sessions` mounts the
/// history it keeps there.
pub fn sessions(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => claude::SESSIONS,
        Harness::Codex => codex::SESSIONS,
    }
}

/// The variables the adapter for `harness` sets for a run with `PERSIST
/// sessions` and no `PERSIST home`, from SPEC.md's `PERSIST` section: for
/// Codex, a `CODEX_SQLITE_HOME` of the run's own, which ends with it.
pub fn sessions_environment(harness: Harness) -> &'static [(&'static str, &'static str)] {
    match harness {
        Harness::Claude => &[],
        Harness::Codex => &[(codex::SQLITE_HOME, codex::RUN_SQLITE_HOME)],
    }
}

/// The format of MCP configuration native to `harness`, which a source with
/// both a `.mcp.json` and an `mcp.json` is read from, as SPEC.md's MCP
/// section says.
pub fn mcp_format(harness: Harness) -> Format {
    match harness {
        Harness::Claude => Format::ClaudeCode,
        Harness::Codex => Format::AgentPlugins,
    }
}

/// The file the adapter for `harness` writes `servers` in, by guest path,
/// with its content, from SPEC.md's MCP section.
pub fn mcp_file(harness: Harness, servers: &[Server]) -> (&'static str, Vec<u8>) {
    match harness {
        Harness::Claude => (claude::MCP_CONFIG, claude::mcp(servers)),
        Harness::Codex => (codex::MCP_CONFIG, codex::mcp(servers)),
    }
}

/// Why `harness` can't register `server`, if it can't: Codex has no `sse`
/// or `ws` transport.
pub fn unregistered(harness: Harness, server: &Server) -> Option<String> {
    let missing = match harness {
        Harness::Claude => None,
        Harness::Codex => codex::missing_transport(&server.transport),
    }?;
    let name = reserved(harness).harness;
    Some(format!(
        "{name} has no `{missing}` transport, so the MCP server `{}` isn't registered",
        server.name
    ))
}

/// Why `harness` at `version` won't start `server`, if it won't: Codex
/// starts a server only by a name of the characters it takes.
pub fn unstarted(harness: Harness, version: &str, server: &Server) -> Option<String> {
    match harness {
        Harness::Claude => None,
        Harness::Codex => (!codex::starts(version, &server.name)).then(|| {
            format!(
                "Codex {version} won't start the MCP server `{}`, because a name it starts has \
                 only ASCII letters, digits, and `{}`",
                server.name,
                codex::name_punctuation(version)
            )
        }),
    }
}

/// The warning for `server` when `harness` won't expand a `${VAR}` in it:
/// Codex expands none in its configuration, so the server gets the text as
/// it is.
pub fn unexpanded(harness: Harness, server: &Server) -> Option<String> {
    match harness {
        Harness::Claude => None,
        Harness::Codex => codex::unexpanded(&server.transport).then(|| {
            format!(
                "Codex expands no `${{VAR}}` in its configuration, so the MCP server `{}` gets \
                 it as it is",
                server.name
            )
        }),
    }
}

/// The request headers that the proxy may put a hidden secret's value in,
/// for a run of `harness`.
pub fn headers(harness: Harness) -> &'static [&'static str] {
    match harness {
        Harness::Claude => claude::HEADERS,
        Harness::Codex => codex::HEADERS,
    }
}

/// How `AUTH key` or `AUTH token` signs a harness in, from SPEC.md's AUTH
/// section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignIn {
    /// The variable that `ap` reads on your host, and sets in the guest.
    pub variable: &'static str,
    /// The hosts the proxy swaps a key's value in on. A token has none, and
    /// the guest gets its value.
    pub hosts: &'static [&'static str],
}

/// How `auth` signs `harness` in, or `None` for `AUTH login`, which isn't
/// built yet, and for a method the harness doesn't have.
pub fn sign_in(harness: Harness, auth: Auth) -> Option<SignIn> {
    match (harness, auth) {
        (_, Auth::Login) | (Harness::Codex, Auth::Token) => None,
        (Harness::Claude, Auth::Key) => Some(SignIn {
            variable: claude::KEY,
            hosts: claude::KEY_HOSTS,
        }),
        (Harness::Claude, Auth::Token) => Some(SignIn {
            variable: claude::TOKEN,
            hosts: &[],
        }),
        (Harness::Codex, Auth::Key) => Some(SignIn {
            variable: codex::KEY,
            hosts: codex::KEY_HOSTS,
        }),
    }
}

/// The files a run writes in the guest for `harness`, by guest path, when
/// it starts in `directory`, and `AUTH key` gives it `placeholder`, if it
/// does: Claude Code's [`claude::STATE`], which trusts `directory` and
/// approves the placeholder. The placeholder is hex, so it needs no escape.
pub fn run_files(
    harness: Harness,
    directory: &str,
    placeholder: Option<&[u8]>,
) -> Vec<(&'static str, Vec<u8>)> {
    match harness {
        Harness::Claude => vec![(claude::STATE, claude::state(directory, placeholder))],
        Harness::Codex => Vec::new(),
    }
}

/// What a file from [`run_files`], at the guest path `path`, holds when the
/// run's working directory resolves to `directory` in the guest, or `None`
/// when it holds the same: Claude Code's [`claude::STATE`] trusts
/// `directory` too, from [`claude::trust`].
pub fn resolved_file(path: &[u8], contents: &[u8], directory: &[u8]) -> Option<Vec<u8>> {
    let directory = std::str::from_utf8(directory).ok()?;
    (path == claude::STATE.as_bytes())
        .then(|| claude::trust(contents, directory))
        .flatten()
}

/// The secrets that git can use for HTTPS to `github.com`, from SPEC.md's
/// SECRET section, the one it uses first.
pub const GIT_TOKENS: [&str; 2] = ["GH_TOKEN", "GITHUB_TOKEN"];

/// Git's system configuration in the guest. `ADD` can't write in `/etc`,
/// and the OS layer has none, so the run's is the only one.
pub const GIT_CONFIG: &str = "/etc/gitconfig";

/// The [`GIT_CONFIG`] that has git sign in to `https://github.com` with the
/// secret `token`. A hidden one's `placeholder` is written as it is, since it
/// isn't secret and a harness can leave a variable named like a secret out
/// of the commands it runs. A visible one's value is read from its variable
/// when git asks, so no value is written, and an empty one gives nothing.
/// Any username works with a token, and git reads only the answer to `get`.
/// The placeholder is hex, so it needs no escape.
pub fn git_config(token: &str, placeholder: Option<&[u8]>) -> Vec<u8> {
    let (check, password) = match placeholder {
        Some(placeholder) => (
            String::new(),
            String::from_utf8_lossy(placeholder).into_owned(),
        ),
        None => (
            format!("test -n \\\"${token}\\\" || return; "),
            format!("\\\"${token}\\\""),
        ),
    };
    format!(
        "[credential \"https://github.com\"]\n\
         \thelper = \"!f() {{ {check}echo username=x-access-token; printf 'password=%s\\\\n' {password}; }}; f\"\n"
    )
    .into_bytes()
}

/// `SYSTEM`'s values as one text: in file order, separated by a blank line,
/// and ending in a newline. A value's own blank lines are kept.
pub fn system(values: &[Vec<u8>]) -> Vec<u8> {
    let mut text: Vec<u8> = Vec::new();
    for value in values {
        if !text.is_empty() {
            if !text.ends_with(b"\n") {
                text.push(b'\n');
            }
            text.push(b'\n');
        }
        text.extend_from_slice(value);
    }
    if !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text
}

/// An exact version, as numbers to compare. A part that isn't a number, such
/// as a pre-release suffix, ends it.
fn version(text: &str) -> Vec<u64> {
    text.split('.')
        .map_while(|part| part.parse().ok())
        .collect()
}

/// The level as `EFFORT` writes it, which is also how both harnesses write
/// it.
fn effort_name(effort: agentfile::Effort) -> &'static str {
    use agentfile::Effort;
    match effort {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
}

/// The guest home directory, which a file share never adds to the workspace.
const HOME: &str = "/home/agent";

/// The directories that shares add to the harness's workspace, from SPEC.md's
/// MODE section, in share order and without repeats: each directory share,
/// and the directory that holds each file share, unless that is the home
/// directory. Each share is its guest path, and whether it is a directory.
pub fn workspace<'a>(shares: impl IntoIterator<Item = (&'a str, bool)>) -> Vec<&'a str> {
    let mut directories: Vec<&str> = Vec::new();
    for (path, directory) in shares {
        let added = match (directory, path.rsplit_once('/')) {
            (true, _) => path,
            (false, Some((HOME, _)) | None) => continue,
            (false, Some(("", _))) => "/",
            (false, Some((parent, _))) => parent,
        };
        if !directories.contains(&added) {
            directories.push(added);
        }
    }
    directories
}
