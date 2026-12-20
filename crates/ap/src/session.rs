//! A session's run, as SPEC.md's `Sessions` says, behind the control API's
//! [`Run`] trait.
//!
//! [`start`] starts `ap` again as [`PROGRAM`], the session process, which
//! starts the run as `ap run` does, with no terminal and no prompt, and in
//! the harness's structured mode. It holds the run as `ap run` does, so the
//! run's socket takes `ap exec`, `ap stop`, and `ap attach`, and it writes
//! the session's log, as [`Transcript`] makes it, and sends each `ap attach`
//! what it adds there.
//!
//! The two processes speak in messages framed as a run's processes frame
//! theirs, on the session process's standard input and output. It first
//! sends that the run started, with the run's name, the `POLICY` approved
//! for its image, and its shares, or why it started nothing. Then it sends
//! each of the harness's ACP messages and each call of an agent that its
//! guest makes, and last, how the run ended. The other way go the client's
//! ACP messages for the harness, the answer to each call, and a stop. The
//! end of its input stops the run too, so a client that dies leaves no VM
//! running.
//!
//! A run that an agent called is a session whose client is the `ap` process
//! of its chain's first run, which answers its calls, and asks you its
//! questions, as [`control::calls`] says. Its session process gets the
//! chain, the names of the runs from the first one down to its caller.
//!
//! The session process asks the client `ap`'s own questions among the
//! harness's messages, as [`Question`]s, by SPEC.md's Questions section,
//! and takes their answers out of what goes to the harness. When its run is
//! a chain's first, a called run's questions are among them. A run whose
//! shares need approval sends that it started before its VM starts, and
//! asks in its first turn.

use std::ffi::OsStr;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

use acp::{
    Answer, Content, Error, Id, Message, Method, Notification, OptionKind, Outcome,
    PermissionOption, Request, RequestPermission, Resource, SessionUpdate, ToolCallUpdate,
    ToolStatus,
};
use agentfile::{Grants, Harness, Network, Policy, Sign};
use control::{Received, Run, Share, Start, Started};

use crate::filter::Filter;
use crate::lock::{MAX_MODEL_BYTES, ModelRecord, is_valid_model, record_model};
use crate::runs::{self, ACP, ANSWER, End, FromRun, REFUSED, STARTED, STOP};

/// The `argv[0]` that starts `ap` as a session process, whose arguments are
/// the agent, the client's `cwd`, [`SHARED`] or [`UNSHARED`], the chain,
/// then each network rule. The chain is its runs' names, each followed by a
/// [`CHAIN_SEPARATOR`] but the last, or [`NO_CHAIN`] for a first run.
pub const PROGRAM: &str = "ap-session";
/// The argument that shares the client's `cwd`.
pub const SHARED: &str = "share";
/// The argument that leaves the client's `cwd` unshared.
pub const UNSHARED: &str = "-";
/// The chain of a session that no agent called. No run's name is this.
pub const NO_CHAIN: &str = "-";
/// What separates the names in the chain. No run's name holds it.
pub const CHAIN_SEPARATOR: char = ',';

/// The most tool calls a session's log keeps open, and the most bytes their
/// IDs and titles hold. Past either, the oldest one's line is written as it
/// stands, so a guest that starts calls without end, or with long titles,
/// holds a bounded amount of your host's memory.
const MOST_OPEN: usize = 256;
const MOST_HELD: usize = 1 << 20;

/// A session's run, which the session process holds.
pub struct Session {
    process: Child,
    input: Mutex<Option<ChildStdin>>,
    output: Mutex<Output>,
}

/// What the session process sends, until the run has ended, and then why.
enum Output {
    Reading(BufReader<ChildStdout>),
    Ended(String),
}

/// Starts the run that `start` asks for, with `command`, which runs `ap`,
/// and returns once it has started, or with the error that answers the
/// session's `session/new`: [`Error::INVALID_PARAMS`] for a session that
/// `ap run` would refuse, and [`Error::INTERNAL`] for a run that couldn't
/// start. Either way, nothing of it is left running.
pub fn start(mut command: Command, start: &Start) -> Result<Started<Session>, Error> {
    command
        .arg0(PROGRAM)
        .arg(&start.agent)
        .arg(&start.cwd)
        .arg(if start.share { SHARED } else { UNSHARED })
        .arg(match start.chain.is_empty() {
            true => NO_CHAIN.to_owned(),
            false => start.chain.join(&CHAIN_SEPARATOR.to_string()),
        })
        .args(&start.network)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut process = command
        .spawn()
        .map_err(|error| failed(format!("can't start the session's run: {error}")))?;
    let (Some(input), Some(stdout)) = (process.stdin.take(), process.stdout.take()) else {
        let _ = process.kill();
        let _ = process.wait();
        return Err(failed("can't start the session's run".to_owned()));
    };
    let mut stdout = BufReader::new(stdout);
    let started = match runs::read_frame(&mut stdout) {
        Ok(Some((STARTED, body))) => read_started(&body),
        Ok(Some((REFUSED, why))) => {
            let why = agentfile::printable(&String::from_utf8_lossy(&why));
            Err(error(Error::INVALID_PARAMS, why))
        }
        Ok(Some((tag, body))) => Err(failed(ended(runs::from_run(tag, body).map(Some)))),
        Ok(None) | Err(_) => Err(failed(
            "the session's process ended before its run started".to_owned(),
        )),
    };
    let session = Session {
        process,
        input: Mutex::new(Some(input)),
        output: Mutex::new(Output::Reading(stdout)),
    };
    // Dropped, a session that didn't start leaves nothing running.
    let (name, policy, shares) = started?;
    Ok(Started {
        name,
        shares,
        policy,
        run: session,
    })
}

