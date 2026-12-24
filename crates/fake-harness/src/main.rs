//! A stand-in for a coding agent, which T1 checks and the journey run in the
//! guest. It prints what it can see as one line of JSON, and exits.
//!
//! Five variables steer it, so an Agentfile's `ENV` lines can. After it
//! reports, it writes an empty file at each path that `FAKE_HARNESS_WRITE`
//! names, separated by `:`, creating or emptying it in place. It waits as
//! many seconds as `FAKE_HARNESS_SLEEP` says, and exits with the status in
//! `FAKE_HARNESS_STATUS`, or 0. With `FAKE_HARNESS_IGNORE_TERM` set, it
//! ignores `SIGTERM`. `FAKE_HARNESS_WAIT` is how many seconds `wait`, `act`,
//! and `await` look again, or 60.
//!
//! Its prompt, the last argument, steers it too. After those writes, it
//! takes each line of the prompt that starts with a step's word, in order:
//!
//! - `put <path> <text>` puts `<text>` and a newline in the file at
//!   `<path>`, making the directories above it, and replacing what it held.
//! - `delete <path>` deletes the file at `<path>`.
//! - `commit <message>` commits every file that `put` or `delete` changed
//!   since the last commit, on top of the commit `HEAD` names in `.git`, and
//!   moves `HEAD`, or the branch it names, to the new commit. It writes the
//!   objects itself, because a guest may have no `git`, and leaves the index
//!   as it was.
//! - `mcp <name>` starts the stdio MCP server `<name>` from the file that
//!   `--mcp-config` names in its arguments, or from the project's own
//!   `.mcp.json`, as a harness would, and waits for it to exit 0. The
//!   server's output follows the report.
//! - `call <name> <tool> <arguments>` calls `<tool>` of the MCP server
//!   `<name>` from those files, at its `http://` URL, with `<arguments>`, a
//!   JSON object, and prints `called <name> <tool>` and the tool's result,
//!   as JSON on that line. It fails when the tool answers with an error,
//!   and says the error's text.
//! - `try <name> <tool> <arguments>` calls a tool as `call` does, but when
//!   the tool answers with an error, it prints that result too, and goes on.
//! - `wait <name> <tool> <arguments> holds <text>` calls a tool as `call`
//!   does, until one of the texts in its result holds `<text>`, which may
//!   hold spaces, and prints that result as `call` does. With `lacks` in
//!   place of `holds`, it calls the tool until none of them does. A result
//!   that is an error does neither. It calls the tool again for as long as
//!   `FAKE_HARNESS_WAIT` says, and then fails, and says the text and the
//!   last result. It fails at once when a call can't be made.
//! - `act <name> <window> <element> <action>` presses an element by its
//!   name, as a model would: it calls `ui_tree` of the MCP server `<name>`
//!   for the window with the ID `<window>`, and then `ui_act` with
//!   `<action>` and the ID of the first element named `<element>`, which
//!   may hold spaces. While `ui_tree` answers with an error, or the tree
//!   lacks the element, it reads the tree again, for as long as
//!   `FAKE_HARNESS_WAIT` says. It prints the result of `ui_act` as `call`
//!   does. It fails, and says why, when a call can't be made, when `ui_act`
//!   fails, or when that time passes.
//! - `session <id> <text>` appends `<text>` and a newline to the session
//!   `<id>`, in place, where the real harness keeps it, as [`steps`] says.
//! - `say <text>` appends `<text>` as a message from you to a session, in
//!   the real harness's format, where it keeps it: the session the harness
//!   resumes, or else a new one with an ID of its own, as [`steps`] says.
//! - `lock <path>` takes an exclusive `flock` on the file at `<path>`,
//!   making it and the directories above it, and holds the lock until the
//!   harness exits. It fails at once if another process holds one.
//! - `sign-in <text>` signs in with `<text>`, as the real harness does when
//!   its login flow ends, where it keeps its sign-in, as [`steps`] says.
//! - `signed-in` prints `signed in as` and what it signed in with, or fails
//!   as a real harness does when it isn't signed in.
//! - `serve <port> <text>` listens on `<port>` of the loopback, or on a free
//!   port for 0, prints `serving` and its URL, and answers one HTTP request
//!   with `<text>` and a newline. Then it prints `answered` and its URL,
//!   and goes on once the client hangs up.
//! - `await <path>` looks for a file at `<path>` until there is one, for as
//!   long as `FAKE_HARNESS_WAIT` says, and then fails. It fails at once
//!   when it can't look.
//! - `ask <text>` asks a session's client for a permission, with
//!   `session/request_permission`, which offers to allow it once or to
//!   reject it once, and prints `allowed <text>` or `rejected <text>`, as
//!   the client answers. Outside a session nothing can answer, so it
//!   prints `rejected <text>`, as a headless harness, such as Claude Code
//!   in its print mode, denies a call that needs your approval.
//! - `request <method> <params>` sends a session's client a request for
//!   `<method>` with `<params>`, a JSON value, and prints `answered`, the
//!   method, and its result, or `refused`, the method, and its error, as
//!   JSON on that line. Outside a session it fails.
//!
//! Six more tell what the harness's model did in the turn, as its transcript
//! holds it. In a session, its client hears of it. Outside one, the harness
//! keeps the turn in a file beside its session's, whose name ends in
//! `.acp.jsonl`: the prompt at the first of these steps, and the answer once
//! the turn ends, if no step failed.
//!
//! - `text <text>` says `<text>`, as the model's text.
//! - `tool <path> <title>` says that a call of a tool, titled `<title>`,
//!   completed on the file at `<path>`, which it gives as it is.
//! - `tokens <counts>` says how many tokens one request to the model took,
//!   as `ap/usage` counts them. The turn's are those of each such step.
//! - `cost <amount> <unit>` says what the session has cost so far.
//! - `model <name>` says which model took the turn. Without it, that is the
//!   model that `FAKE_HARNESS_MODEL_FILE` or `FAKE_HARNESS_MODEL` names. A
//!   session names its model as it starts, so there this does nothing.
//! - `unknown <line>` puts `<line>` in that file as it is. A session has no
//!   such file, so there this fails.
//!
//! Each path is relative to the working directory. Other lines are left
//! alone, and the first step that fails stops it with status 1.
//!
//! In a terminal, as an interactive harness is, its report has the
//! terminal's size, and before it exits it answers each line typed: `size`
//! with the size again, and anything else with the line itself, unescaped.
//! `ask <text>` asks there instead, as the harness's own interface would:
//! it writes `<text> [y/N] `, and prints `allowed <text>` when the next line
//! typed is `y`, or else `rejected <text>`. The end of input, or `exit`,
//! stops it. A line that starts with a step's word is a prompt of its own,
//! whose step it takes once it has answered.
//!
//! Started in the structured mode of the harness it stands in for, it takes
//! its prompts there instead. With Codex's `app-server` among its arguments
//! before any `--`, or with `acp` as its first argument before any `--`, it
//! speaks ACP itself, as [`session`] says, and with Claude Code's
//! `--input-format stream-json`, it speaks Claude Code's `stream-json`, as
//! [`stream`] says. Of the variables, only `FAKE_HARNESS_IGNORE_TERM`,
//! `FAKE_HARNESS_EXIT_ON_TERM`, `FAKE_HARNESS_WAIT`, `FAKE_HARNESS_MODEL_FILE`,
//! `FAKE_HARNESS_MODEL`, `FAKE_HARNESS_AUTH_METHODS`,
//! `FAKE_HARNESS_AUTH_REQUIRED`, `FAKE_HARNESS_MODES`,
//! `FAKE_HARNESS_REFUSE_MODES`, `FAKE_HARNESS_CONFIG_OPTIONS`,
//! `FAKE_HARNESS_REPLAY_DIR`, `FAKE_HARNESS_REPLAY_STALL`,
//! `FAKE_HARNESS_REPLAY_EXIT_EARLY`, `FAKE_HARNESS_STALL_MARK`,
//! `FAKE_HARNESS_LIST_PAGE_SIZE`, `FAKE_HARNESS_LIST_FILTER_CWD`,
//! `FAKE_HARNESS_ACP_SPAWN_CHILD`, `FAKE_HARNESS_ACP_WRITE_FILE`, and
//! `FAKE_HARNESS_ACP_CONNECT` steer it there. The last is a file, to which it
//! adds a line that says how a connection to its own loopback went, and then
//! one for an address on the internet.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{c_int, c_ulong};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;
use std::thread;

