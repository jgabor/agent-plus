//! Checks the arguments of `ADD`, `REPO`, `PLUGIN`, `SKILL`, and `MCP`, and
//! reads them and their sources into typed [`Sources`]. Nothing is fetched.

use crate::network::escaped;
use crate::{Error, Instruction, unescape};
use std::collections::HashMap;

/// A source, in one of the forms in SPEC.md's Sources section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Remote(Remote),
    /// A host directory, as written. The build resolves it.
    Local(String),
}

/// A git repository, and where in it to look.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    /// The form the source was written in.
    pub form: Form,
    /// The URL to clone, such as `https://github.com/torvalds/linux`. A
    /// GitLab page's ends in `.git`.
    pub repository: String,
    /// A path inside the repository, without slashes at either end.
    pub subdirectory: Option<String>,
    /// `None` means the default branch.
    pub reference: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// `owner/repo`, with an optional subdirectory and `@ref`.
    Shorthand,
    /// A directory's page, such as a GitHub `/tree/<ref>/` URL.
    Forge,
    /// A repository root, with an optional `@ref`.
    Git,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Add {
    pub line: usize,
    /// A host path, as written.
    pub source: String,
    /// A guest path, as written. `None` leaves it to the mirror rule.
    pub destination: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
    pub line: usize,
    pub source: Source,
    /// A guest path, as written.
    pub destination: Option<String>,
    /// Whether `history` asks for the full history.
    pub history: bool,
}

impl Repo {
    /// The repository's name, without a trailing `.git`. For a local path, it
    /// is the last name in it, or `None` when it ends in `..`, or holds no
    /// name, such as `.`.
    pub fn name(&self) -> Option<&str> {
        let name = match &self.source {
            Source::Remote(remote) => return Some(remote.name()),
            Source::Local(path) => {
                let path = path.strip_prefix('~').unwrap_or(path);
                let mut names = path.split('/').filter(|name| !matches!(*name, "" | "."));
                names.next_back()?
            }
        };
        Some(bare_name(name)).filter(|name| !matches!(*name, "" | ".."))
    }
}

impl Remote {
    /// The repository's name, without a trailing `.git`.
    pub fn name(&self) -> &str {
        let last = self.repository.rsplit('/').next().unwrap_or_default();
        bare_name(last)
    }
}