/// The run's name, its `POLICY`, and its shares, from the body of a
/// [`STARTED`] message, as [`started`] writes them.
fn read_started(body: &[u8]) -> Result<(String, Policy, Vec<Share>), Error> {
    let malformed = || failed("the session's process sent a malformed message".to_owned());
    let body = body.strip_suffix(&[0]).ok_or_else(malformed)?;
    let mut parts = body.split(|byte| *byte == 0);
    let name = parts.next().ok_or_else(malformed)?;
    let name = String::from_utf8(name.to_vec()).map_err(|_| malformed())?;
    let policy = parts.next().and_then(read_policy).ok_or_else(malformed)?;
    let paths: Vec<PathBuf> = parts
        .map(|part| PathBuf::from(OsStr::from_bytes(part)))
        .collect();
    let (pairs, rest) = paths.as_chunks::<2>();
    if !rest.is_empty() || paths.iter().any(|path| !path.is_absolute()) {
        return Err(malformed());
    }
    let shares = (pairs.iter())
        .map(|[guest, host]| Share {
            guest: guest.clone(),
            host: host.clone(),
        })
        .collect();
    Ok((name, policy, shares))
}

/// The body of a [`STARTED`] message: the run's `name`, its `policy`, as
/// [`policy_text`] writes it, then the guest and the host path of each of
/// `shares`, each ended by a NUL, which no name, policy, or path holds.
fn started(name: &str, policy: &Policy, shares: &[Share]) -> Vec<u8> {
    let mut body = name.as_bytes().to_vec();
    body.push(0);
    body.extend_from_slice(policy_text(policy).as_bytes());
    body.push(0);
    for share in shares {
        for path in [&share.guest, &share.host] {
            body.extend_from_slice(path.as_os_str().as_bytes());
            body.push(0);
        }
    }
    body
}

/// `policy` as the text of grants that hold no other, as
/// [`agentfile::Grants`] writes them. Read back, its rules are sorted and
/// hold no duplicate, which changes nothing that they allow.
fn policy_text(policy: &Policy) -> String {
    let grants = Grants {
        harness: None,
        provider: None,
        paths: Vec::new(),
        variables: Vec::new(),
        secrets: Vec::new(),
        seals: Vec::new(),
        auth: None,
        credentials: Vec::new(),
        network: Network {
            default: Sign::Deny,
            rules: Vec::new(),
        },
        policy: policy.clone(),
    };
    grants.to_string()
}

/// The `POLICY` of the grants in `text`, as [`policy_text`] writes them.
/// Any other grant in `text` is left out.
fn read_policy(text: &[u8]) -> Option<Policy> {
    let grants: Grants = std::str::from_utf8(text).ok()?.parse().ok()?;
    Some(grants.policy)
}

/// What the session process first sends to [`start`]. Then it sends each
/// of the harness's messages, each call of an agent, and how the run ended,
/// as the run process sends them to `ap run`, with [`runs::send_to_exec`].
pub enum ToClient<'a> {
    /// The run started, with this name, the `POLICY` approved for its
    /// image, and these shares.
    Started(&'a str, &'a Policy, &'a [Share]),
    /// `ap run` would refuse the session, for this reason.
    Refused(&'a str),
}

impl ToClient<'_> {
    /// Sends the message, in one write.
    pub fn send(&self, output: &mut impl Write) -> io::Result<()> {
        let mut message = Vec::new();
        match self {
            ToClient::Started(name, policy, shares) => {
                runs::push_frame(&mut message, STARTED, &started(name, policy, shares));
            }
            ToClient::Refused(why) => runs::push_frame(&mut message, REFUSED, why.as_bytes()),
        }
        output.write_all(&message)
    }
}

/// Why the run ended, from what the session process sent in place of one
/// of the harness's messages.
fn ended(sent: io::Result<Option<FromRun>>) -> String {
    match sent {
        Ok(Some(FromRun::End(End::Exited(status)))) => {
            format!("the harness exited with status {status}")
        }
        Ok(Some(FromRun::End(End::Failed(_, why)))) => why,
        Ok(None) => "the session's process ended before its run did".to_owned(),
        Ok(Some(_)) | Err(_) => "the session's process sent a malformed message".to_owned(),
    }
}

/// What [`Session`] sends the session process.
pub enum FromClient {
    /// An ACP message for the harness.
    Acp(Vec<u8>),
    /// The answer to the guest's call of an agent with this id: the frames
    /// that the guest gets.
    Answer(u32, Vec<u8>),
    /// A stop.
    Stop,
}

impl FromClient {
    /// The next message on `input`, or `None` at its end, or at anything
    /// that isn't one of these.
    pub fn read(input: &mut impl Read) -> Option<FromClient> {
        match runs::read_frame(input) {
            Ok(Some((ACP, message))) => Some(FromClient::Acp(message)),
            Ok(Some((ANSWER, body))) => {
                let (id, frames) = runs::read_answer(&body)?;
                Some(FromClient::Answer(id, frames.to_vec()))
            }
            Ok(Some((STOP, body))) if body.is_empty() => Some(FromClient::Stop),
            _ => None,
        }
    }
}

/// A question that `ap` asks a session's client itself. The IDs of its
/// request and of its tool call are random, so the guest can't answer it, or
/// change what the client shows of it with an update.
pub struct Question {
    id: String,
}

/// The ID of the option of [`Question::yes_and_no`] that says yes.
pub(crate) const YES: &str = "yes";

impl Question {
    /// Asks the client of the session `session_id` about `title`, with
    /// `random` in its IDs, and `options`. Returns the question, and the
    /// message that asks it, unless the message is too long to send.
    pub fn new(
        session_id: &str,
        title: String,
        options: Vec<PermissionOption>,
        random: &str,
    ) -> Option<(Question, Vec<u8>)> {
        let id = format!("ap-{random}");
        let request = Request::RequestPermission(RequestPermission {
            session_id: session_id.to_owned(),
            tool_call: ToolCallUpdate {
                id: id.clone(),
                title: Some(title),
                ..ToolCallUpdate::default()
            },
            options,
        });
        let message = Message::Request {
            id: Id::String(id.clone()),
            request,
        };
        let message = message.write().ok()?.into_bytes();
        Some((Question { id }, message))
    }

    /// The options of a question that says yes or no: yes as an option of
    /// the kind `allow`, and no as `reject_once`.
    pub fn yes_and_no(allow: OptionKind) -> Vec<PermissionOption> {
        let option = |id: &str, name: &str, kind| PermissionOption {
            id: id.to_owned(),
            name: name.to_owned(),
            kind,
        };
        vec![
            option(YES, "Yes", allow),
            option("no", "No", OptionKind::RejectOnce),
        ]
    }

