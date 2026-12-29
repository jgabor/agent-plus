//! What ends a headless Antigravity run's wait for an MCP server that never
//! answers.
//!
//! Antigravity 1.5.30 holds the first turn of a print mode run until each MCP
//! server that it starts has listed its tools, or has failed. It tries a
//! server twice, and each try lasts as long as 5 minutes, which only the
//! server's `timeoutSeconds` changes, and that limits its tool calls too. It
//! doesn't let go of a server that its configuration drops meanwhile. But a
//! try fails at once when the server's process ends, or its connection does.
//!
//! So once the limit has passed, this ends both tries of each server that
//! hasn't started: it kills the server's processes, and shuts down
//! Antigravity's connections to the server's address, which `ap`'s resolver
//! gives to no other name. A server that did start at that same address
//! connects again by itself. A busy machine can make Antigravity start a server
//! late, so the limit moves when this first sees a server's process, or a
//! connection to it, too close to the limit.
//!
//! The wait is over once a conversation's transcript has a turn, which is
//! before Antigravity runs a hook or asks the model anything, so nothing here
//! meets a command or a tool call of the agent's. Until then, Antigravity's only
//! children are its MCP servers. Each is known by how it was started, or, when
//! a script has replaced itself with another program too soon for that, as one
//! of the servers that no other process is.

use crate::agent::listed_servers;
use crate::antigravity::Transcripts;
use crate::linux::{self, readable_within};
use crate::protocol::Servers;
use extensions::json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::PipeReader;
use std::net::{Shutdown, SocketAddr, ToSocketAddrs};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long after a headless Antigravity starts its first turn waits for its
/// MCP servers, unless it starts one so late that
/// [`crate::session::SERVERS_WITHIN`] ends later.
pub const HELD_WITHIN: Duration = Duration::from_secs(30);

/// How often, in milliseconds, the wait looks for a new process and for the
/// end of the wait. `npx` replaces its command line with a title soon after it
/// starts, so its command line has to be read before that.
const EVERY: i32 = 20;

/// The directories whose projects can list servers, for an Antigravity that
/// starts in `directory` with `argv`: that one, and each that `--add-dir`
/// adds.
pub(crate) fn projects(directory: &[u8], argv: &[Vec<u8>]) -> Vec<PathBuf> {
    let added = (argv.windows(2))
        .filter(|pair| pair[0] == b"--add-dir")
        .map(|pair| pair[1].as_slice());
    ([directory].into_iter().chain(added))
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .collect()
}

/// The wait of one run for its servers.
pub struct Held {
    /// Where the servers are listed, and shown as started.
    pub servers: Servers,
    /// The directories whose projects can list more.
    pub directories: Vec<PathBuf>,
    /// The transcripts, before the run.
    pub transcripts: Transcripts,
}