/// `name` without a trailing `.git`.
pub(crate) fn bare_name(name: &str) -> &str {
    name.strip_suffix(".git").unwrap_or(name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plugin {
    pub line: usize,
    pub source: Source,
    /// The plugins to pick from a marketplace. Empty when the source is one
    /// plugin.
    pub names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub line: usize,
    pub source: Source,
    /// The skills to pick. Empty means every skill under the source.
    pub names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mcp {
    /// `MCP <source>`: the servers that the source's `.mcp.json` or
    /// `mcp.json` declares.
    Declared { line: usize, source: Source },
    /// `MCP <name> <url>`: a remote server over HTTP.
    Remote {
        line: usize,
        name: String,
        url: String,
    },
}

/// The `ADD`, `REPO`, `PLUGIN`, `SKILL`, and `MCP` lines of an Agentfile,
/// each in file order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    pub add: Vec<Add>,
    pub repo: Vec<Repo>,
    pub plugin: Vec<Plugin>,
    pub skill: Vec<Skill>,
    pub mcp: Vec<Mcp>,
}

impl Sources {
    /// Reads the sources from the instructions that [`crate::parse`]
    /// returned. It skips the other instructions, and returns every error it
    /// finds, in line order.
    pub fn read(instructions: &[Instruction]) -> Result<Sources, Vec<Error>> {
        let (sources, errors) = Sources::read_each(instructions);
        match errors.is_empty() {
            true => Ok(sources),
            false => Err(errors),
        }
    }

    /// Reads the sources as [`Sources::read`] does, and returns those of
    /// every line that can be read beside the errors. A line that uses a
    /// name again can be read, and has an error.
    pub fn read_each(instructions: &[Instruction]) -> (Sources, Vec<Error>) {
        let mut sources = Sources::default();
        let mut errors = Vec::new();
        for instruction in instructions {
            let line = instruction.line;
            match read(instruction) {
                None => {}
                Some(Err(message)) => errors.push(Error::new(line, message)),
                Some(Ok(Read::Add(add))) => sources.add.push(add),
                Some(Ok(Read::Repo(repo))) => sources.repo.push(repo),
                Some(Ok(Read::Plugin(plugin))) => sources.plugin.push(plugin),
                Some(Ok(Read::Skill(skill))) => sources.skill.push(skill),
                Some(Ok(Read::Mcp(mcp))) => sources.mcp.push(mcp),
            }
        }
        // The line of the first `REPO` without a destination, by name.
        let mut named: HashMap<&str, usize> = HashMap::new();
        for repo in &sources.repo {
            let Some(name) = repo.name().filter(|_| repo.destination.is_none()) else {
                continue;
            };
            if let Some(first) = named.get(name) {
                errors.push(Error::new(
                    repo.line,
                    format!(
                        "line {first} already clones a repository named `{name}` into `~/git/{name}`. Give one a destination"
                    ),
                ));
            } else {
                named.insert(name, repo.line);
            }
        }
        let mut servers: HashMap<&str, usize> = HashMap::new();
        for mcp in &sources.mcp {
            let Mcp::Remote { line, name, .. } = mcp else {
                continue;
            };
            if let Some(first) = servers.get(name.as_str()) {
                errors.push(Error::new(
                    *line,
                    format!("line {first} already names an MCP server `{name}`"),
                ));
            } else {
                servers.insert(name, *line);
            }
        }
        errors.sort_by_key(|error| error.line);
        (sources, errors)
    }
}

enum Read {
    Add(Add),
    Repo(Repo),
    Plugin(Plugin),
    Skill(Skill),
    Mcp(Mcp),
}

pub(crate) fn check(instruction: &Instruction) -> Result<(), Error> {
    match read(instruction) {
        Some(Err(message)) => Err(Error::new(instruction.line, message)),
        _ => Ok(()),
    }
}

/// Reads one instruction, or returns `None` for one this module doesn't own.
fn read(instruction: &Instruction) -> Option<Result<Read, String>> {
    let line = instruction.line;
    let arguments: Vec<&str> = instruction.arguments.iter().map(String::as_str).collect();
    let result = match instruction.name.as_str() {
        "ADD" => add(line, &arguments).map(Read::Add),
        "REPO" => repo(line, &arguments).map(Read::Repo),
        "PLUGIN" => named("PLUGIN", &arguments).map(|(source, names)| {
            Read::Plugin(Plugin {
                line,
                source,
                names,
            })
        }),
        "SKILL" => named("SKILL", &arguments).map(|(source, names)| {
            Read::Skill(Skill {
                line,
                source,
                names,
            })
        }),
        "MCP" => mcp(line, &arguments).map(Read::Mcp),
        _ => return None,
    };
    Some(result)
}

fn add(line: usize, arguments: &[&str]) -> Result<Add, String> {
    let (source, destination) = match arguments {
        [source] => (*source, None),
        [source, destination] => (*source, Some(*destination)),
        _ => {
            return Err(format!(
                "`ADD` takes a host path and an optional destination, but found {} arguments",
                arguments.len()
            ));
        }
    };
    if source.is_empty() {
        return Err("`ADD` needs a host path".to_string());
    }
    Ok(Add {
        line,
        source: source.to_string(),
        destination: destination
            .map(|value| self::destination("ADD", value))
            .transpose()?,
    })
}

fn repo(line: usize, arguments: &[&str]) -> Result<Repo, String> {
    let (history, rest) = match arguments {
        [rest @ .., "history"] if !rest.is_empty() => (true, rest),
        _ => (false, arguments),
    };
    if arguments.len() <= 3 && rest.len() > 1 && rest[1..].contains(&"history") {
        return Err(
            "`history` must be the last argument of `REPO`. To use it as a destination, write `./history`"
                .to_string(),
        );
    }
    let (text, destination) = match rest {
        [text] => (*text, None),
        [text, destination] => (*text, Some(*destination)),
        _ => {
            return Err(format!(
                "`REPO` takes a source, an optional destination, and an optional `history`, but found {} arguments",
                arguments.len()
            ));
        }
    };
    Ok(Repo {
        line,
        source: source("REPO", text)?,
        destination: destination
            .map(|value| self::destination("REPO", value))
            .transpose()?,
        history,
    })
}

/// Reads `<source> [<name>...]`, for `PLUGIN` and `SKILL`.
fn named(name: &str, arguments: &[&str]) -> Result<(Source, Vec<String>), String> {
    let [text, names @ ..] = arguments else {
        return Err(format!("`{name}` needs a source"));
    };
    if names.iter().any(|name| name.is_empty()) {
        return Err(format!("`{name}` can't take an empty name"));
    }
    Ok((
        source(name, text)?,
        names.iter().map(|name| name.to_string()).collect(),
    ))
}

fn mcp(line: usize, arguments: &[&str]) -> Result<Mcp, String> {
    match arguments {
        [text] => Ok(Mcp::Declared {
            line,
            source: source("MCP", text)?,
        }),
        [name, url] => {
            if name.is_empty() {
                return Err("`MCP` needs a server name before its URL".to_string());
            }
            let Some(rest) = url
                .strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"))
            else {
                return Err(format!(
                    "`MCP <name> <url>` takes an `https` or `http` URL, but found `{url}`"
                ));
            };
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            let (_, host, _) = split_authority(authority);
            if host.is_empty() {
                return Err(format!(
                    "`MCP <name> <url>` takes an `https` or `http` URL with a host, but found `{url}`"
                ));
            }
            Ok(Mcp::Remote {
                line,
                name: name.to_string(),
                url: url.to_string(),
            })
        }
        _ => Err(format!(
            "`MCP` takes a source, or a name and a URL, but found {} arguments",
            arguments.len()
        )),
    }
}

fn destination(name: &str, value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Err(format!("`{name}` can't take an empty destination"));
    }
    Ok(value.to_string())
}

/// Reads a source in any of its four forms.
fn source(name: &str, text: &str) -> Result<Source, String> {
    if text.is_empty() {
        return Err(format!("`{name}` needs a source"));
    }
    let is_local = matches!(text, "." | ".." | "~")
        || ["./", "../", "/", "~/"]
            .iter()
            .any(|prefix| text.starts_with(prefix));
    if is_local {
        return Ok(Source::Local(text.to_string()));
    }
    let remote = match text.split_once("://") {
        Some((scheme, rest)) => url(text, scheme, rest),
        None => shorthand(text),
    };
    remote.map(Source::Remote)
}

/// Reads `owner/repo[/<subdirectory>][@<ref>]`.
fn shorthand(text: &str) -> Result<Remote, String> {
    let (path, reference) = split_reference(text)?;
    let path = path.trim_end_matches('/');
    let parts: Vec<&str> = path.split('/').collect();
    let wrong = || {
        format!(
            "a source is `owner/repo`, a URL, or a host path that starts with `./`, `../`, `/`, or `~/`, but found `{text}`"
        )
    };
    let [owner, repository, subdirectory @ ..] = parts.as_slice() else {
        return Err(wrong());
    };
    if owner.is_empty() || repository.is_empty() || owner.contains(':') {
        return Err(wrong());
    }
    Ok(Remote {
        form: Form::Shorthand,
        repository: format!("https://github.com/{owner}/{repository}"),
        subdirectory: subdirectory_of(text, subdirectory)?,
        reference,
    })
}

/// Reads a forge URL or a Git URL, which is `<scheme>://<rest>`.
fn url(text: &str, scheme: &str, rest: &str) -> Result<Remote, String> {
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (_, host, _) = split_authority(authority);
    let path = path.trim_end_matches('/');
    if host.is_empty() || path.is_empty() {
        return Err(format!(
            "a Git URL names a host and a repository on it, but found `{text}`"
        ));
    }
    if scheme == "https" && matches!(host, "github.com" | "www.github.com") {
        return github(text, authority, path);
    }
    if scheme == "https"
        && let Some(page) = page(text, authority, path)
    {
        return page;
    }
    let (path, reference) = split_reference(path).map_err(|_| empty_reference(text))?;
    Ok(Remote {
        form: Form::Git,
        repository: format!("{scheme}://{authority}/{path}"),
        subdirectory: None,
        reference,
    })
}

/// Reads a GitHub URL: a repository root, or a `/tree/<ref>/` page in one.
/// `authority` keeps any user and port, so the clone URL keeps them too.
fn github(text: &str, authority: &str, path: &str) -> Result<Remote, String> {
    // A ref follows a repository root, and may contain `/`.
    if let Some((root, reference)) = path.split_once('@')
        && let [owner, repository] = root.split('/').collect::<Vec<_>>().as_slice()
        && !owner.is_empty()
        && !repository.is_empty()
        && !root.contains(['?', '#'])
    {
        if reference.is_empty() {
            return Err(empty_reference(text));
        }
        return Ok(Remote {
            form: Form::Git,
            repository: format!("https://{authority}/{root}"),
            subdirectory: None,
            reference: Some(reference.to_string()),
        });
    }
    let parts = page_parts(path);
    let (owner, repository, rest) = match parts.as_slice() {
        [owner, repository, rest @ ..] if !owner.is_empty() && !repository.is_empty() => {
            (owner, repository, rest)
        }
        _ => return Err(not_github(text)),
    };
    let root = format!("https://{authority}/{owner}/{repository}");
    match rest {
        [] => Ok(Remote {
            form: Form::Git,
            repository: root,
            subdirectory: None,
            reference: None,
        }),
        ["tree", reference, subdirectory @ ..] if !reference.is_empty() => {
            forge(text, root, "", reference, subdirectory)
        }
        _ => Err(not_github(text)),
    }
}

/// Reads a page on a GitLab or a Forgejo, by the first layout in `path`. The
/// host's name can't tell, because either can be self-hosted. `None` for a
/// Git URL, whose ref may look like a layout after its `@`.
fn page(text: &str, authority: &str, path: &str) -> Option<Result<Remote, String>> {
    let parts = page_parts(path);
    for (at, part) in parts.iter().enumerate() {
        if part.contains('@') {
            return None;
        }
        let (root, rest) = parts.split_at(at);
        let is_repository = root.len() >= 2 && !root.contains(&"");
        let repository = format!("https://{authority}/{}", root.join("/"));
        match rest {
            ["-", "tree", reference, subdirectory @ ..]
                if is_repository && !reference.is_empty() =>
            {
                // GitLab redirects a URL without `.git`, and a fetch with
                // your credentials follows no redirect.
                let repository = format!("{repository}.git");
                return Some(forge(text, repository, "", reference, subdirectory));
            }
            ["-", ..] => return Some(Err(not_gitlab(text))),
            [
                "src",
                kind @ ("branch" | "tag" | "commit"),
                reference,
                subdirectory @ ..,
            ] if is_repository && !reference.is_empty() => {
                // A branch and a tag can have one name.
                let prefix = match *kind {
                    "branch" => "refs/heads/",
                    "tag" => "refs/tags/",
                    _ => "",
                };
                return Some(forge(text, repository, prefix, reference, subdirectory));
            }
            _ => {}
        }
    }
    None
}

/// The parts of a page's path, without its query and fragment.
fn page_parts(path: &str) -> Vec<&str> {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    path.trim_end_matches('/').split('/').collect()
}

/// The directory that a page is for, from the parts of its URL. `prefix` is
/// what the layout says comes before the ref's name.
fn forge(
    text: &str,
    repository: String,
    prefix: &str,
    reference: &str,
    subdirectory: &[&str],
) -> Result<Remote, String> {
    let subdirectory = decode(text, &subdirectory.join("/"))?;
    let subdirectory: Vec<&str> = match subdirectory.as_str() {
        "" => Vec::new(),
        joined => joined.split('/').collect(),
    };
    Ok(Remote {
        form: Form::Forge,
        repository,
        subdirectory: subdirectory_of(text, &subdirectory)?,
        reference: Some(format!("{prefix}{}", decode(text, reference)?)),
    })
}

/// A URL's authority, split into its user, if it has one, its host, and what
/// follows the host, which is empty or `:` and a port in a URL written right.
/// The host of an IPv6 address keeps its brackets. It checks none of them.
pub fn split_authority(authority: &str) -> (Option<&str>, &str, &str) {
    let (user, rest) = match authority.rsplit_once('@') {
        Some((user, rest)) => (Some(user), rest),
        None => (None, authority),
    };
    let end = match rest.starts_with('[') {
        true => rest.find(']').map(|at| at + 1),
        false => rest.find(':'),
    };
    let (host, port) = rest.split_at(end.unwrap_or(rest.len()));
    (user, host, port)
}

/// Decodes the `%XX` escapes in a part of a URL, the URL `text`.
fn decode(text: &str, part: &str) -> Result<String, String> {
    percent_decoded(part)
        .ok_or_else(|| format!("a URL has a broken escape, or one that isn't UTF-8, in `{text}`"))
}

/// `part`, a part of a URL, with each escape of `%` and two hex digits
/// decoded to the byte they name. `None` when a `%` starts no such escape,
/// or the bytes aren't UTF-8.
pub fn percent_decoded(part: &str) -> Option<String> {
    let mut after = part.split('%').skip(1);
    if !after.all(|rest| escaped(rest).is_some()) {
        return None;
    }
    String::from_utf8(unescape(part)).ok()
}

fn not_github(text: &str) -> String {
    format!(
        "a GitHub URL is `https://github.com/<owner>/<repo>`, or a directory in one under `/tree/<ref>/`, but found `{text}`"
    )
}

fn not_gitlab(text: &str) -> String {
    format!(
        "a GitLab page is a directory in a repository, `https://<host>/<group>/<project>/-/tree/<ref>/`, but found `{text}`"
    )
}

fn empty_reference(text: &str) -> String {
    format!("a source needs a ref after `@`, but found `{text}`")
}

/// Splits a path at its first `@`. What follows is the ref.
fn split_reference(text: &str) -> Result<(&str, Option<String>), String> {
    match text.split_once('@') {
        None => Ok((text, None)),
        Some((_, "")) => Err(empty_reference(text)),
        Some((path, reference)) => Ok((path, Some(reference.to_string()))),
    }
}

/// Joins the parts of a subdirectory. Each part must name a directory, so a
/// subdirectory can't leave its repository.
fn subdirectory_of(text: &str, parts: &[&str]) -> Result<Option<String>, String> {
    if parts.is_empty() {
        return Ok(None);
    }
    if parts.iter().any(|part| matches!(*part, "" | "." | "..")) {
        return Err(format!(
            "a subdirectory in a source can't have empty, `.`, or `..` parts, but found `{text}`"
        ));
    }
    Ok(Some(parts.join("/")))
}