    /// Whether `message`, from the client, answers the question, and if it
    /// does, what it chose. An answer that isn't an outcome, such as an
    /// error, is `cancelled`.
    pub fn outcome(&self, message: &[u8]) -> Option<Outcome> {
        let Ok(Message::Response {
            id: Id::String(id),
            result,
        }) = acp::read(message)
        else {
            return None;
        };
        if id != self.id {
            return None;
        }
        let answer = result.map(|result| Answer::read(Method::RequestPermission, &result));
        match answer {
            Ok(Ok(Answer::RequestPermission(chosen))) => Some(chosen),
            _ => Some(Outcome::Cancelled),
        }
    }

    /// Whether `message`, from the client, answers a question of
    /// [`Question::yes_and_no`], and if it does, whether it says yes. Any
    /// answer but the yes option, such as `cancelled`, or an error, says no.
    pub fn answer(&self, message: &[u8]) -> Option<bool> {
        Some(self.outcome(message)? == Outcome::Selected(YES.to_owned()))
    }
}

fn error(code: i32, message: String) -> Error {
    Error {
        code,
        message,
        data: None,
    }
}

fn failed(message: String) -> Error {
    error(Error::INTERNAL, message)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    /// Sends the session process a message with `send`, unless it is gone.
    fn send_message(&self, send: impl FnOnce(&mut ChildStdin) -> io::Result<()>) {
        if let Some(input) = lock(&self.input).as_mut() {
            // A process that is gone has ended its run, which says why.
            let _ = send(input);
        }
    }
}

impl Run for Session {
    fn send(&self, line: &str) {
        self.send_message(|input| runs::send_acp(input, line.as_bytes()));
    }

    fn receive(&self) -> Result<Received, String> {
        let mut output = lock(&self.output);
        let sent = match &mut *output {
            Output::Reading(stdout) => runs::read_from_run(stdout),
            Output::Ended(why) => return Err(why.clone()),
        };
        match sent {
            Ok(Some(FromRun::Acp(message))) => return Ok(Received::Acp(message)),
            Ok(Some(FromRun::Call(id, call))) => return Ok(Received::Call(id, call)),
            _ => {}
        }
        let why = ended(sent);
        // What the process sends from here goes nowhere, and never waits.
        *output = Output::Ended(why.clone());
        Err(why)
    }

    fn answer(&self, id: u32, frames: &[u8]) {
        self.send_message(|input| runs::send_answer(input, id, frames));
    }

    fn stop(&self) {
        self.send_message(runs::send_stop);
    }
}

impl Drop for Session {
    /// Ends the session process's input, which stops a run that hasn't
    /// ended, and its output, so that it never waits to send, and waits for
    /// the process to exit.
    fn drop(&mut self) {
        drop(lock(&self.input).take());
        *lock(&self.output) = Output::Ended(String::new());
        let _ = self.process.wait();
    }
}

/// Records or compares the first model a session's harness reports against
/// `Agentfile.lock` in the directory the agent was built from, once per run.
pub struct ModelRecorder {
    run: String,
    lockfile: Option<PathBuf>,
    harness: Harness,
    configured: Option<String>,
    handled: bool,
}

impl ModelRecorder {
    /// A recorder for the run `run` of an agent built from `directory` with
    /// `harness` and `configured` (from `MODEL`, or `None` for none).
    pub fn new(
        run: String,
        directory: &Path,
        harness: Harness,
        configured: Option<String>,
    ) -> Self {
        let lockfile =
            (!directory.as_os_str().is_empty()).then(|| directory.join("Agentfile.lock"));
        Self {
            run,
            lockfile,
            harness,
            configured,
            handled: false,
        }
    }

    /// Handles a raw model report from the guest, returning the one-line
    /// message to write to standard error, if any. Only the first report of
    /// the run is acted on.
    pub fn report(&mut self, raw: &[u8]) -> Option<String> {
        if self.handled {
            return None;
        }
        self.handled = true;
        let reported = match std::str::from_utf8(raw) {
            Ok(reported) if is_valid_model(reported) => reported,
            _ => return Some(self.invalid_message(raw)),
        };
        let lockfile = self.lockfile.as_deref()?;
        match record_model(lockfile, self.harness, self.configured.as_deref(), reported) {
            Ok(ModelRecord::Recorded) => {
                let path = agentfile::printable(&lockfile.display().to_string());
                Some(format!(
                    "ap: run {} recorded model {reported} in {path}",
                    self.run
                ))
            }
            Ok(ModelRecord::Differs { locked }) => Some(format!(
                "ap: run {} reported model {reported}, which differs from {locked} in Agentfile.lock; run `ap update` to record the new model",
                self.run
            )),
            Ok(ModelRecord::Missing | ModelRecord::Unmatched | ModelRecord::Unchanged) => None,
            Err(error) => {
                let why = agentfile::printable(&error.to_string());
                Some(format!(
                    "ap: run {} couldn't update Agentfile.lock: {why}",
                    self.run
                ))
            }
        }
    }

    fn invalid_message(&self, raw: &[u8]) -> String {
        let lossy = String::from_utf8_lossy(raw);
        if raw.len() > MAX_MODEL_BYTES {
            let preview: String = lossy.chars().take(64).collect();
            let shown = agentfile::printable(&preview);
            format!(
                "ap: run {} reported an invalid model `{shown}...` ({} bytes; must be 1 to {MAX_MODEL_BYTES} bytes of printable ASCII with no space)",
                self.run,
                raw.len(),
            )
        } else {
            let shown = agentfile::printable(&lossy);
            format!(
                "ap: run {} reported an invalid model `{shown}` (must be 1 to {MAX_MODEL_BYTES} bytes of printable ASCII with no space)",
                self.run,
            )
        }
    }
}