mod session;
mod steps;
mod stream;
use std::time::Duration;

const TIOCGWINSZ: c_ulong = 0x5413;
const SIGTERM: c_int = 15;
const SIG_IGN: usize = 1;

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn signal(signal: c_int, handler: usize) -> usize;
    fn _exit(status: c_int) -> !;
}

extern "C" fn exit_on_term(_: c_int) {
    // SAFETY: `_exit` is async-signal-safe and exits with status 0 without
    // running any non-reentrant cleanup.
    unsafe { _exit(0) };
}

fn main() -> ExitCode {
    if env::var_os("FAKE_HARNESS_IGNORE_TERM").is_some() {
        // SAFETY: ignoring a signal runs no code in this process.
        unsafe { signal(SIGTERM, SIG_IGN) };
    } else if env::var_os("FAKE_HARNESS_EXIT_ON_TERM").is_some() {
        // SAFETY: `exit_on_term` only calls async-signal-safe `_exit`.
        unsafe { signal(SIGTERM, exit_on_term as *const () as usize) };
    }
    let arguments: Vec<String> = env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    match structured(&arguments) {
        Some(Structured::Acp) => {
            session::serve(&arguments);
            return ExitCode::SUCCESS;
        }
        Some(Structured::StreamJson) => {
            stream::serve(&arguments);
            return ExitCode::SUCCESS;
        }
        None => {}
    }
    let terminal = io::stdin().is_terminal();
    println!("{}", report(&arguments, None));
    let mut turns = steps::Printing::default();
    if terminal {
        answer(&arguments, &mut turns);
    }
    let writes = env::var_os("FAKE_HARNESS_WRITE").unwrap_or_default();
    for path in env::split_paths(&writes).filter(|path| !path.as_os_str().is_empty()) {
        if let Err(e) = fs::write(&path, "") {
            eprintln!("fake-harness: couldn't write {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    }
    if let Some(prompt) = arguments.last()
        && let Err(e) = turns.turn(prompt, &arguments)
    {
        eprintln!("fake-harness: {e}");
        return ExitCode::FAILURE;
    }
    if let Ok(seconds) = env::var("FAKE_HARNESS_SLEEP") {
        let Ok(seconds) = seconds.parse() else {
            eprintln!("fake-harness: FAKE_HARNESS_SLEEP isn't a number of seconds: {seconds}");
            return ExitCode::FAILURE;
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "a test asks the fake harness to run this long, as a harness at work does"
        )]
        thread::sleep(Duration::from_secs(seconds));
    }
    match env::var("FAKE_HARNESS_STATUS") {
        Err(_) => ExitCode::SUCCESS,
        Ok(status) => match status.parse::<u8>() {
            Ok(status) => ExitCode::from(status),
            Err(_) => {
                eprintln!("fake-harness: FAKE_HARNESS_STATUS isn't 0 to 255: {status}");
                ExitCode::FAILURE
            }
        },
    }
}

/// A harness's structured mode, by what it speaks.
enum Structured {
    /// Codex's `app-server`.
    Acp,
    /// Claude Code's `--input-format stream-json`.
    StreamJson,
}

/// The model a session reports, if configured: the contents of
/// `FAKE_HARNESS_MODEL_FILE` (with one trailing newline stripped, so internal
/// newlines and spaces stay intact), or else `FAKE_HARNESS_MODEL`.
pub(crate) fn reported_model() -> Option<String> {
    if let Some(path) = env::var_os("FAKE_HARNESS_MODEL_FILE") {
        let text = fs::read_to_string(path).ok()?;
        let model = text.strip_suffix('\n').unwrap_or(&text);
        return Some(model.to_owned());
    }
    env::var("FAKE_HARNESS_MODEL").ok()
}

/// The structured mode that `arguments` start the harness it stands in for
/// in, by what they hold before any `--`.
fn structured(arguments: &[String]) -> Option<Structured> {
    let options = arguments.split(|argument| argument == "--").next();
    let options = options.unwrap_or_default();
    if options.iter().any(|option| option == "app-server")
        || options.first().is_some_and(|option| option == "acp")
    {
        return Some(Structured::Acp);
    }
    (options.windows(2))
        .any(|pair| pair[0] == "--input-format" && pair[1] == "stream-json")
        .then_some(Structured::StreamJson)
}

/// What the harness can see, as one line of JSON: its `arguments`, working
/// directory, environment, files, network, the `prompt` of its turn, or
/// `null` outside a turn, sessions, terminal, and user.
fn report(arguments: &[String], prompt: Option<&str>) -> String {
    let environment: BTreeMap<String, String> = env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let environment: Vec<String> = environment
        .iter()
        .map(|(key, value)| format!("{}:{}", quote(key), quote(value)))
        .collect();
    let mut files = Vec::new();
    list_files(Path::new("."), "", &mut files);
    files.sort();
    let directory = env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    // The conversation history, by path below where the harness keeps it,
    // with what each file holds.
    let history = steps::history();
    let mut sessions = Vec::new();
    list_files(&history, "", &mut sessions);
    sessions.sort();
    let sessions: Vec<String> = (sessions.iter())
        .map(|path| {
            let held = fs::read_to_string(history.join(path)).unwrap_or_default();
            format!("{}:{}", quote(path), quote(&held))
        })
        .collect();
    let size = if io::stdin().is_terminal() {
        quote(&size())
    } else {
        "null".to_string()
    };
    let prompt = prompt.map_or_else(|| "null".to_string(), quote);
    format!(
        "{{\"arguments\":{},\"directory\":{},\"environment\":{{{}}},\"files\":{},\"network\":{{\"interfaces\":{},\"resolvers\":{}}},\"prompt\":{prompt},\"sessions\":{{{}}},\"terminal\":{size},\"user\":{}}}",
        array(arguments),
        quote(&directory),
        environment.join(","),
        array(&files),
        array(&interfaces()),
        array(&resolvers()),
        sessions.join(","),
        quote(&user()),
    )
}

/// Answers each line typed, until `exit` or the end of input. `ask <text>`
/// asks on the terminal, and the next line typed answers it. The steps of any
/// other line are one of the harness's `turns`.
fn answer(arguments: &[String], turns: &mut steps::Printing) {
    let mut stdout = io::stdout();
    let mut lines = io::stdin().lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let line = line.trim_end_matches('\r');
        let mut prompt = None;
        let answer = match line {
            "exit" => return,
            "size" => format!("size {}", size()),
            line => match line.strip_prefix("ask ").filter(|text| !text.is_empty()) {
                Some(text) => {
                    let _ = write!(stdout, "{text} [y/N] ");
                    let _ = stdout.flush();
                    let Some(Ok(reply)) = lines.next() else {
                        return;
                    };
                    match reply.trim_end_matches('\r') {
                        "y" => format!("allowed {text}"),
                        _ => format!("rejected {text}"),
                    }
                }
                None => {
                    prompt = Some(line);
                    format!("typed {line}")
                }
            },
        };
        let _ = writeln!(stdout, "{answer}");
        if let Some(Err(e)) = prompt.map(|prompt| turns.turn(prompt, arguments)) {
            let _ = writeln!(stdout, "couldn't: {e}");
        }
        let _ = stdout.flush();
    }
}

/// The size of the terminal on standard input, as `<rows>x<columns>`.
fn size() -> String {
    let mut window = [0u16; 4];
    // SAFETY: `TIOCGWINSZ` writes one `struct winsize`, four `u16`s, through
    // this pointer, which is valid for the whole call.
    if unsafe { ioctl(0, TIOCGWINSZ, window.as_mut_ptr()) } != 0 {
        return "unknown".to_string();
    }
    format!("{}x{}", window[0], window[1])
}

/// The name `/etc/passwd` gives this process's effective user, or its uid if
/// it has none there.
fn user() -> String {
    let uid = fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|ids| ids.split_whitespace().nth(1).map(str::to_string))
        .unwrap_or_default();
    fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .find_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            (fields.nth(1)? == uid).then(|| name.to_string())
        })
        .unwrap_or(uid)
}

/// Every file below `directory`, without following symlinks. What can't be
/// read is left out, because the view from inside the guest is the point.
fn list_files(directory: &Path, prefix: &str, files: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = format!("{prefix}{}", entry.file_name().to_string_lossy());
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                list_files(&entry.path(), &format!("{path}/"), files);
            }
            Ok(_) => files.push(path),
            Err(_) => {}
        }
    }
}

fn interfaces() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/net")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn resolvers() -> Vec<String> {
    fs::read_to_string("/etc/resolv.conf")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("nameserver"))
        .map(|address| address.trim().to_string())
        .collect()
}

fn array(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| quote(item)).collect();
    format!("[{}]", quoted.join(","))
}

fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
