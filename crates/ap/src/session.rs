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
//! for its image, where its agent's credential comes from, and its shares, or
//! why it started nothing. Then it sends each of the harness's ACP messages
//! and each call of an agent that its guest makes, and last, how the run
//! ended. The other way go the client's ACP messages for the harness, the
//! answer to each call, and a stop. The end of its input stops the run too,
//! so a client that dies leaves no VM running.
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
use std::time::{SystemTime, UNIX_EPOCH};

use acp::{
    Answer, Content, Error, Id, Message, Method, Notification, OptionKind, Outcome,
    PermissionOption, Request, RequestPermission, Resource, SessionUpdate, StopReason,
    ToolCallUpdate, ToolStatus, TranscriptMeta, TurnUsage,
};
use agentfile::{Grants, Harness, Network, Policy, Sign};
use control::{Credential, Received, Run, Share, Start, Started};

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
    // With a `pre_exec`, `command` starts by a `fork`, and not by a `vfork`,
    // through which this process sleeps and nothing stops it. So a Ctrl-Z that
    // stops the new process before its program begins stops this one too, and
    // `fg` resumes both.
    // SAFETY: the closure does nothing.
    unsafe { command.pre_exec(|| Ok(())) };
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
    let (name, policy, credential, shares) = started?;
    Ok(Started {
        name,
        shares,
        policy,
        credential,
        run: session,
    })
}

/// The run's name, its `POLICY`, its agent's credential, and its shares, from
/// the body of a [`STARTED`] message, as [`started`] writes them.
fn read_started(body: &[u8]) -> Result<(String, Policy, Credential, Vec<Share>), Error> {
    let malformed = || failed("the session's process sent a malformed message".to_owned());
    let body = body.strip_suffix(&[0]).ok_or_else(malformed)?;
    let mut parts = body.split(|byte| *byte == 0);
    let name = parts.next().ok_or_else(malformed)?;
    let name = String::from_utf8(name.to_vec()).map_err(|_| malformed())?;
    let policy = parts.next().and_then(read_policy).ok_or_else(malformed)?;
    let credential = (parts.next())
        .and_then(read_credential)
        .ok_or_else(malformed)?;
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
    Ok((name, policy, credential, shares))
}