/// A session's log, as SPEC.md's `ap logs` says: each turn's prompt, with
/// each of its lines started by `> `, then the agent's text, and a line for
/// each tool call, `tool: <title> (<status>)`. A call's line comes once its
/// status is `completed` or `failed`, or with the status it has when its
/// turn, or the run, ends. Each method returns what to add to the log.
///
/// The agent chose its text and each title, and the client the prompt, so
/// none of it can drive the terminal that `ap logs` writes to: the text and
/// the prompt are filtered as a run's output is, and each title is escaped
/// as `ap logs` escapes a name.
pub struct Transcript {
    /// The calls without their line yet, by ID, with each one's title and
    /// status, the oldest first.
    open: Vec<(String, String, ToolStatus)>,
    text: Filter,
    /// Whether the log is empty, or ends a line.
    at_line_start: bool,
}

impl Default for Transcript {
    fn default() -> Self {
        Transcript {
            open: Vec::new(),
            text: Filter::default(),
            at_line_start: true,
        }
    }
}

impl Transcript {
    /// What a message from the client adds: a prompt.
    pub fn from_client(&mut self, message: &[u8]) -> Vec<u8> {
        let Ok(Message::Request {
            request: Request::Prompt { prompt, .. },
            ..
        }) = acp::read(message)
        else {
            return Vec::new();
        };
        let parts: Vec<&str> = (prompt.iter())
            .map(|content| match content {
                Content::Text(text) => text.as_str(),
                Content::Link { uri, .. } => uri.as_str(),
                Content::Resource(Resource::Text { uri, .. } | Resource::Blob { uri, .. }) => {
                    uri.as_str()
                }
            })
            .collect();
        // Each prompt gets a filter of its own, so that nothing it left
        // unfinished reaches the next part of the log.
        let text = Filter::default().push(parts.join("\n").as_bytes());
        let text = text.strip_suffix(b"\n").unwrap_or(&text);
        let mut added = self.line_start();
        for line in text.split(|byte| *byte == b'\n') {
            added.extend_from_slice(b"> ");
            added.extend_from_slice(line);
            added.push(b'\n');
        }
        added
    }

    /// What a message from the guest adds: the agent's text, and a tool
    /// call's line. The answer to a prompt ends its turn.
    pub fn from_guest(&mut self, message: &[u8]) -> Vec<u8> {
        let update = match acp::read(message) {
            Ok(Message::Notification(Notification::Update { update, .. })) => update,
            Ok(Message::Response { .. }) => return self.end(),
            _ => return Vec::new(),
        };
        match update {
            SessionUpdate::AgentMessage(Content::Text(text)) => {
                let added = self.text.push(text.as_bytes());
                if let Some(last) = added.last() {
                    self.at_line_start = *last == b'\n';
                }
                added
            }
            SessionUpdate::ToolCall(call) => {
                self.call(call.id, Some(call.title), Some(call.status))
            }
            SessionUpdate::ToolCallUpdate(update) => {
                self.call(update.id, update.title, update.status)
            }
            _ => Vec::new(),
        }
    }

    /// What the end of a turn, or of the run, adds: the line of each call
    /// still open, with the status it has.
    pub fn end(&mut self) -> Vec<u8> {
        let mut added = Vec::new();
        for (_, title, status) in std::mem::take(&mut self.open) {
            added.extend(self.line(&title, status));
        }
        added
    }

    /// What a call's start or its update adds: its line, once its status
    /// is `completed` or `failed`, if it has a title.
    fn call(&mut self, id: String, title: Option<String>, status: Option<ToolStatus>) -> Vec<u8> {
        let at = self.open.iter().position(|(open, ..)| *open == id);
        let (title, status) = match at {
            Some(at) => {
                let (_, held, was) = self.open.remove(at);
                (title.unwrap_or(held), status.unwrap_or(was))
            }
            None => match title {
                Some(title) => (title, status.unwrap_or(ToolStatus::Pending)),
                None => return Vec::new(),
            },
        };
        if matches!(status, ToolStatus::Completed | ToolStatus::Failed) {
            return self.line(&title, status);
        }
        self.open.push((id, title, status));
        let held = |open: &[(String, String, ToolStatus)]| -> usize {
            (open.iter())
                .map(|(id, title, _)| id.len() + title.len())
                .sum()
        };
        let mut added = Vec::new();
        while self.open.len() > MOST_OPEN || held(&self.open) > MOST_HELD {
            let (_, oldest, was) = self.open.remove(0);
            added.extend(self.line(&oldest, was));
        }
        added
    }

    fn line(&mut self, title: &str, status: ToolStatus) -> Vec<u8> {
        let mut added = self.line_start();
        let title = agentfile::printable(title);
        added.extend_from_slice(format!("tool: {title} ({})\n", status.name()).as_bytes());
        added
    }

    /// A line feed if the log doesn't end a line, so that what comes next
    /// starts one.
    fn line_start(&mut self) -> Vec<u8> {
        let added = match self.at_line_start {
            true => Vec::new(),
            false => b"\n".to_vec(),
        };
        self.at_line_start = true;
        added
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(text: &str) -> Vec<u8> {
        let prompt = Message::Request {
            id: acp::Id::Number(1),
            request: Request::Prompt {
                session_id: "s".to_owned(),
                prompt: vec![Content::Text(text.to_owned())],
            },
        };
        prompt.write().unwrap().into_bytes()
    }

    fn update(update: SessionUpdate) -> Vec<u8> {
        let update = Notification::Update {
            session_id: "s".to_owned(),
            update,
        };
        Message::Notification(update).write().unwrap().into_bytes()
    }

    fn text(text: &str) -> Vec<u8> {
        update(SessionUpdate::AgentMessage(Content::Text(text.to_owned())))
    }

    fn call(id: &str, title: &str, status: ToolStatus) -> Vec<u8> {
        update(SessionUpdate::ToolCall(acp::ToolCall {
            id: id.to_owned(),
            title: title.to_owned(),
            kind: acp::ToolKind::Other,
            status,
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
        }))
    }

    fn call_update(id: &str, status: ToolStatus) -> Vec<u8> {
        update(SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate {
            id: id.to_owned(),
            status: Some(status),
            ..acp::ToolCallUpdate::default()
        }))
    }

    fn answer() -> Vec<u8> {
        let answer = Message::Response {
            id: acp::Id::Number(1),
            result: Ok(acp::Answer::Prompt {
                stop_reason: acp::StopReason::EndTurn,
            }
            .value()),
        };
        answer.write().unwrap().into_bytes()
    }