impl Held {
    /// Ends the wait of the harness with the process id `harness` once
    /// `within` has passed, and `each` since it first started any one server.
    /// Returns once the wait is over, or every server has started, or `ended`
    /// closes, which tells that the harness has ended.
    pub fn end_after(&self, within: Duration, each: Duration, harness: u32, ended: PipeReader) {
        let mut until = Instant::now() + within;
        let listed = listed_servers(&self.servers, &self.directories);
        let started = |name: &str| Path::new(&self.servers.started).join(name).is_dir();
        // With no stdio server, no process that the harness starts is a server.
        let stdio = (listed.iter()).any(|(_, server)| server.get("command").is_some());
        // The servers that each process was started as, by its id, or its
        // command line when that is no server's.
        let mut processes: BTreeMap<u32, (BTreeSet<&str>, Option<Vec<String>>)> = BTreeMap::new();
        // How many processes were the same at once. One more than that is
        // another server, and not a server's second try.
        let mut most = BTreeMap::new();
        // Each HTTP server's, and whether the harness has connected to it.
        let mut addresses: BTreeMap<String, (Vec<SocketAddr>, bool)> = BTreeMap::new();
        while !listed.iter().all(|(name, _)| started(name)) {
            let children = if stdio {
                linux::children_of(harness)
            } else {
                Vec::new()
            };
            processes.retain(|pid, _| children.contains(pid));
            for pid in children {
                if !processes.contains_key(&pid)
                    && let Some(process) = Process::read(pid, harness)
                {
                    let fits = listed.iter().filter(|(_, server)| process.fits(server));
                    let names: BTreeSet<&str> = fits.map(|(name, _)| name.as_str()).collect();
                    let unknown = names.is_empty().then_some(process.command_line);
                    let this = (names, unknown);
                    let same = 1 + processes.values().filter(|other| **other == this).count();
                    let most = most.entry(this.clone()).or_insert(0);
                    if same > *most {
                        *most = same;
                        until = until.max(Instant::now() + each);
                    }
                    processes.insert(pid, this);
                }
            }
            // This comes after the look at the children, so a hook among them
            // is never taken for a server.
            if self.transcripts.have_a_turn() {
                return;
            }
            if Instant::now() >= until {
                // A process whose server isn't known can be one that has
                // started and isn't listed.
                let unlisted = (fs::read_dir(&self.servers.started).into_iter().flatten())
                    .flatten()
                    .any(|directory| {
                        let directory = directory.file_name();
                        !(listed.iter()).any(|(name, _)| Path::new(name).starts_with(&directory))
                    });
                // One that can be several servers doesn't tell which it is.
                let known: BTreeSet<&str> = (processes.values())
                    .map(|(names, _)| names)
                    .filter(|names| names.len() == 1)
                    .flatten()
                    .copied()
                    .collect();
                let left: BTreeSet<&str> = (listed.iter())
                    .filter(|(_, server)| !unlisted && server.get("command").is_some())
                    .map(|(name, _)| name.as_str())
                    .filter(|name| !known.contains(name))
                    .collect();
                for (&pid, (names, _)) in &processes {
                    let names = if names.is_empty() { &left } else { names };
                    if !names.is_empty() && !names.iter().any(|name| started(name)) {
                        linux::kill_tree(pid);
                    }
                }
            }
            // One that is met any earlier doesn't move the limit.
            if Instant::now() + each >= until {
                for (name, server) in &listed {
                    if let Some(authority) = authority(server)
                        && !started(name)
                    {
                        let (to, met) =
                            addresses.entry(authority).or_insert_with_key(|authority| {
                                let found = authority.to_socket_addrs();
                                (found.into_iter().flatten().collect(), false)
                            });
                        if *met && Instant::now() < until {
                            continue;
                        }
                        // The harness can end meanwhile, and a try that goes
                        // on is met again at the next look.
                        let connections = linux::connections_to(harness, to).unwrap_or_default();
                        if !*met && !connections.is_empty() {
                            *met = true;
                            until = until.max(Instant::now() + each);
                        }
                        if Instant::now() >= until {
                            for connection in connections {
                                let _ = connection.shutdown(Shutdown::Both);
                            }
                        }
                    }
                }
            }
            if !matches!(readable_within(ended.as_fd(), EVERY), Ok(false)) {
                return;
            }
        }
    }
}

/// How a process was started.
struct Process {
    command_line: Vec<String>,
    /// Each variable, as `name=value`.
    environment: Vec<String>,
    /// The device and the inode of its working directory.
    directory: Option<(u64, u64)>,
}

impl Process {
    /// The process `pid`, a child of `parent`, or `None` if it has ended, or
    /// runs no program of its own yet.
    fn read(pid: u32, parent: u32) -> Option<Process> {
        let texts = |pid: u32, file: &str| {
            let bytes = fs::read(format!("/proc/{pid}/{file}")).ok()?;
            // One that has ended has none, and a title can lack the last NUL.
            let bytes = (!bytes.is_empty()).then(|| bytes.strip_suffix(&[0]).unwrap_or(&bytes))?;
            let texts = bytes.split(|byte| *byte == 0);
            let texts = texts.map(|text| String::from_utf8_lossy(text).into_owned());
            Some(texts.collect::<Vec<String>>())
        };
        let command_line = texts(pid, "cmdline")?;
        if texts(parent, "cmdline")? == command_line {
            return None;
        }
        Some(Process {
            command_line,
            environment: texts(pid, "environ").unwrap_or_default(),
            directory: inode(format!("/proc/{pid}/cwd")),
        })
    }