/// The body of a [`STARTED`] message: the run's `name`, its `policy`, as
/// [`policy_text`] writes it, its `credential`, as [`credential_text`] writes
/// it, then the guest and the host path of each of `shares`, each ended by a
/// NUL, which no name, policy, credential, or path holds.
fn started(name: &str, policy: &Policy, credential: &Credential, shares: &[Share]) -> Vec<u8> {
    let mut body = Vec::new();
    for text in [name, &policy_text(policy), &credential_text(credential)] {
        body.extend_from_slice(text.as_bytes());
        body.push(0);
    }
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

/// `credential` in one word: `login`, `$` and the name of a variable, or
/// nothing.
fn credential_text(credential: &Credential) -> String {
    match credential {
        Credential::Login => "login".to_owned(),
        Credential::Variable(name) => format!("${name}"),
        Credential::Unkept => String::new(),
    }
}

/// The credential in `text`, as [`credential_text`] writes it.
fn read_credential(text: &[u8]) -> Option<Credential> {
    match std::str::from_utf8(text).ok()? {
        "login" => Some(Credential::Login),
        "" => Some(Credential::Unkept),
        text => text
            .strip_prefix('$')
            .map(|name| Credential::Variable(name.to_owned())),
    }
}

/// What the session process first sends to [`start`]. Then it sends each
/// of the harness's messages, each call of an agent, and how the run ended,
/// as the run process sends them to `ap run`, with [`runs::send_to_exec`].
pub enum ToClient<'a> {
    /// The run started, with this name, the `POLICY` approved for its
    /// image, where its agent's credential comes from, and these shares.
    Started(&'a str, &'a Policy, &'a Credential, &'a [Share]),
    /// `ap run` would refuse the session, for this reason.
    Refused(&'a str),
}

impl ToClient<'_> {
    /// Sends the message, in one write.
    pub fn send(&self, output: &mut impl Write) -> io::Result<()> {
        let mut message = Vec::new();
        match self {
            ToClient::Started(name, policy, credential, shares) => {
                runs::push_frame(
                    &mut message,
                    STARTED,
                    &started(name, policy, credential, shares),
                );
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
    directory_id: Option<String>,
    harness: Harness,
    configured: Option<String>,
    handled: bool,
    model: Option<String>,
}

impl ModelRecorder {
    /// A recorder for the run `run` of an agent built from `directory`, whose
    /// record holds `directory_id` for it, with `harness` and `configured`
    /// (from `MODEL`, or `None` for none).
    pub fn new(
        run: String,
        directory: &Path,
        directory_id: Option<String>,
        harness: Harness,
        configured: Option<String>,
    ) -> Self {
        let lockfile =
            (!directory.as_os_str().is_empty()).then(|| directory.join("Agentfile.lock"));
        Self {
            run,
            lockfile,
            directory_id,
            harness,
            configured,
            handled: false,
            model: None,
        }
    }

    /// The first valid model reported for this session, if any.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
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
        self.model = Some(reported.to_owned());
        let lockfile = self.lockfile.as_deref()?;
        match record_model(
            lockfile,
            self.directory_id.as_deref(),
            self.harness,
            self.configured.as_deref(),
            reported,
        ) {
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

/// `text`, which is prose, with newlines kept, and every other control
/// character, bidirectional control, and non-space whitespace escaped as
/// `\u{<hex>}`, as approval prompts show them.
pub fn escape_multiline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&agentfile::printable_prose(line));
    }
    out
}

/// Shared turn renderer for `ap logs` (for sessions) and `ap trace`: each
/// turn's prompt, with each of its lines started by `> `, then the agent's
/// text, and a line for each tool call, `tool: <title> (<status>)`. A call's
/// line comes once its status is `completed` or `failed`, or with the status
/// it has when its turn, or the run, ends. Each method returns what to add.
///
/// The agent chose its text and each title, and the client the prompt, so
/// none of it can drive your terminal: newlines in prompts and agent text
/// start new lines, and every other control character and bidirectional
/// override prints escaped as approval prompts show them.
pub struct Transcript {
    /// The calls without their line yet, by ID, with each one's title and
    /// status, the oldest first.
    open: Vec<(String, String, ToolStatus)>,
    /// Whether the output is empty, or ends a line.
    at_line_start: bool,
}

impl Default for Transcript {
    fn default() -> Self {
        Transcript {
            open: Vec::new(),
            at_line_start: true,
        }
    }
}

impl Transcript {
    /// Renders a turn's prompt blocks, each line prefixed by `> `.
    pub fn push_prompt(&mut self, prompt: &[Content]) -> Vec<u8> {
        let parts: Vec<String> = (prompt.iter())
            .map(|content| match content {
                Content::Text(text) => escape_multiline(text),
                Content::Link { uri, .. } => agentfile::printable(uri),
                Content::Resource(Resource::Text { uri, .. } | Resource::Blob { uri, .. }) => {
                    agentfile::printable(uri)
                }
            })
            .collect();
        let joined = parts.join("\n");
        let text = joined.strip_suffix('\n').unwrap_or(&joined);
        let mut added = self.line_start();
        for line in text.split('\n') {
            added.extend_from_slice(b"> ");
            added.extend_from_slice(line.as_bytes());
            added.push(b'\n');
        }
        added
    }

    /// Renders one session update: agent text and tool calls, leaving out
    /// thoughts, plans, usage updates, and tool inputs/outputs.
    pub fn push_update(&mut self, update: &SessionUpdate) -> Vec<u8> {
        match update {
            SessionUpdate::AgentMessage(Content::Text(text)) => {
                let escaped = escape_multiline(text);
                if let Some(last) = escaped.as_bytes().last() {
                    self.at_line_start = *last == b'\n';
                }
                escaped.into_bytes()
            }
            SessionUpdate::ToolCall(call) => {
                self.call(call.id.clone(), Some(call.title.clone()), Some(call.status))
            }
            SessionUpdate::ToolCallUpdate(update) => {
                self.call(update.id.clone(), update.title.clone(), update.status)
            }
            _ => Vec::new(),
        }
    }

    /// What a message from the client adds: a prompt.
    pub fn from_client(&mut self, message: &[u8]) -> Vec<u8> {
        let Ok(Message::Request {
            request: Request::Prompt { prompt, .. },
            ..
        }) = acp::read(message)
        else {
            return Vec::new();
        };
        self.push_prompt(&prompt)
    }

    /// What a message from the guest adds: the agent's text, and a tool
    /// call's line. The answer to a prompt ends its turn.
    pub fn from_guest(&mut self, message: &[u8]) -> Vec<u8> {
        match acp::read(message) {
            Ok(Message::Notification(Notification::Update { update, .. })) => {
                self.push_update(&update)
            }
            Ok(Message::Response { .. }) => self.end(),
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

    /// A line feed if the output doesn't end a line, so that what comes next
    /// starts one.
    pub fn line_start(&mut self) -> Vec<u8> {
        let added = match self.at_line_start {
            true => Vec::new(),
            false => b"\n".to_vec(),
        };
        self.at_line_start = true;
        added
    }
}

/// The most bytes a run's transcript holds: 256 MiB.
pub const MAX_TRANSCRIPT_BYTES: u64 = 256 << 20;

/// How many of a run's turns can wait for their answers. A harness has one
/// open, or a few, but a guest could open them without end, and each answer
/// looks for its turn among them.
const MAX_OPEN_TURNS: usize = 1024;

/// How long the ID of a turn from a file can be, since each open turn's is
/// held.
const MAX_TURN_ID: usize = 1024;

/// One open turn waiting for its prompt answer.
struct OpenTurn {
    id: Id,
    cancelled: bool,
}

/// Persists a session's ACP messages to its transcript file, one JSON-RPC
/// message per line in UTF-8:
/// - stamps `ap/time` (RFC 3339 UTC) on every non-error message and `ap/model`
///   (from [`ModelRecorder::model`] when valid under `MODEL`) on successful
///   turn answers
/// - rewrites every session ID to the run's name
/// - maps share paths in updates to host paths and drops guest paths outside
///   every share
/// - in a run that is no session, takes each turn from what the guest read in
///   the harness's session file, in place of a client
/// - leaves out `session/request_permission` requests and answers,
///   `user_message_chunk`, and non-turn messages
/// - enforces the 4 MiB per-message limit and the 256 MiB per-transcript limit
pub struct SessionTranscript<W> {
    session_id: String,
    agent: String,
    credential: Credential,
    shares: Vec<Share>,
    writer: W,
    written: u64,
    /// Whether the last write was cut short, so that its line has no newline.
    cut: bool,
    max_bytes: u64,
    limited: bool,
    on_limit: Box<dyn FnMut() + Send>,
    open_turns: Vec<OpenTurn>,
    signed_out: Option<String>,
    stopped: bool,
    ended: bool,
    now: Box<dyn FnMut() -> String + Send>,
}

impl<W: Write> SessionTranscript<W> {
    /// Creates a transcript writer for `session_id` (the run's name) with the
    /// spec's 256 MiB limit and the system UTC clock.
    pub fn new(
        session_id: String,
        (agent, credential): (String, Credential),
        shares: Vec<Share>,
        writer: W,
        on_limit: impl FnMut() + Send + 'static,
    ) -> Self {
        Self::with_limit_and_clock(
            session_id,
            (agent, credential),
            shares,
            writer,
            MAX_TRANSCRIPT_BYTES,
            on_limit,
            || rfc3339_utc(SystemTime::now()),
        )
    }

    /// Creates a transcript writer with an explicit byte limit and clock, for
    /// tests.
    pub fn with_limit_and_clock(
        session_id: String,
        (agent, credential): (String, Credential),
        shares: Vec<Share>,
        writer: W,
        max_bytes: u64,
        on_limit: impl FnMut() + Send + 'static,
        now: impl FnMut() -> String + Send + 'static,
    ) -> Self {
        SessionTranscript {
            session_id,
            agent,
            credential,
            shares,
            writer,
            written: 0,
            cut: false,
            max_bytes,
            limited: false,
            on_limit: Box::new(on_limit),
            open_turns: Vec::new(),
            signed_out: None,
            stopped: false,
            ended: false,
            now: Box::new(now),
        }
    }

    /// Whether the transcript reached its byte limit and stopped keeping
    /// messages.
    pub fn limit_reached(&self) -> bool {
        self.limited
    }

    /// Records a message sent by the client: `session/prompt` opens a turn and
    /// is kept; `session/cancel` marks open turns as cancelled; permission
    /// answers and any other client messages are left out.
    pub fn from_client(&mut self, message: &[u8]) {
        if self.ended || self.limited {
            return;
        }
        match acp::read(message) {
            Ok(Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            }) => {
                self.open_turn(id, prompt);
            }
            Ok(Message::Notification(Notification::Cancel { .. })) => {
                for turn in &mut self.open_turns {
                    turn.cancelled = true;
                }
            }
            _ => {}
        }
    }

    /// Notes that the control server asked the run to stop (e.g. client
    /// hang-up or `session/close`) or closed the session's input.
    pub fn stop_received(&mut self) {
        self.stopped = true;
    }

    /// Records a message from the guest: `session/update` (excluding
    /// `user_message_chunk`) with paths mapped to host shares, and answers to
    /// open `session/prompt` turns. Permission requests and any other messages
    /// are left out.
    pub fn from_guest(&mut self, message: &[u8], model: Option<&str>) {
        if self.ended || self.limited {
            return;
        }
        let model = model.filter(|model| is_valid_model(model));
        match acp::read(message) {
            Ok(Message::Notification(Notification::Update { update, .. })) => {
                self.write_update(update);
            }
            Ok(Message::Response { id, result }) => {
                let Some(pos) = self.open_turns.iter().position(|turn| turn.id == id) else {
                    return;
                };
                let turn = self.open_turns.remove(pos);
                if turn.cancelled {
                    let usage = (result.ok())
                        .and_then(|result| control::prompt_answer(&result).ok())
                        .and_then(|(_, usage)| usage);
                    self.write_prompt_answer(id, StopReason::Cancelled, usage, model);
                    return;
                }
                match result {
                    Ok(result) => match control::prompt_answer(&result) {
                        Ok((stop_reason, usage)) => {
                            self.write_prompt_answer(id, stop_reason, usage, model);
                        }
                        Err(why) => self.write_error_answer(id, why),
                    },
                    Err(failed) if failed.code == Error::AUTH_REQUIRED => {
                        let signed_out = (self.credential).signed_out(&self.agent, &failed.message);
                        self.signed_out = Some(signed_out);
                        self.open_turns.insert(pos, turn);
                    }
                    Err(failed) => {
                        self.write_failed_turn(id, &failed);
                    }
                }
            }
            _ => {}
        }
    }

    /// Records a message of a turn that the guest read in the file that its
    /// harness keeps its session in: the turn's prompt, an update, or the
    /// answer, with the turn's tokens and its model. The guest chose every
    /// byte, so what `crates/acp` refuses is dropped, and so is an answer to
    /// no open turn. Nothing here answers a turn that the run's end cut short.
    pub fn from_file(&mut self, message: &[u8]) {
        if self.ended || self.limited {
            return;
        }
        match acp::read(message) {
            Ok(Message::Request {
                id,
                request: Request::Prompt { prompt, .. },
            }) if self.open_turns.len() < MAX_OPEN_TURNS
                && !matches!(&id, Id::String(id) if id.len() > MAX_TURN_ID) =>
            {
                self.open_turn(id, prompt);
            }
            Ok(Message::Notification(Notification::Update { update, .. })) => {
                self.write_update(update);
            }
            Ok(Message::Response { id, result }) => {
                let Some(turn) = self.open_turns.iter().position(|turn| turn.id == id) else {
                    return;
                };
                let answer = result.map(|value| Answer::read_with_meta(Method::Prompt, &value));
                if matches!(answer, Ok(Err(_))) {
                    return;
                }
                self.open_turns.remove(turn);
                match answer {
                    Ok(Ok((Answer::Prompt { stop_reason }, meta))) => {
                        self.write_prompt_answer(
                            id,
                            stop_reason,
                            meta.usage,
                            meta.model.as_deref(),
                        );
                    }
                    Ok(_) => unreachable!("Method::Prompt only returns Answer::Prompt"),
                    Err(failed) => self.write_failed_turn(id, &failed),
                }
            }
            _ => {}
        }
    }

    /// Writes a turn's prompt, and opens the turn, unless the prompt can't be
    /// written.
    fn open_turn(&mut self, id: Id, prompt: Vec<Content>) {
        let stored = Message::Request {
            id: id.clone(),
            request: Request::Prompt {
                session_id: self.session_id.clone(),
                prompt,
            },
        };
        let time = (self.now)();
        if self.write_message(&stored, &TranscriptMeta::at(time)) && !self.limited {
            self.open_turns.push(OpenTurn {
                id,
                cancelled: false,
            });
        }
    }

    /// Writes an update, with its paths as your host has them. An update that
    /// repeats what the user said isn't one that a turn has.
    fn write_update(&mut self, update: SessionUpdate) {
        if matches!(update, SessionUpdate::UserMessage(_)) {
            return;
        }
        let update = control::on_host(update, &self.shares);
        let stored = Message::Notification(Notification::Update {
            session_id: self.session_id.clone(),
            update,
        });
        let time = (self.now)();
        self.write_message(&stored, &TranscriptMeta::at(time));
    }

    /// Writes the answer of a turn that the harness says `failed`.
    fn write_failed_turn(&mut self, id: Id, failed: &Error) {
        self.write_error_answer(id, format!("the agent's turn failed: {}", failed.message));
    }

    /// Finalizes any turns still open when the session's run ends, recording
    /// the answer the client got (if it got one). Any subsequent client or
    /// guest messages are ignored.
    pub fn end(&mut self, why: &str, model: Option<&str>) {
        if self.ended || self.limited {
            return;
        }
        self.ended = true;
        let model = model.filter(|model| is_valid_model(model));
        let open = std::mem::take(&mut self.open_turns);
        let ended =
            (self.signed_out.clone()).unwrap_or_else(|| format!("the session's run ended: {why}"));
        for turn in open {
            if turn.cancelled {
                self.write_prompt_answer(turn.id, StopReason::Cancelled, None, model);
            } else if self.signed_out.is_some() || !self.stopped {
                self.write_error_answer(turn.id, ended.clone());
            }
        }
    }

    fn write_prompt_answer(
        &mut self,
        id: Id,
        stop_reason: StopReason,
        usage: Option<TurnUsage>,
        model: Option<&str>,
    ) {
        let stored = Message::Response {
            id,
            result: Ok(Answer::Prompt { stop_reason }.value()),
        };
        let meta = TranscriptMeta {
            time: Some((self.now)()),
            usage,
            model: model.map(str::to_owned),
        };
        self.write_message(&stored, &meta);
    }

    fn write_error_answer(&mut self, id: Id, message: String) {
        if self.limited {
            return;
        }
        let too_long = || {
            Err(Error {
                code: Error::INTERNAL,
                message: format!("the answer is longer than {} bytes", acp::MAX_MESSAGE),
                data: None,
            })
        };
        let stored = Message::Response {
            id: id.clone(),
            result: Err(Error {
                code: Error::INTERNAL,
                message,
                data: None,
            }),
        };
        let line = stored
            .write()
            .or_else(|_| {
                Message::Response {
                    id,
                    result: too_long(),
                }
                .write()
            })
            .or_else(|_| {
                Message::Response {
                    id: Id::Null,
                    result: too_long(),
                }
                .write()
            });
        if let Ok(line) = line {
            self.write_line(line);
        }
    }

    /// Serializes `message` with `meta` and appends it if within limits.
    /// Returns `true` unless the message was refused before size checking
    /// (for example, exceeding the 4 MiB per-message limit).
    fn write_message(&mut self, message: &Message, meta: &TranscriptMeta) -> bool {
        if self.limited {
            return true;
        }
        let Ok(line) = message.write_with_meta(meta) else {
            // Messages past the 4 MiB limit (or otherwise unwritable) are
            // dropped without stopping the transcript.
            return false;
        };
        self.write_line(line);
        true
    }

    /// Appends `line`. When only part of it is written, as on a full disk, the
    /// next line ends that part first, so that it doesn't join it.
    fn write_line(&mut self, line: String) {
        if self.limited {
            return;
        }
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        if self.cut {
            bytes.insert(0, b'\n');
        }
        if self.written.saturating_add(bytes.len() as u64) > self.max_bytes {
            self.limited = true;
            self.open_turns.clear();
            (self.on_limit)();
            return;
        }
        // Not `write_all`, which doesn't say how much it wrote before it failed.
        let mut left = &bytes[..];
        while !left.is_empty() {
            match self.writer.write(left) {
                Ok(0) => break,
                Ok(taken) => {
                    self.written += taken as u64;
                    self.cut = left[taken - 1] != b'\n';
                    left = &left[taken..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
}

/// Formats `now` in RFC 3339 UTC format (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
fn rfc3339_utc(now: SystemTime) -> String {
    let nanos = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let dt = time::OffsetDateTime::from_unix_timestamp_nanos(nanos as i128)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.millisecond(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp::{Location, ToolContent};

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

    // spec(Grants): In `ap logs` and `ap trace`, a prompt and the agent's text escape only bidirectional overrides, and control characters and whitespace other than a space or a newline, so emoji show whole.
    #[test]
    fn emoji_in_the_agent_s_text_and_a_prompt_stay_whole() {
        let emoji = "\u{26a0}\u{fe0f} \u{1f469}\u{200d}\u{1f4bb}";
        let sent = format!("{emoji}\x07\u{2003}\u{202e}\n");
        let logged = log(&[(true, prompt(&sent)), (false, text(&sent))]);
        let shown = format!("{emoji}\\u{{7}}\\u{{2003}}\\u{{202e}}\n");
        assert_eq!(logged, format!("> {shown}{shown}"));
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
    fn a_started_message_holds_the_name_the_policy_the_credential_and_each_share() {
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
        let credentials = [
            Credential::Login,
            Credential::Variable("ANTHROPIC_API_KEY".to_owned()),
            Credential::Unkept,
        ];
        for credential in credentials {
            let body = started("agent-1", &policy, &credential, &shares);
            assert_eq!(
                read_started(&body).unwrap(),
                (
                    "agent-1".to_owned(),
                    policy.clone(),
                    credential,
                    shares.to_vec()
                )
            );
        }
        let none = Policy {
            default: Sign::Allow,
            rules: Vec::new(),
        };
        let shareless = started("agent-1", &none, &Credential::Login, &[]);
        let (_, read_policy, _, read) = read_started(&shareless).unwrap();
        assert_eq!((read_policy, read), (none, Vec::new()));
        let with = |rest: &[u8]| [&shareless[..], rest].concat();
        assert!(read_started(&with(b"/home/agent\0")).is_err());
        assert!(read_started(&with(b"/home/agent\0\0")).is_err());
        assert!(read_started(b"agent-1\0/home/agent\0/home/agent\0").is_err());
        assert!(read_started(b"agent-1\0NETWORK -\nPOLICY -\nPOLICY +helper\n\0\0").is_ok());
        assert!(read_started(b"agent-1\0NETWORK -\nPOLICY -\nPOLICY +Helper\n\0\0").is_err());
        assert!(read_started(b"agent-1\0NETWORK -\nPOLICY -\n\0key\0").is_err());
        assert!(read_started(b"agent-1\0NETWORK -\nPOLICY -\n\0").is_err());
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

    /// A recorder for an agent that was built from `directory` as it is now.
    fn recorder(
        run: String,
        directory: &Path,
        harness: Harness,
        configured: Option<String>,
    ) -> ModelRecorder {
        let id = std::fs::File::open(directory).and_then(|dir| crate::paths::directory_id(&dir));
        ModelRecorder::new(run, directory, id.ok(), harness, configured)
    }

    fn base_lock(harness: &str) -> String {
        let sha = "a".repeat(64);
        format!("LOCK 1\nHARNESS {harness} 2.1.3 x86_64 {sha} arm64 {sha}\n")
    }

    // spec(MODEL): A [session](#sessions) records the model that its harness reports as the session starts, which is the first model it reports (see [AGENT across harnesses](#agent-across-harnesses)), so that you see when an alias such as `opus`, or the harness's default, moves to another model.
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
        let mut first = recorder(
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
        let mut second = recorder(
            "coder-2".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        assert_eq!(second.report(b"claude-opus-5-5"), None);
        assert_eq!(std::fs::symlink_metadata(&lockfile).unwrap().ino(), inode);

        // Differing model prints one line naming run, both models, and `ap update`,
        // leaving the lockfile unchanged.
        let mut third = recorder(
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
        let mut pulled = recorder(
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
        let mut default_run = recorder("coder-5".to_owned(), &default_dir.0, Harness::Claude, None);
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
        let mut rec = recorder(
            "coder-1".to_owned(),
            &missing.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        assert_eq!(rec.report(b"claude-opus-5-5"), None);
        assert!(!missing.0.join("Agentfile.lock").exists());

        // Empty build directory -> writes nothing, says nothing.
        let mut no_ctx = recorder("coder-2".to_owned(), Path::new(""), Harness::Claude, None);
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
            let mut rec = recorder(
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
        let mut rec = recorder(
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

        // Read-only directory (can read lockfile, can't write temp file) -> says so on stderr.
        let ro = Scratch::new("readonly");
        let lockfile = ro.0.join("Agentfile.lock");
        let base = base_lock("claude");
        std::fs::write(&lockfile, &base).unwrap();
        std::fs::set_permissions(&ro.0, std::fs::Permissions::from_mode(0o555)).unwrap();
        let mut rec = recorder(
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

    // spec(MODEL): When a symlink has taken the place of that directory since the build, or of one above it, `ap` neither reads nor writes a lockfile through it, says on standard error that the path changed, and goes on with the run.
    #[test]
    fn model_recorder_follows_no_symlink_that_replaced_the_directory_or_one_above_it() {
        let base = base_lock("claude");
        // The other directory's lockfile could take a model, or holds one that
        // `ap` would compare, or is missing, which `ap` says nothing about.
        let with_model = format!("{base}MODEL - other\n");
        let others = [Some(&base), Some(&with_model), None];
        // The directory is replaced, or the one above it, before the session
        // starts, or after that and before the report.
        let replaced = [("agents/notes", "others/notes"), ("agents", "others")];
        for other in others {
            for (moved, target) in replaced {
                for starts_first in [false, true] {
                    let case = format!("{moved}, starts first: {starts_first}, other: {other:?}");
                    let scratch = Scratch::new("replaced");
                    let at = |name: &str| scratch.0.join(name);
                    for (dir, lockfile) in [("agents/notes", Some(&base)), ("others/notes", other)]
                    {
                        std::fs::create_dir_all(at(dir)).unwrap();
                        if let Some(text) = lockfile {
                            std::fs::write(at(dir).join("Agentfile.lock"), text).unwrap();
                        }
                    }
                    let replace = || {
                        std::fs::rename(at(moved), at("old")).unwrap();
                        std::os::unix::fs::symlink(at(target), at(moved)).unwrap();
                    };
                    if !starts_first {
                        replace();
                    }
                    let mut rec = recorder(
                        "notes-1".to_owned(),
                        &at("agents/notes"),
                        Harness::Claude,
                        None,
                    );
                    if starts_first {
                        replace();
                    }
                    let said = rec.report(b"x").expect(&case);

                    let left = std::fs::read_to_string(at("others/notes/Agentfile.lock")).ok();
                    assert_eq!(left.as_ref(), other, "{case}: {said}");
                    assert!(!said.contains('\n'), "{case}: {said:?}");
                    assert!(
                        said.contains("notes-1 couldn't update Agentfile.lock")
                            && said.contains("changed"),
                        "{case}: {said}"
                    );
                }
            }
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
            let mut rec = recorder(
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
        let mut rec = recorder(
            "coder-2".to_owned(),
            &scratch.0,
            Harness::Claude,
            Some("opus".to_owned()),
        );
        let said = rec.report("bad\x1b\n\u{202e}name".as_bytes()).unwrap();
        assert!(said.contains(r"bad\u{1b}\u{a}\u{202e}name"), "{said:?}");

        // Boundary: 1 byte and 256 bytes of printable non-space ASCII are accepted.
        let max_valid = "m".repeat(MAX_MODEL_BYTES);
        let mut rec = recorder(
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

    // spec(MODEL): When the lockfile has no `MODEL` line, the `ap` that started the session adds one to `Agentfile.lock` in the directory that the agent was built from (see [Build](#build)), and says so in one line on standard error.
    #[test]
    fn called_run_started_with_chain_inherits_stderr_from_first_run() {
        let scratch = Scratch::new("called-stderr");
        let frame_path = scratch.0.join("started.frame");
        let mut frame = Vec::new();
        ToClient::Started(
            "helper-1",
            &Policy::read(&[]).unwrap(),
            &Credential::Unkept,
            &[],
        )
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

    // spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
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

    /// A shared in-memory buffer for testing [`SessionTranscript`].
    #[derive(Clone, Default)]
    struct Buffer(std::sync::Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A [`Buffer`] on a disk that has room for `room` more bytes. As on a full
    /// disk, a write that doesn't fit takes what does, and the next one fails.
    /// Every other write is interrupted, and none takes more than 64 bytes.
    #[derive(Clone, Default)]
    struct Disk {
        file: Buffer,
        room: std::sync::Arc<Mutex<usize>>,
        interrupted: bool,
    }

    impl Write for Disk {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.interrupted = !self.interrupted;
            if self.interrupted {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut room = lock(&self.room);
            let taken = buf.len().min(*room).min(64);
            if taken == 0 {
                return Err(io::ErrorKind::StorageFull.into());
            }
            *room -= taken;
            self.file.write(&buf[..taken])
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Buffer {
        fn text(&self) -> String {
            String::from_utf8(lock(&self.0).clone()).unwrap()
        }

        fn lines(&self) -> Vec<(Message, TranscriptMeta)> {
            self.text()
                .lines()
                .map(|line| acp::read_with_meta(line.as_bytes()).unwrap())
                .collect()
        }
    }

    // spec(ap trace): A run's transcript holds its turns as the Agent Client Protocol's (ACP) messages, as a session of [`ap api`](#ap-api) has them.
    // spec(ap trace): It holds one JSON-RPC message on each line, in UTF-8.
    // spec(ap trace): A turn is a `session/prompt` request with the prompt, then the `session/update` messages that report the turn, then the answer to the request, which holds ACP's stop reason.
    // spec(Turns): A turn's updates are ACP's `agent_message_chunk`, `agent_thought_chunk`, `plan`, `tool_call`, `tool_call_update`, and `usage_update`, and `ap` sends no other kind but `available_commands_update`, which lists the harness's commands.
    // spec(ap trace): A transcript holds no other message.
    // spec(ap trace): A message's session ID, where it has one, is the run's name.
    #[test]
    fn session_transcript_keeps_turn_messages_rewrites_session_id_and_omits_questions() {
        let buf = Buffer::default();
        let mut t = SessionTranscript::with_limit_and_clock(
            "k3x9q2mf".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            MAX_TRANSCRIPT_BYTES,
            || {},
            || "2026-12-01T10:00:00.123Z".to_owned(),
        );

        // Non-turn client messages (initialize, session/new, cancel, permission answer) are left out.
        let init = Message::Request {
            id: Id::Number(99),
            request: Request::Initialize {
                protocol_version: acp::VERSION,
            },
        }
        .write()
        .unwrap();
        t.from_client(init.as_bytes());

        // Turn 1 prompt (even with another sessionId, rewritten to run name).
        let p1 = Message::Request {
            id: Id::Number(1),
            request: Request::Prompt {
                session_id: "wrong-id".to_owned(),
                prompt: vec![Content::Text("hello".to_owned())],
            },
        }
        .write()
        .unwrap();
        t.from_client(p1.as_bytes());

        // All 7 update kinds from Turns are kept; user_message_chunk is dropped.
        let updates = [
            SessionUpdate::UserMessage(Content::Text("dropped".to_owned())),
            SessionUpdate::AgentMessage(Content::Text("hi".to_owned())),
            SessionUpdate::AgentThought(Content::Text("thinking".to_owned())),
            SessionUpdate::Plan(vec![acp::PlanEntry {
                content: "step".to_owned(),
                priority: acp::Priority::Medium,
                status: acp::PlanStatus::Pending,
            }]),
            SessionUpdate::ToolCall(acp::ToolCall {
                id: "c1".to_owned(),
                title: "Read".to_owned(),
                kind: acp::ToolKind::Read,
                status: ToolStatus::Pending,
                content: Vec::new(),
                locations: Vec::new(),
                raw_input: None,
                raw_output: None,
            }),
            SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                id: "c1".to_owned(),
                status: Some(ToolStatus::Completed),
                ..ToolCallUpdate::default()
            }),
            SessionUpdate::UsageUpdate(acp::UsageUpdate {
                used: 100,
                size: 1000,
                cost: Some(acp::Cost {
                    amount: 0.05,
                    currency: "USD".to_owned(),
                }),
            }),
            SessionUpdate::AvailableCommands(vec![acp::AvailableCommand {
                name: "plan".to_owned(),
                description: "Plan first".to_owned(),
                hint: None,
            }]),
        ];
        for upd in updates {
            let line = Message::Notification(Notification::Update {
                session_id: "guest-session".to_owned(),
                update: upd,
            })
            .write()
            .unwrap();
            t.from_guest(line.as_bytes(), Some("claude-opus-5-5"));
        }

        // Permission request from guest and answer from client are left out.
        let perm_req = Message::Request {
            id: Id::Number(50),
            request: Request::RequestPermission(RequestPermission {
                session_id: "guest-session".to_owned(),
                tool_call: ToolCallUpdate {
                    id: "c1".to_owned(),
                    title: Some("Ask".to_owned()),
                    ..ToolCallUpdate::default()
                },
                options: Question::yes_and_no(OptionKind::AllowOnce),
            }),
        }
        .write()
        .unwrap();
        t.from_guest(perm_req.as_bytes(), Some("claude-opus-5-5"));
        let perm_ans = Message::Response {
            id: Id::Number(50),
            result: Ok(Answer::RequestPermission(Outcome::Selected(YES.to_owned())).value()),
        }
        .write()
        .unwrap();
        t.from_client(perm_ans.as_bytes());

        // Turn answer.
        let ans = Message::Response {
            id: Id::Number(1),
            result: Ok(Answer::Prompt {
                stop_reason: StopReason::EndTurn,
            }
            .value()),
        }
        .write()
        .unwrap();
        t.from_guest(ans.as_bytes(), Some("claude-opus-5-5"));

        // Rogue response with unmatched ID is ignored.
        let rogue = Message::Response {
            id: Id::Number(999),
            result: Ok(Answer::Prompt {
                stop_reason: StopReason::EndTurn,
            }
            .value()),
        }
        .write()
        .unwrap();
        t.from_guest(rogue.as_bytes(), Some("claude-opus-5-5"));

        let parsed = buf.lines();
        // 1 prompt + 7 updates + 1 answer = 9 messages.
        assert_eq!(parsed.len(), 9);
        assert!(matches!(
            &parsed[0].0,
            Message::Request {
                request: Request::Prompt { session_id, .. },
                ..
            } if session_id == "k3x9q2mf"
        ));
        for (msg, meta) in &parsed[1..8] {
            assert_eq!(meta.time.as_deref(), Some("2026-12-01T10:00:00.123Z"));
            assert!(meta.model.is_none() && meta.usage.is_none());
            assert!(matches!(
                msg,
                Message::Notification(Notification::Update { session_id, update })
                    if session_id == "k3x9q2mf" && !matches!(update, SessionUpdate::UserMessage(_))
            ));
        }
        assert!(matches!(
            &parsed[8].0,
            Message::Response {
                id: Id::Number(1),
                result: Ok(_)
            }
        ));
        assert_eq!(parsed[8].1.model.as_deref(), Some("claude-opus-5-5"));
        assert!(parsed[8].1.usage.is_none());
        assert!(acp::is_rfc3339_utc(parsed[8].1.time.as_deref().unwrap()));
    }

    /// A transcript in `buf` that holds at most `limit` bytes.
    fn filed<W: Write + Clone>(buf: &W, limit: u64) -> SessionTranscript<W> {
        SessionTranscript::with_limit_and_clock(
            "k3x9q2mf".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            limit,
            || {},
            || "2026-12-01T10:00:00Z".to_owned(),
        )
    }

    fn prompt_from_file(id: i64) -> String {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"session/prompt","params":{{"sessionId":"s","prompt":[{{"type":"text","text":"hi"}}]}}}}"#
        )
    }

    // spec(ap trace): Where a write to the transcript fails part way, as when the disk is full, what was written of that message stays, and the next message starts on a line of its own.
    #[test]
    fn a_write_that_fails_part_way_leaves_every_later_message_whole() {
        let whole = |id| {
            let buf = Buffer::default();
            filed(&buf, MAX_TRANSCRIPT_BYTES).from_file(prompt_from_file(id).as_bytes());
            buf.text()
        };
        let (first, second, third) = (whole(1), whole(2), whole(3));
        let all = usize::MAX;
        let cut = format!("{}\n", &second[..20]);
        let cut_twice = format!("{cut}{}\n", &second[..4]);
        // How much room there is for the second message, then for each write
        // before the disk has room again, and what is then between the first
        // message and the third.
        let cases: [(usize, &[usize], &str); 6] = [
            // Part of the message.
            (20, &[], &cut),
            // All of it but its newline.
            (second.len() - 1, &[], &second),
            // None of it, which leaves no empty line.
            (0, &[], ""),
            // The disk stays full for a while.
            (20, &[0, 0], &cut),
            // There is room to end the line, and then none.
            (20, &[1, 0], &cut),
            // There is room to end the line, and for part of a message.
            (20, &[5], &cut_twice),
        ];
        for (room, full, between) in cases {
            let disk = Disk::default();
            let mut t = filed(&disk, MAX_TRANSCRIPT_BYTES);
            let mut keep = |room, id| {
                *lock(&disk.room) = room;
                t.from_file(prompt_from_file(id).as_bytes());
            };
            keep(all, 1);
            keep(room, 2);
            for room in full {
                keep(*room, 2);
            }
            keep(all, 3);
            assert_eq!(disk.file.text(), format!("{first}{between}{third}"));
        }

        // What was written of a message counts toward the limit, and so does
        // the newline that ends it, so there is one byte too few.
        let disk = Disk::default();
        let mut t = filed(&disk, (20 + first.len()) as u64);
        *lock(&disk.room) = 20;
        t.from_file(prompt_from_file(2).as_bytes());
        assert!(!t.limit_reached());
        *lock(&disk.room) = all;
        t.from_file(prompt_from_file(1).as_bytes());
        assert!(t.limit_reached());
        assert_eq!(disk.file.text(), second[..20]);
    }

    // spec(ap trace): In any other run, a turn that its run's end cut short has no answer.
    // spec(ap trace): In any other run, `ap/model` is the model that its harness kept with the turn, or else with the run's session.
    // spec(ap trace): `ap/usage` and `ap/model` are only on a turn's answer, and never on one that is an error.
    #[test]
    fn a_turn_from_a_file_keeps_its_own_tokens_and_model_and_only_its_own_answer() {
        let buf = Buffer::default();
        let mut t = filed(&buf, MAX_TRANSCRIPT_BYTES);
        let answer = |id: i64, meta: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"result":{{"stopReason":"end_turn","_meta":{meta}}}}}"#
            )
        };
        let usage =
            r#"{"ap/time":"1999-01-01T00:00:00Z","ap/usage":{"inputTokens":7},"ap/model":"opus"}"#;
        // An answer to no open turn, and what no transcript holds, is left
        // out.
        t.from_file(answer(1, usage).as_bytes());
        t.from_file(b"{");
        t.from_file(prompt_from_file(1).as_bytes());
        t.from_file(prompt_from_file(2).as_bytes());
        // One with a count that the spec doesn't allow answers nothing.
        t.from_file(answer(1, r#"{"ap/usage":{"inputTokens":-1}}"#).as_bytes());
        t.from_file(answer(1, usage).as_bytes());
        t.from_file(answer(1, usage).as_bytes());
        t.from_file(
            br#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"no more tokens"}}"#,
        );
        t.from_file(prompt_from_file(3).as_bytes());

        let kept = buf.lines();
        let kinds: Vec<_> = (kept.iter())
            .map(|(message, _)| match message {
                Message::Request { id, .. } => (id.clone(), "prompt"),
                Message::Response { id, result: Ok(_) } => (id.clone(), "answer"),
                Message::Response { id, .. } => (id.clone(), "error"),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                (Id::Number(1), "prompt"),
                (Id::Number(2), "prompt"),
                (Id::Number(1), "answer"),
                (Id::Number(2), "error"),
                (Id::Number(3), "prompt"),
            ]
        );
        let meta = &kept[2].1;
        // The time is when `ap` kept it, whatever the guest says.
        assert_eq!(meta.time.as_deref(), Some("2026-12-01T10:00:00Z"));
        assert_eq!(meta.model.as_deref(), Some("opus"));
        assert_eq!(meta.usage.and_then(|usage| usage.input_tokens), Some(7));
        assert!(
            buf.text()
                .contains("the agent's turn failed: no more tokens")
        );
    }

    // spec(ap trace): `ap` keeps no message longer than 4 MiB, as a session drops a longer update (see [Messages](#messages)).
    // spec(ap trace): `ap` keeps no message that would take it past that, and none after it, and the run goes on.
    #[test]
    fn what_a_file_holds_stays_within_a_transcript_s_bounds() {
        let buf = Buffer::default();
        let mut t = filed(&buf, MAX_TRANSCRIPT_BYTES);
        // It holds no turn's ID that is too long.
        let prompt = prompt_from_file(0);
        for (length, open) in [(MAX_TURN_ID + 1, 0), (MAX_TURN_ID, 1)] {
            let id = format!(r#""id":"{}""#, "i".repeat(length));
            let mut t = filed(&Buffer::default(), MAX_TRANSCRIPT_BYTES);
            t.from_file(prompt.replacen(r#""id":0"#, &id, 1).as_bytes());
            assert_eq!(t.open_turns.len(), open);
        }

        // It takes no more open turns than it answers.
        for id in 0..2 * MAX_OPEN_TURNS as i64 {
            t.from_file(prompt_from_file(id).as_bytes());
        }
        assert_eq!(t.open_turns.len(), MAX_OPEN_TURNS);
        assert_eq!(buf.text().lines().count(), MAX_OPEN_TURNS);

        // As long as a message may be, it is too long with its time.
        let said = |text: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"{text}"}}}}}}}}"#
            )
        };
        let longest = said(&"a".repeat(acp::MAX_MESSAGE - said("").len()));
        assert_eq!(longest.len(), acp::MAX_MESSAGE);
        let buf = Buffer::default();
        let mut t = filed(&buf, 1000);
        t.from_file(longest.as_bytes());
        assert_eq!((buf.text(), t.limit_reached()), (String::new(), false));

        for _ in 0..1000 {
            t.from_file(said("more").as_bytes());
        }
        assert!(t.limit_reached());
        assert!(buf.text().len() <= 1000 && !buf.lines().is_empty());
    }

    // spec(Turns): A file's path in an update, as a tool call's location or as a diff's `path`, is its host path, when the file is inside a share.
    // spec(Turns): A guest path outside every share is never given as either, because a client would open your host's file of that name.
    // spec(Turns): Such a path that ends with `/`, as a directory's can, keeps that `/`.
    #[test]
    fn session_transcript_maps_share_paths_and_strips_guest_paths_outside_shares() {
        let buf = Buffer::default();
        let shares = vec![
            Share {
                guest: PathBuf::from("/home/agent/work"),
                host: PathBuf::from("/host/work"),
            },
            Share {
                guest: PathBuf::from("/data/notes.txt"),
                host: PathBuf::from("/host/notes.txt"),
            },
        ];
        let mut t = SessionTranscript::new(
            "k3x9q2mf".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            shares,
            buf.clone(),
            || {},
        );
        let guest_paths = [
            "/home/agent/work/src/main.rs",
            "/etc/passwd",
            "/home/agent/work/../../etc/shadow",
            "/home/agent/work/./a.rs",
            "/home/agent/work//a.rs",
            "/home/agent/workspace/a.rs",
            "relative.rs",
            "/data/notes.txt",
            "/home/agent/work",
            "/home/agent/work/a\0b.rs",
            "/home/agent/work/src/",
        ];
        let locations: Vec<Location> = guest_paths
            .iter()
            .enumerate()
            .map(|(i, p)| Location {
                path: (*p).to_owned(),
                line: Some(i as u32 + 1),
            })
            .collect();
        let content = vec![
            ToolContent::Diff {
                path: "/home/agent/work/a.rs".to_owned(),
                old_text: Some("old".to_owned()),
                new_text: "new".to_owned(),
            },
            ToolContent::Diff {
                path: "/etc/hosts".to_owned(),
                old_text: None,
                new_text: "bad".to_owned(),
            },
            ToolContent::Content(Content::Text("/etc/hosts".to_owned())),
            ToolContent::Diff {
                path: "/data/notes.txt".to_owned(),
                old_text: None,
                new_text: "ok".to_owned(),
            },
        ];
        let upd = Message::Notification(Notification::Update {
            session_id: "g".to_owned(),
            update: SessionUpdate::ToolCall(acp::ToolCall {
                id: "c1".to_owned(),
                title: "Edit".to_owned(),
                kind: acp::ToolKind::Edit,
                status: ToolStatus::Completed,
                content,
                locations,
                raw_input: None,
                raw_output: None,
            }),
        })
        .write()
        .unwrap();
        t.from_guest(upd.as_bytes(), None);

        let upd_update = Message::Notification(Notification::Update {
            session_id: "g".to_owned(),
            update: SessionUpdate::ToolCallUpdate(ToolCallUpdate {
                id: "c1".to_owned(),
                locations: Some(vec![
                    Location {
                        path: "/home/agent/work/b.rs".to_owned(),
                        line: Some(2),
                    },
                    Location {
                        path: "/etc/passwd".to_owned(),
                        line: Some(3),
                    },
                ]),
                content: Some(vec![
                    ToolContent::Diff {
                        path: "/home/agent/work/b.rs".to_owned(),
                        old_text: None,
                        new_text: "x".to_owned(),
                    },
                    ToolContent::Diff {
                        path: "/etc/shadow".to_owned(),
                        old_text: None,
                        new_text: "y".to_owned(),
                    },
                ]),
                ..ToolCallUpdate::default()
            }),
        })
        .write()
        .unwrap();
        t.from_guest(upd_update.as_bytes(), None);

        let parsed = buf.lines();
        assert_eq!(parsed.len(), 2);
        let Message::Notification(Notification::Update {
            update: SessionUpdate::ToolCall(call),
            ..
        }) = &parsed[0].0
        else {
            panic!("expected tool_call");
        };
        assert_eq!(
            call.locations,
            vec![
                Location {
                    path: "/host/work/src/main.rs".to_owned(),
                    line: Some(1),
                },
                Location {
                    path: "/host/notes.txt".to_owned(),
                    line: Some(8),
                },
                Location {
                    path: "/host/work".to_owned(),
                    line: Some(9),
                },
                Location {
                    path: "/host/work/src/".to_owned(),
                    line: Some(11),
                },
            ]
        );
        assert_eq!(
            call.content,
            vec![
                ToolContent::Diff {
                    path: "/host/work/a.rs".to_owned(),
                    old_text: Some("old".to_owned()),
                    new_text: "new".to_owned(),
                },
                ToolContent::Content(Content::Text("/etc/hosts".to_owned())),
                ToolContent::Diff {
                    path: "/host/notes.txt".to_owned(),
                    old_text: None,
                    new_text: "ok".to_owned(),
                },
            ]
        );
        let Message::Notification(Notification::Update {
            update: SessionUpdate::ToolCallUpdate(call_upd),
            ..
        }) = &parsed[1].0
        else {
            panic!("expected tool_call_update");
        };
        assert_eq!(
            call_upd.locations,
            Some(vec![Location {
                path: "/host/work/b.rs".to_owned(),
                line: Some(2),
            }])
        );
        assert_eq!(
            call_upd.content,
            Some(vec![ToolContent::Diff {
                path: "/host/work/b.rs".to_owned(),
                old_text: None,
                new_text: "x".to_owned(),
            }])
        );
    }

    // spec(ap trace): In a session, `ap/model` is the model that its harness reports as the session starts, when its name is 1 to 256 bytes of printable ASCII with no space, as [MODEL](#model) says, and is absent otherwise.
    // spec(ap trace): `ap/model` is absent where the harness reported no model, and `ap/usage` where it reported no tokens.
    #[test]
    fn session_transcript_stamps_ap_model_only_from_valid_model_recorder_report() {
        let scratch = Scratch::new("transcript-model");
        let valid_cases = [
            (Some(b"claude-opus-5-5".as_slice()), Some("claude-opus-5-5")),
            (None, None),
            (Some(b"".as_slice()), None),
            (Some(b"bad model".as_slice()), None),
            (Some(b"bad\nmodel".as_slice()), None),
        ];
        for (raw, expected) in valid_cases {
            let mut recorder = recorder("r1".to_owned(), &scratch.0, Harness::Claude, None);
            if let Some(raw) = raw {
                recorder.report(raw);
            }
            assert_eq!(recorder.model(), expected);

            let buf = Buffer::default();
            let mut t = SessionTranscript::new(
                "r1".to_owned(),
                ("coder".to_owned(), Credential::Unkept),
                Vec::new(),
                buf.clone(),
                || {},
            );
            t.from_client(&prompt("hi"));
            // Even if a guest tries to smuggle an `ap/model` in `_meta`, only
            // `ModelRecorder::model()` is used; valid `ap/usage` is preserved.
            let forged = br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn","_meta":{"ap/model":"forged-model"}}}"#;
            t.from_guest(forged, recorder.model());
            let parsed = buf.lines();
            assert_eq!(parsed.len(), 2);
            assert_eq!(parsed[1].1.model.as_deref(), expected);
            assert!(parsed[1].1.usage.is_none());

            // Valid `ap/usage` on a turn's answer is preserved.
            t.from_client(&prompt("with usage"));
            let with_usage = br#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn","_meta":{"ap/usage":{"inputTokens":12,"outputTokens":8,"totalTokens":20}}}}"#;
            t.from_guest(with_usage, recorder.model());
            let parsed = buf.lines();
            assert_eq!(parsed.len(), 4);
            assert_eq!(
                parsed[3].1.usage,
                Some(TurnUsage {
                    input_tokens: Some(12),
                    output_tokens: Some(8),
                    ..TurnUsage::default()
                })
            );
        }
    }

    // spec(ap trace): In a session, a turn that its run's end cut short has the answer that its client got, if it got one (see [Turns](#turns)).
    #[test]
    fn session_transcript_records_cut_short_turn_answer_only_when_client_got_one() {
        // Case 1: client cancelled, then run ended -> cancelled answer with ap/time & ap/model.
        let buf = Buffer::default();
        let mut t = SessionTranscript::new(
            "r1".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            || {},
        );
        t.from_client(&prompt("work"));
        let cancel = Message::Notification(Notification::Cancel {
            session_id: "r1".to_owned(),
        })
        .write()
        .unwrap();
        t.from_client(cancel.as_bytes());
        t.end("the harness exited with status 143", Some("m1"));
        let parsed = buf.lines();
        assert_eq!(parsed.len(), 2);
        let Message::Response {
            id: Id::Number(1),
            result: Ok(result),
        } = &parsed[1].0
        else {
            panic!("expected prompt response, got {:?}", parsed[1].0);
        };
        assert_eq!(
            Answer::read(Method::Prompt, result).unwrap(),
            Answer::Prompt {
                stop_reason: StopReason::Cancelled,
            }
        );
        assert_eq!(parsed[1].1.model.as_deref(), Some("m1"));
        assert!(parsed[1].1.time.is_some());

        // Case 2: run stopped while client still connected -> error answer with no _meta.
        let buf = Buffer::default();
        let mut t = SessionTranscript::new(
            "r2".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            || {},
        );
        t.from_client(&prompt("work"));
        t.end("the harness exited with status 137", Some("m1"));
        let parsed = buf.lines();
        assert_eq!(parsed.len(), 2);
        assert!(matches!(
            &parsed[1].0,
            Message::Response {
                id: Id::Number(1),
                result: Err(err),
            } if err.code == Error::INTERNAL && err.message.contains("137")
        ));
        assert_eq!(parsed[1].1, TranscriptMeta::default());

        // Case 3: client disconnected (hung up via Stop) -> got no answer,
        // so transcript has no answer, and late messages after end are ignored.
        let buf = Buffer::default();
        let mut t = SessionTranscript::new(
            "r3".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            || {},
        );
        t.from_client(&prompt("work"));
        t.stop_received();
        t.end("the harness exited with status 0", Some("m1"));
        t.from_client(&prompt("after end"));
        let parsed = buf.lines();
        assert_eq!(parsed.len(), 1);

        // Case 4: session/close sends Cancel then Stop -> client gets Cancelled.
        let buf = Buffer::default();
        let mut t = SessionTranscript::new(
            "r4".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            || {},
        );
        t.from_client(&prompt("work"));
        let cancel = Message::Notification(Notification::Cancel {
            session_id: "r4".to_owned(),
        })
        .write()
        .unwrap();
        t.from_client(cancel.as_bytes());
        t.stop_received();
        t.end("the harness exited with status 0", Some("m1"));
        let parsed = buf.lines();
        assert_eq!(parsed.len(), 2);
        let Message::Response {
            result: Ok(result), ..
        } = &parsed[1].0
        else {
            panic!("expected cancelled response");
        };
        assert_eq!(
            Answer::read(Method::Prompt, result).unwrap(),
            Answer::Prompt {
                stop_reason: StopReason::Cancelled,
            }
        );
    }

    /// A turn's stop reason and tokens, or its error's code and message.
    type TurnEnd = Result<(StopReason, Option<TurnUsage>), (i32, String)>;

    /// How a turn ends for a session's client, and in its transcript, when
    /// the guest answers its prompt with `answer`, a `result` or an `error`,
    /// after the client `cancelled` it or not, and its agent has `credential`.
    fn turn_ends(answer: &str, cancelled: bool, credential: Credential) -> [TurnEnd; 2] {
        let mut server = control::Connection::new(None);
        let mut hear = |line: &str| {
            let message = acp::read(line.as_bytes());
            server.from_client(message, &control::LinkedFiles::new())
        };
        hear(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#);
        let mut effects = hear(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/","mcpServers":[],"_meta":{"ap/agent":"coder"}}}"#,
        );
        let Some(control::Effect::Start(id, start)) = effects.pop() else {
            panic!("the session doesn't start");
        };
        let started = Started {
            name: "k3x9q2mf".to_owned(),
            shares: Vec::new(),
            policy: Policy {
                default: Sign::Deny,
                rules: Vec::new(),
            },
            credential: credential.clone(),
            run: (),
        };
        server.started(id, start, Ok(started));

        // The transcript gets what the session's run does.
        let buf = Buffer::default();
        let mut t = filed(&buf, MAX_TRANSCRIPT_BYTES);
        t.credential = credential;
        let mut turn = None;
        let cancel =
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"k3x9q2mf"}}"#;
        let work = r#"{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"k3x9q2mf","prompt":[{"type":"text","text":"hi"}]}}"#;
        for line in [Some(work), cancelled.then_some(cancel)]
            .into_iter()
            .flatten()
        {
            let message = acp::read(line.as_bytes());
            for effect in server.from_client(message, &control::LinkedFiles::new()) {
                let control::Effect::Send(_, line) = effect else {
                    continue;
                };
                if let Ok(Message::Request {
                    id: Id::Number(id), ..
                }) = acp::read(line.as_bytes())
                {
                    turn = Some(id);
                }
                t.from_client(line.as_bytes());
            }
        }
        let turn = turn.expect("the prompt reaches the run");
        let answer = format!(r#"{{"jsonrpc":"2.0","id":{turn},{answer}}}"#);
        t.from_guest(answer.as_bytes(), Some("opus"));
        let mut effects = server.from_run("k3x9q2mf", answer.as_bytes());
        if let [control::Effect::Stop(_)] = effects[..] {
            t.stop_received();
            t.end("stopped", Some("opus"));
            effects = server.ended("k3x9q2mf", "stopped");
        }
        let Some(control::Effect::Write(client)) = effects.pop() else {
            panic!("the client gets no answer");
        };
        let kept = buf.text();
        [client.as_str(), kept.lines().last().unwrap()].map(|line| {
            let Ok(Message::Response { result, .. }) = acp::read(line.as_bytes()) else {
                panic!("not an answer: {line}");
            };
            let result = result.map_err(|error| (error.code, error.message))?;
            match Answer::read_with_meta(Method::Prompt, &result).unwrap() {
                (Answer::Prompt { stop_reason }, meta) => Ok((stop_reason, meta.usage)),
                (other, _) => panic!("not a turn's answer: {other:?}"),
            }
        })
    }

    // spec(ap trace): A run's transcript holds its turns as the Agent Client Protocol's (ACP) messages, as a session of [`ap api`](#ap-api) has them.
    #[test]
    fn an_answer_ends_a_turn_the_same_way_for_the_client_and_in_the_transcript() {
        let good = r#""result":{"stopReason":"end_turn","_meta":{"ap/usage":{"inputTokens":10,"outputTokens":5,"totalTokens":15}}}"#;
        let usage = Some(TurnUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            ..TurnUsage::default()
        });
        for (cancelled, stop_reason) in
            [(false, StopReason::EndTurn), (true, StopReason::Cancelled)]
        {
            let [client, transcript] = turn_ends(good, cancelled, Credential::Unkept);
            assert_eq!(client, Ok((stop_reason, usage)));
            assert_eq!(transcript, client);
        }
        let refused = [
            // A total that isn't the sum of the other two.
            r#""result":{"stopReason":"end_turn","_meta":{"ap/usage":{"inputTokens":10,"outputTokens":5,"totalTokens":99}}}"#,
            // Good tokens beside a model with no name.
            r#""result":{"stopReason":"end_turn","_meta":{"ap/usage":{"inputTokens":10},"ap/model":""}}"#,
            // Good tokens beside a stop reason that ACP doesn't have.
            r#""result":{"stopReason":"bogus","_meta":{"ap/usage":{"inputTokens":10}}}"#,
        ];
        for result in refused {
            let [client, transcript] = turn_ends(result, false, Credential::Unkept);
            let (code, why) = client.as_ref().unwrap_err();
            assert_eq!(*code, Error::INTERNAL);
            assert!(
                why.starts_with("the agent's answer to the prompt is refused: "),
                "{why}"
            );
            assert_eq!(transcript, client, "{result}");
            // A cancelled turn ends as cancelled all the same, with no tokens.
            let [client, transcript] = turn_ends(result, true, Credential::Unkept);
            assert_eq!(client, Ok((StopReason::Cancelled, None)));
            assert_eq!(transcript, client, "{result}");
        }
    }

    // spec(ap trace): In a session, a turn that its run's end cut short has the answer that its client got, if it got one (see [Turns](#turns)).
    #[test]
    fn session_transcript_names_what_signs_the_agent_in_as_its_client_is_told() {
        let failed = r#""error":{"code":-32000,"message":"Not logged in"}"#;
        let credentials = [
            Credential::Login,
            Credential::Variable("ANTHROPIC_API_KEY".to_owned()),
            Credential::Unkept,
        ];
        let told = credentials.map(|credential| {
            let [client, transcript] = turn_ends(failed, false, credential);
            assert_eq!(transcript, client);
            let (code, why) = client.unwrap_err();
            assert_eq!(code, Error::INTERNAL);
            why
        });
        assert!(told[0].contains("`ap run coder -p \"\"`"), "{told:?}");
        assert!(told[1].contains("`ANTHROPIC_API_KEY`"), "{told:?}");
        assert!(told[2].contains("`AUTH login`"), "{told:?}");
    }

    // spec(ap trace): `ap` keeps no message longer than 4 MiB, as a session drops a longer update (see [Messages](#messages)).
    // spec(ap trace): A run's transcript holds at most 256 MiB.
    // spec(ap trace): `ap` keeps no message that would take it past that, and none after it, and the run goes on.
    #[test]
    fn session_transcript_enforces_4mib_message_limit_and_256mib_transcript_limit() {
        assert_eq!(MAX_TRANSCRIPT_BYTES, 256 * 1024 * 1024);

        // 4 MiB per-message limit: an update just under 4 MiB that adding
        // `ap/time` pushes past 4 MiB (or raw bytes > 4 MiB) is dropped, and
        // subsequent messages are still kept.
        let buf = Buffer::default();
        let mut t = SessionTranscript::new(
            "r1".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            || {},
        );
        let huge = text(&"a".repeat(acp::MAX_MESSAGE - 200));
        // Even if raw input is accepted by `acp::read` or rejected as TooLong,
        // it must not be written past 4 MiB.
        t.from_guest(&huge, None);
        let over_raw = vec![b'x'; acp::MAX_MESSAGE + 1];
        t.from_guest(&over_raw, None);
        // Subsequent normal message IS kept.
        t.from_guest(&text("after huge"), None);
        assert!(!t.limit_reached());
        let parsed = buf.lines();
        assert_eq!(parsed.len(), 1);
        assert!(matches!(
            &parsed[0].0,
            Message::Notification(Notification::Update {
                update: SessionUpdate::AgentMessage(Content::Text(s)),
                ..
            }) if s == "after huge"
        ));

        // Transcript byte limit: stop keeping once a message would exceed the
        // limit, fire `on_limit` once, and keep no smaller message after it.
        let buf = Buffer::default();
        let limited_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = limited_calls.clone();
        let first_msg = text("hello");
        // Measure one line's size with a generous limit first.
        let probe = Buffer::default();
        let mut probe_t = SessionTranscript::with_limit_and_clock(
            "r2".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            probe.clone(),
            MAX_TRANSCRIPT_BYTES,
            || {},
            || "2026-12-01T10:00:00Z".to_owned(),
        );
        probe_t.from_guest(&first_msg, None);
        let one_line = probe.text().len() as u64;

        // Allow room for the first message plus 20 bytes of slack (not enough
        // for a second message, even a tiny one after a large rejected one).
        let mut t = SessionTranscript::with_limit_and_clock(
            "r2".to_owned(),
            ("coder".to_owned(), Credential::Unkept),
            Vec::new(),
            buf.clone(),
            one_line + 150,
            move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            },
            || "2026-12-01T10:00:00Z".to_owned(),
        );
        t.from_guest(&first_msg, None);
        assert!(!t.limit_reached());
        // This second message exceeds the remaining 150 bytes -> rejected, limit tripped.
        t.from_guest(&text(&"z".repeat(200)), None);
        assert!(t.limit_reached());
        assert_eq!(limited_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A tiny message that WOULD fit in the remaining 150 bytes is NOT kept either!
        t.from_guest(&text("a"), None);
        assert_eq!(limited_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(buf.lines().len(), 1);
        assert!(buf.text().len() as u64 <= one_line + 150);
    }
}