    /// Writes what each message adds, from the client when it says so.
    fn log(messages: &[(bool, Vec<u8>)]) -> String {
        let mut transcript = Transcript::default();
        let mut log = Vec::new();
        for (client, message) in messages {
            log.extend(match client {
                true => transcript.from_client(message),
                false => transcript.from_guest(message),
            });
        }
        log.extend(transcript.end());
        String::from_utf8(log).unwrap()
    }

    // spec(ap logs): A session's log holds each turn's prompt, with each of its lines started by `> `, then the agent's text, and a line for each tool call, which reads `tool: <title> (<status>)` with the call's last status in ACP's words, such as `completed`.
    #[test]
    fn a_session_s_log_holds_each_prompt_the_agent_s_text_and_each_tool_call() {
        let logged = log(&[
            (true, prompt("Look around.\nThen say so.")),
            (false, text("Looking")),
            (false, call("1", "ls", ToolStatus::Pending)),
            (false, call_update("1", ToolStatus::InProgress)),
            (false, call_update("1", ToolStatus::Completed)),
            (false, text("I see a file.\n")),
            (false, call("2", "cat file", ToolStatus::InProgress)),
            (false, answer()),
            (true, prompt("Again.")),
            (false, call("3", "rm file", ToolStatus::Failed)),
        ]);
        assert_eq!(
            logged,
            "> Look around.\n> Then say so.\nLooking\ntool: ls (completed)\n\
             I see a file.\ntool: cat file (in_progress)\n> Again.\ntool: rm file (failed)\n"
        );
    }

    #[test]
    fn a_call_still_open_when_the_run_ends_shows_its_status_then() {
        let logged = log(&[
            (true, prompt("Wait.")),
            (false, call("1", "wait", ToolStatus::InProgress)),
        ]);
        assert_eq!(logged, "> Wait.\ntool: wait (in_progress)\n");
    }

    #[test]
    fn nothing_the_agent_or_the_client_chose_drives_the_terminal() {
        let logged = log(&[
            (true, prompt("copy \x1b]52;c;aGk=\x07this")),
            (false, text("text \x1b]52;c;aGk=\x07here\n")),
            (
                false,
                call("1", "a\x1b[2Jb\u{202e}c", ToolStatus::Completed),
            ),
        ]);
        assert!(!logged.contains("\x1b]52"), "{logged:?}");
        assert!(!logged.contains('\u{202e}'), "{logged:?}");
        assert!(
            logged.contains("tool: a\\u{1b}[2Jb\\u{202e}c (completed)"),
            "{logged:?}"
        );
    }

    #[test]
    fn a_guest_that_opens_calls_without_end_holds_a_bounded_number() {
        let mut transcript = Transcript::default();
        let mut log = Vec::new();
        for id in 0..=MOST_OPEN {
            let started = call(
                &id.to_string(),
                &format!("call {id}"),
                ToolStatus::InProgress,
            );
            log.extend(transcript.from_guest(&started));
        }
        assert_eq!(transcript.open.len(), MOST_OPEN);
        assert_eq!(
            String::from_utf8(log).unwrap(),
            "tool: call 0 (in_progress)\n"
        );
    }

    #[test]
    fn a_guest_that_opens_calls_with_long_titles_holds_a_bounded_number_of_bytes() {
        let mut transcript = Transcript::default();
        // Two calls' one-byte IDs and these titles make the most.
        let title = "x".repeat(MOST_HELD / 2 - 1);
        let mut log = Vec::new();
        for id in 0..3 {
            let started = call(&id.to_string(), &title, ToolStatus::InProgress);
            log.extend(transcript.from_guest(&started));
        }
        // The third call makes more than the most, so the first call's line
        // is written.
        assert_eq!(transcript.open.len(), 2);
        assert_eq!(log, format!("tool: {title} (in_progress)\n").into_bytes());
        // A call longer than the most alone is written at once.
        let longer = "y".repeat(MOST_HELD + 1);
        let started = call("3", &longer, ToolStatus::InProgress);
        assert!(
            transcript
                .from_guest(&started)
                .ends_with(b"y (in_progress)\n")
        );
        assert!(transcript.open.is_empty());
    }

    // spec(ap logs): A link or a file in a session's prompt shows in its log as its URI, on a line of its own.
    #[test]
    fn a_link_or_a_file_in_a_prompt_shows_as_its_uri() {
        let prompt = Message::Request {
            id: acp::Id::Number(1),
            request: Request::Prompt {
                session_id: "s".to_owned(),
                prompt: vec![
                    Content::Text("Read these.".to_owned()),
                    Content::Link {
                        uri: "file:///a".to_owned(),
                        name: "a".to_owned(),
                        mime_type: None,
                        size: None,
                    },
                    Content::Resource(Resource::Text {
                        uri: "file:///b".to_owned(),
                        text: "held".to_owned(),
                        mime_type: None,
                    }),
                ],
            },
        };
        let prompt = prompt.write().unwrap().into_bytes();
        assert_eq!(
            log(&[(true, prompt)]),
            "> Read these.\n> file:///a\n> file:///b\n"
        );
    }

    #[test]
    fn a_started_message_holds_the_name_and_each_share() {
        let share = |guest: &str, host: &str| Share {
            guest: PathBuf::from(guest),
            host: PathBuf::from(host),
        };
        let shares = [
            share("/home/agent/project", "/src/project"),
            share("/home/agent/notes.txt", "/src/notes.txt"),
        ];
        let policy = Policy {
            default: Sign::Deny,
            rules: vec![
                (Sign::Allow, "helper".to_owned()),
                (Sign::Deny, "other".to_owned()),
            ],
        };
        let (name, read_policy, read) =
            read_started(&started("agent-1", &policy, &shares)).unwrap();
        assert_eq!(name, "agent-1");
        assert_eq!(read_policy, policy);
        assert_eq!(read, shares);
        let none = Policy {
            default: Sign::Allow,
            rules: Vec::new(),
        };
        let (_, read_policy, read) = read_started(&started("agent-1", &none, &[])).unwrap();
        let with = |rest: &[u8]| [&started("agent-1", &none, &[])[..], rest].concat();
        assert_eq!((read_policy, read), (none.clone(), Vec::new()));
        assert!(read_started(&with(b"/home/agent\0")).is_err());
        assert!(read_started(&with(b"/home/agent\0\0")).is_err());
        assert!(read_started(b"agent-1\0/home/agent\0/home/agent\0").is_err());
        assert!(read_started(b"agent-1\0NETWORK -\nPOLICY -\nPOLICY +helper\n\0").is_ok());
        assert!(read_started(b"agent-1\0NETWORK -\nPOLICY -\nPOLICY +Helper\n\0").is_err());
        assert!(read_started(b"agent-1\0").is_err());
        assert!(read_started(b"agent-1").is_err());
    }