    /// Whether this is how Antigravity 1.5.30 starts `server`, as an
    /// `mcp_config.json` lists it. A script's interpreter comes before the
    /// script, and Antigravity finds a command on `PATH`, so only the name of
    /// the command's file counts.
    fn fits(&self, server: &Value) -> bool {
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let Some(command) = server.get("command").and_then(text) else {
            return false;
        };
        let args: Vec<String> = match server.get("args") {
            Some(Value::Array(args)) => args.iter().filter_map(text).collect(),
            _ => Vec::new(),
        };
        let before = self.command_line.len().checked_sub(args.len());
        let Some((before, own)) = before.and_then(|at| self.command_line.split_at_checked(at))
        else {
            return false;
        };
        let name = |path: &str| Path::new(path).file_name().map(OsStr::to_owned);
        let variables = match server.get("env") {
            Some(Value::Object(variables)) => &variables[..],
            _ => &[],
        };
        // What a relative one is relative to isn't known.
        let directory = (server.get("cwd").and_then(Value::as_str))
            .filter(|directory| directory.starts_with('/'));
        before.last().is_some_and(|ran| name(ran) == name(&command))
            && (args.iter().zip(own)).all(|(arg, own)| covers(arg, own))
            && variables.iter().all(|(name, value)| {
                value.as_str().is_none_or(|value| {
                    let wanted = format!("{name}={value}");
                    self.environment.iter().any(|own| covers(&wanted, own))
                })
            })
            // A directory that isn't there says nothing.
            && (directory.and_then(inode)).is_none_or(|inode| Some(inode) == self.directory)
    }
}

/// The device and the inode of what is at `path`.
fn inode(path: impl AsRef<Path>) -> Option<(u64, u64)> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Whether `text` is `pattern` with some text in place of each `${...}`,
/// because Antigravity expands those of a plugin.
fn covers(pattern: &str, text: &str) -> bool {
    let mut literals = pattern.split("${");
    let first = literals.next().unwrap_or_default();
    let mut literals: Vec<&str> = literals
        .map(|rest| rest.split_once('}').map_or("", |(_, after)| after))
        .collect();
    let Some(last) = literals.pop() else {
        return pattern == text;
    };
    let mut left = (text.strip_prefix(first)).and_then(|left| left.strip_suffix(last));
    for literal in literals {
        left = left.and_then(|left| Some(left.split_once(literal)?.1));
    }
    left.is_some()
}