    #[test]
    fn a_question_offers_yes_and_no_with_its_ids_from_the_random_part() {
        let title = "ap: open in your browser? https://example.com/".to_owned();
        let yes_and_no = Question::yes_and_no(OptionKind::AllowOnce);
        let (_, message) = Question::new("agent-1", title.clone(), yes_and_no, "0f").unwrap();
        let option = |id: &str, name: &str, kind| PermissionOption {
            id: id.to_owned(),
            name: name.to_owned(),
            kind,
        };
        let asked = Message::Request {
            id: Id::String("ap-0f".to_owned()),
            request: Request::RequestPermission(RequestPermission {
                session_id: "agent-1".to_owned(),
                tool_call: ToolCallUpdate {
                    id: "ap-0f".to_owned(),
                    title: Some(title),
                    ..ToolCallUpdate::default()
                },
                options: vec![
                    option("yes", "Yes", OptionKind::AllowOnce),
                    option("no", "No", OptionKind::RejectOnce),
                ],
            }),
        };
        assert_eq!(acp::read(&message).unwrap(), asked);
        // A title too long to send makes no question.
        let long = "a".repeat(acp::MAX_MESSAGE);
        assert!(Question::new("agent-1", long, Vec::new(), "0f").is_none());
    }

    #[test]
    fn only_the_yes_option_in_the_answer_to_the_question_says_yes() {
        let yes_and_no = Question::yes_and_no(OptionKind::AllowAlways);
        let (question, _) = Question::new("agent-1", "t".to_owned(), yes_and_no, "0f").unwrap();
        let response = |id: &str, result| {
            let id = Id::String(id.to_owned());
            (Message::Response { id, result }.write().unwrap()).into_bytes()
        };
        let chose =
            |id: &str, outcome| response(id, Ok(Answer::RequestPermission(outcome).value()));
        let selected = |option: &str| Outcome::Selected(option.to_owned());
        assert_eq!(
            question.answer(&chose("ap-0f", selected("yes"))),
            Some(true)
        );
        assert_eq!(
            question.answer(&chose("ap-0f", selected("no"))),
            Some(false)
        );
        assert_eq!(
            question.answer(&chose("ap-0f", selected("Yes"))),
            Some(false)
        );
        assert_eq!(
            question.answer(&chose("ap-0f", Outcome::Cancelled)),
            Some(false)
        );
        let failed = error(Error::INTERNAL, "no".to_owned());
        assert_eq!(
            question.answer(&response("ap-0f", Err(failed))),
            Some(false)
        );
        let wrong = Answer::Prompt {
            stop_reason: acp::StopReason::EndTurn,
        };
        assert_eq!(
            question.answer(&response("ap-0f", Ok(wrong.value()))),
            Some(false)
        );
        // An answer to another question, or anything else, isn't its answer.
        assert_eq!(question.answer(&chose("ap-1f", selected("yes"))), None);
        assert_eq!(question.answer(&chose("0f", selected("yes"))), None);
        assert_eq!(question.answer(&answer()), None);
        assert_eq!(question.answer(&prompt("yes")), None);
        assert_eq!(question.answer(b"not json"), None);
    }

    use crate::lock::tests::Scratch;

    fn base_lock(harness: &str) -> String {
        let sha = "a".repeat(64);
        format!("HARNESS {harness} 2.1.3 {sha}\n")
    }

    // spec(MODEL): A [session](#sessions) records the model that its harness reports as the session starts, which is the first model it reports (see [AGENT](#agent)), so that you see when an alias such as `opus`, or the harness's default, moves to another model.
    // spec(MODEL): A model that the harness switches to later in the session, such as for a fallback, for a subagent, or for one turn, isn't a difference.
    // spec(MODEL): `ap` records or compares once for each run.
    // spec(MODEL): When the lockfile has no `MODEL` line, the `ap` that started the session adds one to `Agentfile.lock` in the directory that the agent was built from (see [Build](#build)), and says so in one line on standard error.
    // spec(MODEL): When the harness reports the model that the lockfile holds, `ap` changes nothing, and says nothing about the model.
    // spec(MODEL): When the harness reports another model than the lockfile holds, the run goes on.
    // spec(MODEL): `ap` prints one line on standard error that names the run, both models, and `ap update`, and the lockfile stays as it is.
    // spec(MODEL): A session reads the lockfile when its harness reports, so it compares with the lockfile as it is then, such as after a `git pull`, with no rebuild.
    #[test]
    fn model_recorder_records_once_compares_dynamically_and_reports_differences() {
        use std::os::unix::fs::MetadataExt;

        let scratch = Scratch::new("record-compare");
        let lockfile = scratch.0.join("Agentfile.lock");
        let base = base_lock("claude");
        std::fs::write(&lockfile, &base).unwrap();

        // First session records the first model and ignores a later switch in the same run.
        let mut first = ModelRecorder::new(
            "coder-1".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        let said = first.report(b"claude-opus-5-5").unwrap();
        assert!(!said.contains('\n'), "{said:?}");
        assert!(
            said.contains("coder-1") && said.contains("claude-opus-5-5"),
            "{said}"
        );
        assert_eq!(
            std::fs::read_to_string(&lockfile).unwrap(),
            format!("{base}MODEL opus claude-opus-5-5\n")
        );
        // A later switch in the same session isn't a difference.
        assert_eq!(first.report(b"claude-haiku-5-5"), None);
        assert_eq!(
            std::fs::read_to_string(&lockfile).unwrap(),
            format!("{base}MODEL opus claude-opus-5-5\n")
        );

        // Matching model changes nothing (same inode) and says nothing.
        let inode = std::fs::symlink_metadata(&lockfile).unwrap().ino();
        let mut second = ModelRecorder::new(
            "coder-2".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        assert_eq!(second.report(b"claude-opus-5-5"), None);
        assert_eq!(std::fs::symlink_metadata(&lockfile).unwrap().ino(), inode);

        // Differing model prints one line naming run, both models, and `ap update`,
        // leaving the lockfile unchanged.
        let mut third = ModelRecorder::new(
            "coder-3".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        let diff = third.report(b"claude-opus-5-6").unwrap();
        assert!(!diff.contains('\n'), "{diff:?}");
        assert!(
            diff.contains("coder-3")
                && diff.contains("claude-opus-5-5")
                && diff.contains("claude-opus-5-6")
                && diff.contains("ap update"),
            "{diff}"
        );
        assert_eq!(std::fs::symlink_metadata(&lockfile).unwrap().ino(), inode);
        assert_eq!(
            std::fs::read_to_string(&lockfile).unwrap(),
            format!("{base}MODEL opus claude-opus-5-5\n")
        );

        // Lockfile updated on disk (e.g. after `git pull`) BEFORE the harness reports:
        // session reads it when the harness reports, with no rebuild.
        let mut pulled = ModelRecorder::new(
            "coder-4".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        std::fs::write(&lockfile, format!("{base}MODEL opus claude-opus-5-7\n")).unwrap();
        let diff = pulled.report(b"claude-opus-5-6").unwrap();
        assert!(
            diff.contains("claude-opus-5-7") && diff.contains("claude-opus-5-6"),
            "{diff}"
        );

        // Default model (no `MODEL` in Agentfile) records `-`.
        let default_dir = Scratch::new("default-model");
        let default_lock = default_dir.0.join("Agentfile.lock");
        std::fs::write(&default_lock, &base).unwrap();
        let mut default_run =
            ModelRecorder::new("coder-5".to_owned(), &default_dir.0, Harness::Claude, None);
        assert!(default_run.report(b"claude-sonnet-5-5").is_some());
        assert_eq!(
            std::fs::read_to_string(&default_lock).unwrap(),
            format!("{base}MODEL - claude-sonnet-5-5\n")
        );
    }

    // spec(MODEL): Where that directory has no lockfile, `ap` writes nothing.
    // spec(MODEL): When `ap` can't read the lockfile or write the line, it says so on standard error, and the run goes on.
    // spec(MODEL): A session neither records nor compares a model when the lockfile doesn't name the agent's harness, or when its `MODEL` line doesn't hold the name that the agent was built with, or `-` for an agent with none.
    #[test]
    fn model_recorder_handles_missing_unmatched_and_unreadable_or_unwritable_lockfiles() {
        use std::os::unix::fs::PermissionsExt;

        // No lockfile in directory -> writes nothing, says nothing.
        let missing = Scratch::new("missing");
        let mut rec = ModelRecorder::new(
            "coder-1".to_owned(),
            &missing.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        assert_eq!(rec.report(b"claude-opus-5-5"), None);
        assert!(!missing.0.join("Agentfile.lock").exists());

        // Empty build directory -> writes nothing, says nothing.
        let mut no_ctx =
            ModelRecorder::new("coder-2".to_owned(), Path::new(""), Harness::Claude, None);
        assert_eq!(no_ctx.report(b"claude-opus-5-5"), None);

        // Wrong harness, missing HARNESS line, or mismatched MODEL name / `-` -> unmatched, silent.
        let unmatched = Scratch::new("unmatched");
        let lockfile = unmatched.0.join("Agentfile.lock");
        let sha = "b".repeat(64);
        for (contents, harness, configured) in [
            (
                format!("HARNESS codex 0.171.0 {sha}\n"),
                Harness::Claude,
                Some("opus"),
            ),
            (
                "OS minimal 13-ap.2 ".to_owned() + &sha + "\n",
                Harness::Claude,
                Some("opus"),
            ),
            (
                format!("HARNESS claude 2.1.3 {sha}\nMODEL sonnet claude-sonnet-5-5\n"),
                Harness::Claude,
                Some("opus"),
            ),
            (
                format!("HARNESS claude 2.1.3 {sha}\nMODEL - claude-opus-5-5\n"),
                Harness::Claude,
                Some("opus"),
            ),
            (
                format!("HARNESS claude 2.1.3 {sha}\nMODEL opus claude-opus-5-5\n"),
                Harness::Claude,
                None,
            ),
        ] {
            std::fs::write(&lockfile, &contents).unwrap();
            let mut rec = ModelRecorder::new(
                "coder-3".to_owned(),
                &unmatched.0,
                harness,
                configured.map(str::to_owned),
            );
            assert_eq!(rec.report(b"claude-opus-5-6"), None, "{contents:?}");
            assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), contents);
        }

        // Malformed lockfile (e.g. git conflict markers) -> says so on stderr, leaves file alone.
        let broken = Scratch::new("broken");
        let lockfile = broken.0.join("Agentfile.lock");
        let conflict = "<<<<<<< HEAD\nHARNESS claude 2.1.3\n=======\n>>>>>>> main\n";
        std::fs::write(&lockfile, conflict).unwrap();
        let mut rec = ModelRecorder::new(
            "coder-4".to_owned(),
            &broken.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        let err = rec.report(b"claude-opus-5-5").unwrap();
        assert!(!err.contains('\n'), "{err:?}");
        assert!(
            err.contains("coder-4") && err.contains("Agentfile.lock"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), conflict);

        // Unsupported format and unknown record -> reports versioned hint on stderr,
        // leaves file untouched, and continues.
        for (contents, token) in [("LOCK 2\n", "LOCK 2"), ("FUTURE foo bar\n", "FUTURE")] {
            std::fs::write(&lockfile, contents).unwrap();
            let mut rec = ModelRecorder::new(
                "coder-compat".to_owned(),
                &broken.0,
                Harness::Claude,
                Some("opus".to_owned()),
            );
            let err = rec.report(b"claude-opus-5-5").unwrap();
            assert!(!err.contains('\n'), "{contents:?}: {err:?}");
            assert!(
                err.contains("coder-compat")
                    && err.contains("Agentfile.lock")
                    && err.contains(token)
                    && err.contains(crate::VERSION)
                    && err.contains("later `ap` may support it"),
                "{contents:?}: {err}"
            );
            assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), contents);
            assert_eq!(rec.report(b"claude-opus-5-6"), None);
            assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), contents);
        }

        // Read-only directory (can read lockfile, can't write temp file) -> says so on stderr.
        let ro = Scratch::new("readonly");
        let lockfile = ro.0.join("Agentfile.lock");
        let base = base_lock("claude");
        std::fs::write(&lockfile, &base).unwrap();
        std::fs::set_permissions(&ro.0, std::fs::Permissions::from_mode(0o555)).unwrap();
        let mut rec = ModelRecorder::new(
            "coder-5".to_owned(),
            &ro.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        let err = rec.report(b"claude-opus-5-5");
        // Restore permissions before asserting so Scratch Drop always cleans up.
        std::fs::set_permissions(&ro.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        // When running as non-root, writing into 0o555 fails and reports on stderr.
        // SAFETY: geteuid has no preconditions and reads no memory.
        if unsafe { libc::geteuid() } != 0 {
            let err = err.unwrap();
            assert!(!err.contains('\n'), "{err:?}");
            assert!(
                err.contains("coder-5") && err.contains("Agentfile.lock"),
                "{err}"
            );
            assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), base);
        }
    }