/// The host and the port of the HTTP server `server`, as an `mcp_config.json`
/// lists it, in the form that [`ToSocketAddrs`] takes.
fn authority(server: &Value) -> Option<String> {
    let url = server.get("serverUrl").or_else(|| server.get("url"))?;
    let (scheme, rest) = url.as_str()?.split_once("://")?;
    let default = match scheme.to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // An IPv6 address has a `:` within its brackets.
    let port = host
        .rsplit_once(':')
        .filter(|(_, port)| !port.contains(']'));
    match port {
        Some((host, "")) => Some(format!("{host}:{default}")),
        Some(_) => Some(host.to_owned()),
        None => Some(format!("{host}:{default}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use extensions::json;

    #[test]
    fn each_directory_that_antigravity_is_given_can_have_a_project() {
        let argv = "agy --add-dir /repo --model a --add-dir /shared -p";
        let argv: Vec<Vec<u8>> = argv.split(' ').map(|arg| arg.into()).collect();
        let expected = ["/work", "/repo", "/shared"].map(PathBuf::from);
        assert_eq!(projects(b"/work", &argv), expected);
    }

    #[test]
    fn a_server_s_address_is_its_url_s_host_and_port() {
        for (url, expected) in [
            ("https://mcp.example.com/mcp", Some("mcp.example.com:443")),
            ("http://mcp.example.com", Some("mcp.example.com:80")),
            (
                "HTTP://a:b@mcp.example.com:8080?x=@:1",
                Some("mcp.example.com:8080"),
            ),
            ("https://mcp.example.com:/", Some("mcp.example.com:443")),
            ("http://[::1]/mcp", Some("[::1]:80")),
            ("http://[::1]:8080/mcp", Some("[::1]:8080")),
            ("ws://mcp.example.com", None),
            ("mcp.example.com", None),
        ] {
            for key in ["serverUrl", "url"] {
                let server = json::parse(&format!(r#"{{"{key}": "{url}"}}"#)).unwrap();
                assert_eq!(authority(&server).as_deref(), expected, "{url}");
            }
        }
        assert_eq!(
            authority(&json::parse(r#"{"command": "a"}"#).unwrap()),
            None
        );
    }

    #[test]
    fn a_reference_covers_whatever_antigravity_put_in_its_place() {
        for (pattern, text, covered) in [
            ("a", "a", true),
            ("a", "ab", false),
            ("${ROOT}/server.sh", "/plugins/x/server.sh", true),
            ("${ROOT}/server.sh", "/plugins/x/other.sh", false),
            ("--root=${ROOT}", "--root=", true),
            ("--root=${ROOT}", "-root=/x", false),
            ("a${B}c${D}e", "a1c2e", true),
            ("a${B}c${D}e", "a12e", false),
            // The two ends don't share a part of the text.
            ("ab${C}ba", "aba", false),
        ] {
            assert_eq!(covers(pattern, text), covered, "{pattern} {text}");
        }
    }

    #[test]
    fn a_process_fits_the_server_that_started_it() {
        let process = |line: &[&str]| Process {
            command_line: line.iter().map(|&arg| arg.to_owned()).collect(),
            environment: vec!["PATH=/bin".to_owned(), "MODE=a".to_owned()],
            directory: inode("/"),
        };
        let script = ["/usr/bin/env", "node", "/usr/bin/npx", "-y", "notes"];
        for (line, server, fits) in [
            (
                &["npx", "-y", "notes"][..],
                r#"{"command": "npx", "args": ["-y", "notes"]}"#,
                true,
            ),
            // A script's interpreter comes first, and `env` runs another.
            (
                &script,
                r#"{"command": "npx", "args": ["-y", "notes"]}"#,
                true,
            ),
            (
                &script[1..],
                r#"{"command": "npx", "args": ["-y", "notes"]}"#,
                true,
            ),
            (
                &script,
                r#"{"command": "npx", "args": ["-y", "other"]}"#,
                false,
            ),
            (&script, r#"{"command": "npx", "args": ["notes"]}"#, false),
            (
                &script,
                r#"{"command": "uvx", "args": ["-y", "notes"]}"#,
                false,
            ),
            (&["notes"], r#"{"command": "/opt/notes"}"#, true),
            (
                &["notes"],
                r#"{"command": "notes", "args": ["a", "b"]}"#,
                false,
            ),
            (
                &["notes"],
                r#"{"command": "notes", "env": {"MODE": "a"}}"#,
                true,
            ),
            (
                &["notes"],
                r#"{"command": "notes", "env": {"MODE": "b"}}"#,
                false,
            ),
            (&["notes"], r#"{"command": "notes", "cwd": "/"}"#, true),
            (&["notes"], r#"{"command": "notes", "cwd": "/proc"}"#, false),
            (&["notes"], r#"{"command": "notes", "cwd": "."}"#, true),
            (
                &["notes"],
                r#"{"command": "notes", "cwd": "/not-there"}"#,
                true,
            ),
            (&["notes"], r#"{"serverUrl": "http://notes"}"#, false),
        ] {
            let server = json::parse(server).unwrap();
            assert_eq!(process(line).fits(&server), fits, "{line:?} {server:?}");
        }
    }
}