    // spec(MODEL): A reported model's name is 1 to 256 bytes of printable ASCII, with no space.
    // spec(MODEL): `ap` neither records nor compares any other report, and says so on standard error.
    // spec(MODEL): Any reported name that `ap` shows is escaped as approval prompts are (see [Grants](#grants)).
    #[test]
    fn model_recorder_rejects_invalid_reports_and_escapes_shown_names() {
        let scratch = Scratch::new("invalid");
        let lockfile = scratch.0.join("Agentfile.lock");
        let base = base_lock("claude");
        std::fs::write(&lockfile, &base).unwrap();

        let too_long = vec![b'x'; MAX_MODEL_BYTES + 1];
        for bad in [
            &b""[..],
            b"claude opus",
            b"claude\nopus",
            b"claude\x1b[31mopus\xe2\x80\xae",
            &[0xff, 0xfe],
            &too_long,
        ] {
            let mut rec = ModelRecorder::new(
                "coder-1".to_owned(),
                &scratch.0,
                Harness::Claude,
                Some("opus".to_owned()),
            );
            let said = rec.report(bad).unwrap();
            assert!(
                !said.contains('\n') && !said.contains('\x1b') && !said.contains('\u{202e}'),
                "{said:?}"
            );
            assert!(
                said.contains("coder-1") && said.contains("invalid model"),
                "{said}"
            );
            assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), base);
            // A second report in the same run is ignored even after an invalid first report.
            assert_eq!(rec.report(b"claude-opus-5-5"), None);
            assert_eq!(std::fs::read_to_string(&lockfile).unwrap(), base);
        }

        // Verify the exact approval-prompt escape format for control & bidi characters.
        let mut rec = ModelRecorder::new(
            "coder-2".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        let said = rec.report("bad\x1b\n\u{202e}name".as_bytes()).unwrap();
        assert!(said.contains(r"bad\u{1b}\u{a}\u{202e}name"), "{said:?}");

        // Boundary: 1 byte and 256 bytes of printable non-space ASCII are accepted.
        let max_valid = "m".repeat(MAX_MODEL_BYTES);
        let mut rec = ModelRecorder::new(
            "coder-3".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        let said = rec.report(max_valid.as_bytes()).unwrap();
        assert!(said.contains(&max_valid), "{said}");
        assert_eq!(
            std::fs::read_to_string(&lockfile).unwrap(),
            format!("{base}MODEL opus {max_valid}\n")
        );
    }

    // spec(MODEL): For a called run, that is the `ap` of the first run in its chain.
    #[test]
    fn called_run_started_with_chain_inherits_stderr_from_first_run() {
        let scratch = Scratch::new("called-stderr");
        let frame_path = scratch.0.join("started.frame");
        let mut frame = Vec::new();
        ToClient::Started("helper-1", &Policy::read(&[]).unwrap(), &[])
            .send(&mut frame)
            .unwrap();
        std::fs::write(&frame_path, &frame).unwrap();

        let (mut err_read, err_write) = std::io::pipe().unwrap();
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "cat \"$FRAME\"; printf 'called %s %s\\n' \"$0\" \"$3\" >&2",
            ])
            .env("FRAME", &frame_path)
            .stderr(err_write);
        let started = start(
            command,
            &Start {
                agent: "helper".to_owned(),
                cwd: String::new(),
                share: false,
                chain: vec!["ab12cd34".to_owned()],
                network: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(started.name, "helper-1");
        drop(started);

        let mut stderr = String::new();
        err_read.read_to_string(&mut stderr).unwrap();
        assert_eq!(stderr, "called helper ab12cd34\n");
    }

    // spec(Grants): So are the reason that `ap` gives a client for a session it refuses to start, and what the processes behind a run's VM, network, and shares write to standard error.
    #[test]
    fn a_session_that_ap_refuses_says_why_escaped() {
        let scratch = Scratch::new("refused");
        let frame_path = scratch.0.join("refused.frame");
        let mut frame = Vec::new();
        ToClient::Refused("no \x1b[2J\u{202e}share")
            .send(&mut frame)
            .unwrap();
        std::fs::write(&frame_path, &frame).unwrap();

        let mut command = Command::new("sh");
        command
            .args(["-c", "cat \"$FRAME\""])
            .env("FRAME", &frame_path);
        let refused = start(
            command,
            &Start {
                agent: "helper".to_owned(),
                cwd: String::new(),
                share: false,
                chain: Vec::new(),
                network: Vec::new(),
            },
        );
        let why = refused.err().unwrap().message;
        assert_eq!(why, r"no \u{1b}[2J\u{202e}share");
    }
}
