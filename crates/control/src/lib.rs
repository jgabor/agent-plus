//! The control API's server: the Agent Client Protocol (ACP), at its stable
//! version 1, on one client's stream, against the runs that a [`Host`]
//! starts.
//!
//! [`serve`] reads one JSON-RPC message per line from the client, with
//! `acp`'s strict and bounded reader, and answers it. A session is a run that
//! the host starts, and its ID is the run's name. A session's run gives the
//! bytes of each ACP message that its guest sends, and the guest chose every
//! byte. Of those, the server passes the client only a session's update, a
//! permission request, and the answer to a prompt, and drops every other
//! message. It writes the fields that it owns over what the guest sent: the
//! session's ID, and the host path of a file inside a share. A guest path
//! outside every share is never given as a file's location.
//!
//! [`Connection`] decides what each message does, and does no I/O. It returns
//! [`Effect`]s, which `serve` carries out. The connection has a thread that
//! reads the client, and each session has one that reads its run.

#![forbid(unsafe_code)]

use acp::{
    AgentCapabilities, AgentInfo, Answer, Content, Error, Id, Location, Message, Method,
    NewSession, Notification, Outcome, Refusal, Request, RequestPermission, RunInfo, SessionInfo,
    SessionUpdate, StopReason, ToolCallUpdate, ToolContent, Value,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, Scope};

/// ACP's error for a session, or another resource, that isn't there.
pub const NOT_FOUND: i32 = -32002;

/// The most questions that one session's run can have open with the client.
/// A question past it is answered as cancelled, so a guest that asks without
/// end holds a bounded amount of your host's memory.
pub const MAX_QUESTIONS: usize = 16;

/// What `ap` offers, in its answer to `initialize`.
const CAPABILITIES: AgentCapabilities = AgentCapabilities {
    load_session: false,
    image: false,
    audio: false,
    embedded_context: true,
    mcp_http: false,
    mcp_sse: false,
    list: true,
    close: true,
    ap_agents: true,
    ap_runs: true,
};

/// What the server needs of your host: what your store holds, what runs, and
/// a way to start a session's run.
pub trait Host: Sync {
    type Run: Run;

    /// The agents in your store, in any order.
    fn agents(&self) -> Vec<AgentInfo>;

    /// Every active run, newest first, as `ap ps` lists them.
    fn runs(&self) -> Vec<RunInfo>;

    /// Starts a session's run, or gives the error that answers its
    /// `session/new`.
    fn start(&self, start: &Start) -> Result<Started<Self::Run>, Error>;

    /// Tells you something, on standard error.
    fn warn(&self, warning: &str);
}

/// A session's run, which one thread reads while another sends it messages.
pub trait Run: Send + Sync {
    /// Sends `message` to the run's guest. It doesn't wait for the guest to
    /// read it, and a run that ended drops it.
    fn send(&self, message: &Message);

    /// The bytes of the next message that the run's guest sends, or why the
    /// run ended, in your host's words. It waits for one or the other.
    fn receive(&self) -> Result<Vec<u8>, String>;

    /// Ends the run, after which [`Run::receive`] says why it ended.
    fn stop(&self);
}

/// The run that a `session/new` asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    /// The agent that `ap/agent` names, or the one that `ap acp` runs.
    pub agent: String,
    /// The client's working directory, as it sent it.
    pub cwd: String,
    /// `ap/network`: rules, each as `ap run --network` takes one.
    pub network: Vec<String>,
    /// `ap/share`: whether `cwd` is shared.
    pub share: bool,
}

/// A session's run, as the host started it.
pub struct Started<R> {
    /// The run's name, which is the session's ID.
    pub name: String,
    /// The run's shares, which say a file's host path.
    pub shares: Vec<Share>,
    pub run: R,
}

/// Where a share is, in the guest and on your host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    /// An absolute path, with no `.` or `..` in it.
    pub guest: PathBuf,
    pub host: PathBuf,
}

/// What the server does, in the order that a [`Connection`] gives.
pub enum Effect<R> {
    /// Writes a message to the client.
    Write(Message),
    /// Sends a message to a session's run.
    Send(Arc<R>, Message),
    /// Asks the host to start the run that the `session/new` with this ID
    /// asks for, and gives what the host did to [`Connection::started`].
    Start(Id, Start),
    /// Reads a new session's run, which has this ID, until it ends, and gives
    /// each message to [`Connection::from_run`], and its end to
    /// [`Connection::ended`].
    Relay(String, Arc<R>),
    /// Stops a session's run.
    Stop(Arc<R>),
}

/// Serves the control API to one client, which writes `input` and reads
/// `output`, until `input` ends or fails. `agent` is the one agent that
/// `ap acp` runs, and `None` for `ap api`. It then stops each run that the
/// client started, and returns once each one has ended.
pub fn serve<H: Host>(host: &H, agent: Option<&str>, input: impl Read, output: impl Write + Send) {
    let server = Server {
        host,
        connection: Mutex::new(Connection::new(host, agent)),
        output: Mutex::new(output),
    };
    thread::scope(|scope| {
        let mut input = BufReader::new(input);
        while let Some(line) = read_line(&mut input) {
            let message = line.and_then(|line| acp::read(&line));
            let effects = lock(&server.connection).from_client(message);
            server.perform(scope, effects);
        }
        let effects = lock(&server.connection).hang_up();
        server.perform(scope, effects);
    });
}

/// What the threads of one connection share.
struct Server<'a, H: Host, W> {
    host: &'a H,
    connection: Mutex<Connection<'a, H>>,
    output: Mutex<W>,
}

impl<H: Host, W: Write + Send> Server<'_, H, W> {
    /// Carries out `effects`, with no lock held, so that a client or a run
    /// that is slow to read holds up no other.
    fn perform<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        effects: Vec<Effect<H::Run>>,
    ) {
        for effect in effects {
            match effect {
                Effect::Write(message) => self.write(&message),
                Effect::Send(run, message) => run.send(&message),
                Effect::Start(id, start) => {
                    let started = self.host.start(&start);
                    let effects = lock(&self.connection).started(id, start, started);
                    self.perform(scope, effects);
                }
                Effect::Relay(session, run) => {
                    scope.spawn(move || self.relay(scope, &session, &*run));
                }
                Effect::Stop(run) => run.stop(),
            }
        }
    }

    /// Passes on what a session's run sends, until it ends.
    fn relay<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, session: &str, run: &H::Run) {
        loop {
            let (effects, ended) = match run.receive() {
                Ok(bytes) => (lock(&self.connection).from_run(session, &bytes), false),
                Err(why) => (lock(&self.connection).ended(session, &why), true),
            };
            self.perform(scope, effects);
            if ended {
                return;
            }
        }
    }

    /// Writes `message` to the client on a line of its own. A message too
    /// long to write, as an update that host paths made longer, is dropped,
    /// and so is one that the client can no longer read.
    fn write(&self, message: &Message) {
        let Ok(mut line) = message.write() else {
            return;
        };
        line.push('\n');
        let mut output = lock(&self.output);
        if output.write_all(line.as_bytes()).is_ok() {
            output.flush().ok();
        }
    }
}

/// The lock, whether or not a thread that held it panicked. A panic still
/// ends `serve`, once the client hangs up and each run has ended.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The next line of `input`, without its line feed, or [`Refusal::TooLong`]
/// for one longer than [`acp::MAX_MESSAGE`], which is skipped and not kept.
/// `None` once `input` ends or fails.
fn read_line(input: &mut impl BufRead) -> Option<Result<Vec<u8>, Refusal>> {
    let mut line = Vec::new();
    let mut long = false;
    loop {
        let buffer = match input.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let end = buffer.iter().position(|byte| *byte == b'\n');
        let ended = end.is_some() || buffer.is_empty();
        let part = &buffer[..end.unwrap_or(buffer.len())];
        long |= line.len() + part.len() > acp::MAX_MESSAGE;
        match long {
            true => line.clear(),
            false => line.extend_from_slice(part),
        }
        let taken = end.map_or(buffer.len(), |end| end + 1);
        input.consume(taken);
        if ended {
            return match long {
                true => Some(Err(Refusal::TooLong)),
                false => (taken > 0 || !line.is_empty()).then_some(Ok(line)),
            };
        }
    }
}

/// One client's connection: the sessions it started, and what their runs
/// have asked and been asked. It decides what each message does, and does no
/// I/O.
pub struct Connection<'a, H: Host> {
    host: &'a H,
    /// The agent that `ap acp` runs, or `None` for `ap api`.
    agent: Option<&'a str>,
    initialized: bool,
    /// The sessions that this connection started, by ID, until each one's
    /// run ends.
    sessions: BTreeMap<String, Session<H::Run>>,
    /// The ID of the last request that the server sent, to the client or to
    /// a run.
    sent: i64,
}

struct Session<R> {
    run: Arc<R>,
    cwd: String,
    shares: Vec<Share>,
    /// The prompts sent to the run, by the ID of the request to it.
    prompts: BTreeMap<i64, Prompt>,
    /// The ID of each question that the run asked, and the client hasn't
    /// answered, by the ID of the request to the client.
    questions: BTreeMap<i64, Id>,
    /// The `session/close` requests, which are answered once the run ends.
    closes: Vec<Id>,
}

struct Prompt {
    /// The ID of the client's request.
    id: Id,
    /// Whether the client cancelled the turn, which then ends as cancelled.
    cancelled: bool,
}

impl<'a, H: Host> Connection<'a, H> {
    /// A connection of `ap acp` when `agent` is given, and of `ap api` when
    /// it isn't.
    pub fn new(host: &'a H, agent: Option<&'a str>) -> Self {
        Connection {
            host,
            agent,
            initialized: false,
            sessions: BTreeMap::new(),
            sent: 0,
        }
    }

    /// What a message from the client does, or what answers one that
    /// `acp::read` refused.
    pub fn from_client(&mut self, message: Result<Message, Refusal>) -> Vec<Effect<H::Run>> {
        match message {
            Ok(Message::Request { id, request }) => self.request(id, request),
            Ok(Message::Notification(Notification::Cancel { session_id })) => {
                self.cancel(&session_id)
            }
            Ok(Message::Response { id, result }) => self.answered(&id, result),
            // A client reports no turn, and a notification that `ap` doesn't
            // know, or can't read, is ignored.
            Ok(Message::Notification(Notification::Update { .. }))
            | Err(Refusal::UnknownMethod { id: None, .. } | Refusal::Invalid { id: None, .. }) => {
                Vec::new()
            }
            Err(refusal) => {
                let id = match &refusal {
                    Refusal::UnknownMethod { id: Some(id), .. }
                    | Refusal::Invalid { id: Some(id), .. } => id.clone(),
                    _ => Id::Null,
                };
                vec![answer(id, Err(error(refusal.code(), refused(refusal))))]
            }
        }
    }

    fn request(&mut self, id: Id, request: Request) -> Vec<Effect<H::Run>> {
        let answered = match request {
            Request::Initialize { .. } => {
                self.initialized = true;
                Ok(Answer::Initialize {
                    protocol_version: acp::VERSION,
                    capabilities: CAPABILITIES,
                })
            }
            // `ap` asks this of a client, and answers it for no one.
            Request::RequestPermission(_) => Err(error(
                Error::METHOD_NOT_FOUND,
                "`ap` doesn't answer session/request_permission",
            )),
            _ if !self.initialized => Err(error(
                Error::INVALID_REQUEST,
                "a connection starts with initialize",
            )),
            Request::NewSession(new) => return self.new_session(id, new),
            Request::Prompt { session_id, prompt } => return self.prompt(id, &session_id, prompt),
            Request::CloseSession { session_id } => return self.close(id, &session_id),
            Request::ListSessions { cwd, .. } => Ok(Answer::ListSessions {
                sessions: (self.sessions.iter())
                    .filter(|(_, session)| cwd.as_ref().is_none_or(|cwd| *cwd == session.cwd))
                    .map(|(session_id, session)| SessionInfo {
                        session_id: session_id.clone(),
                        cwd: session.cwd.clone(),
                    })
                    .collect(),
            }),
            Request::Agents => {
                let mut agents = self.host.agents();
                agents.sort_by(|one, other| one.name.cmp(&other.name));
                Ok(Answer::Agents(agents))
            }
            Request::Runs => Ok(Answer::Runs(self.host.runs())),
        };
        vec![answer(id, answered)]
    }

    fn new_session(&mut self, id: Id, new: NewSession) -> Vec<Effect<H::Run>> {
        let refuse = |why: String| vec![answer(id.clone(), Err(error(Error::INVALID_PARAMS, why)))];
        if !new.additional_directories.is_empty() {
            return refuse("a session takes no additionalDirectories".into());
        }
        if new.system_prompt.is_some() {
            return refuse("a session takes no systemPrompt".into());
        }
        let agent = match (self.agent, new.agent) {
            (Some(ours), Some(named)) if named != ours => {
                return refuse(format!(
                    "this server runs only {ours}, and ap/agent names {named}"
                ));
            }
            (Some(ours), _) => ours.to_string(),
            (None, Some(named)) => named,
            (None, None) => {
                return refuse("session/new names its agent in _meta, as ap/agent".into());
            }
        };
        if !new.mcp_servers.is_empty() {
            self.host.warn(&format!(
                "ap starts none of the {} MCP servers that the client sent, because an agent's MCP servers come from its Agentfile",
                new.mcp_servers.len()
            ));
        }
        let start = Start {
            agent,
            cwd: new.cwd,
            network: new.network,
            share: new.share,
        };
        vec![Effect::Start(id, start)]
    }

    /// What the server does once the host started the run that the
    /// `session/new` with this ID asked for, or failed to.
    pub fn started(
        &mut self,
        id: Id,
        start: Start,
        started: Result<Started<H::Run>, Error>,
    ) -> Vec<Effect<H::Run>> {
        let started = match started {
            Ok(started) => started,
            Err(failed) => return vec![answer(id, Err(failed))],
        };
        let run = Arc::new(started.run);
        let session = Session {
            run: run.clone(),
            cwd: start.cwd,
            shares: started.shares,
            prompts: BTreeMap::new(),
            questions: BTreeMap::new(),
            closes: Vec::new(),
        };
        self.sessions.insert(started.name.clone(), session);
        let session_id = started.name.clone();
        // The client learns the session's ID before anything its run sends.
        vec![
            answer(id, Ok(Answer::NewSession { session_id })),
            Effect::Relay(started.name, run),
        ]
    }

    fn prompt(&mut self, id: Id, session_id: &str, prompt: Vec<Content>) -> Vec<Effect<H::Run>> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return vec![not_found(id, session_id)];
        };
        let sent = next(&mut self.sent);
        session.prompts.insert(
            sent,
            Prompt {
                id,
                cancelled: false,
            },
        );
        let request = Request::Prompt {
            session_id: session_id.to_string(),
            prompt,
        };
        vec![Effect::Send(
            session.run.clone(),
            Message::Request {
                id: Id::Number(sent),
                request,
            },
        )]
    }

    /// Cancels the session's turn, and answers each question that its run
    /// asked as cancelled, as ACP asks a client to.
    fn cancel(&mut self, session_id: &str) -> Vec<Effect<H::Run>> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Vec::new();
        };
        for prompt in session.prompts.values_mut() {
            prompt.cancelled = true;
        }
        let cancel = Notification::Cancel {
            session_id: session_id.to_string(),
        };
        let questions = mem::take(&mut session.questions).into_values();
        let mut effects = vec![Effect::Send(
            session.run.clone(),
            Message::Notification(cancel),
        )];
        effects.extend(questions.map(|asked| outcome(&session.run, asked, Outcome::Cancelled)));
        effects
    }

    /// Stops the session's run, and answers once it has ended, after its turn
    /// ends as cancelled, as ACP asks of `session/close`.
    fn close(&mut self, id: Id, session_id: &str) -> Vec<Effect<H::Run>> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return vec![not_found(id, session_id)];
        };
        for prompt in session.prompts.values_mut() {
            prompt.cancelled = true;
        }
        session.closes.push(id);
        vec![Effect::Stop(session.run.clone())]
    }

    /// Passes the client's answer to a question on to the run that asked it.
    /// An answer that isn't an outcome is taken as cancelled.
    fn answered(&mut self, id: &Id, result: Result<Value, Error>) -> Vec<Effect<H::Run>> {
        let Id::Number(id) = id else {
            return Vec::new();
        };
        let Some((run, asked)) = (self.sessions.values_mut())
            .find_map(|session| Some((&session.run, session.questions.remove(id)?)))
        else {
            return Vec::new();
        };
        let answer = result.map(|result| Answer::read(Method::RequestPermission, &result));
        let chosen = match answer {
            Ok(Ok(Answer::RequestPermission(chosen))) => chosen,
            _ => Outcome::Cancelled,
        };
        vec![outcome(run, asked, chosen)]
    }

    /// What a message from the run of the session with this ID does: it is
    /// passed on to the client if it is an update, a question, or the answer
    /// to a prompt, and dropped otherwise.
    pub fn from_run(&mut self, session_id: &str, bytes: &[u8]) -> Vec<Effect<H::Run>> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Vec::new();
        };
        let Ok(message) = acp::read(bytes) else {
            return Vec::new();
        };
        let session_id = session_id.to_string();
        match message {
            Message::Notification(Notification::Update { update, .. }) => {
                let update = on_host(update, &session.shares);
                let update = Notification::Update { session_id, update };
                vec![Effect::Write(Message::Notification(update))]
            }
            Message::Request {
                id,
                request: Request::RequestPermission(asked),
            } => {
                if session.questions.len() >= MAX_QUESTIONS {
                    return vec![outcome(&session.run, id, Outcome::Cancelled)];
                }
                let sent = next(&mut self.sent);
                session.questions.insert(sent, id);
                let asked = RequestPermission {
                    session_id,
                    tool_call: call_on_host(asked.tool_call, &session.shares),
                    options: asked.options,
                };
                vec![Effect::Write(Message::Request {
                    id: Id::Number(sent),
                    request: Request::RequestPermission(asked),
                })]
            }
            Message::Response {
                id: Id::Number(sent),
                result,
            } => {
                let Some(prompt) = session.prompts.remove(&sent) else {
                    return Vec::new();
                };
                let answered = match (prompt.cancelled, result) {
                    (true, _) => Ok(Answer::Prompt {
                        stop_reason: StopReason::Cancelled,
                    }),
                    (false, Ok(result)) => Answer::read(Method::Prompt, &result).map_err(|why| {
                        let why = format!("the agent's answer to the prompt is refused: {}", why.0);
                        error(Error::INTERNAL, why)
                    }),
                    (false, Err(failed)) => Err(error(
                        Error::INTERNAL,
                        format!("the agent's turn failed: {}", failed.message),
                    )),
                };
                vec![answer(prompt.id, answered)]
            }
            _ => Vec::new(),
        }
    }

    /// What the end of the run of the session with this ID does. Its turn
    /// ends, as cancelled if the client cancelled it, and otherwise with an
    /// error that says why the run ended.
    pub fn ended(&mut self, session_id: &str, why: &str) -> Vec<Effect<H::Run>> {
        let Some(session) = self.sessions.remove(session_id) else {
            return Vec::new();
        };
        let prompts = session.prompts.into_values().map(|prompt| {
            let answered = match prompt.cancelled {
                true => Ok(Answer::Prompt {
                    stop_reason: StopReason::Cancelled,
                }),
                false => Err(error(
                    Error::INTERNAL,
                    format!("the session's run ended: {why}"),
                )),
            };
            answer(prompt.id, answered)
        });
        let closes = (session.closes.into_iter()).map(|id| answer(id, Ok(Answer::CloseSession)));
        prompts.chain(closes).collect()
    }

    /// What the client's hanging up does: it stops the run of each session
    /// that the connection started.
    pub fn hang_up(&mut self) -> Vec<Effect<H::Run>> {
        let sessions = self.sessions.values();
        sessions
            .map(|session| Effect::Stop(session.run.clone()))
            .collect()
    }
}

/// The ID after `last`, which becomes the last.
fn next(last: &mut i64) -> i64 {
    *last += 1;
    *last
}

fn error(code: i32, message: impl Into<String>) -> Error {
    Error {
        code,
        message: message.into(),
        data: None,
    }
}

/// The answer to the client's request with this ID.
fn answer<R>(id: Id, answered: Result<Answer, Error>) -> Effect<R> {
    let result = answered.map(|answer| answer.value());
    Effect::Write(Message::Response { id, result })
}

fn not_found<R>(id: Id, session_id: &str) -> Effect<R> {
    let why = format!("{session_id} isn't a session that this connection started");
    answer(id, Err(error(NOT_FOUND, why)))
}

/// The answer to the question that a run asked with this ID.
fn outcome<R>(run: &Arc<R>, asked: Id, chosen: Outcome) -> Effect<R> {
    let result = Ok(Answer::RequestPermission(chosen).value());
    Effect::Send(run.clone(), Message::Response { id: asked, result })
}

/// Why `acp::read` refused a message from the client, as its error says.
fn refused(refusal: Refusal) -> String {
    match refusal {
        Refusal::TooLong => format!("a message is at most {} bytes", acp::MAX_MESSAGE),
        Refusal::NotJson => "the message isn't JSON, or nests too deep".into(),
        Refusal::Repeated(member) => format!("the message names {member} twice"),
        Refusal::NotMessage => "the message isn't JSON-RPC 2.0".into(),
        Refusal::UnknownMethod { method, .. } => format!("ap doesn't answer {method}"),
        Refusal::Invalid { why, .. } => why.0,
    }
}

/// `update`, with each file's guest path made its host path, and with no file
/// outside every share.
fn on_host(update: SessionUpdate, shares: &[Share]) -> SessionUpdate {
    match update {
        SessionUpdate::ToolCall(mut call) => {
            call.locations = locations(call.locations, shares);
            call.content = contents(call.content, shares);
            SessionUpdate::ToolCall(call)
        }
        SessionUpdate::ToolCallUpdate(call) => {
            SessionUpdate::ToolCallUpdate(call_on_host(call, shares))
        }
        other => other,
    }
}

fn call_on_host(mut call: ToolCallUpdate, shares: &[Share]) -> ToolCallUpdate {
    call.locations = (call.locations).map(|found| locations(found, shares));
    call.content = (call.content).map(|content| contents(content, shares));
    call
}

/// The locations inside a share, each at its host path.
fn locations(locations: Vec<Location>, shares: &[Share]) -> Vec<Location> {
    let on_host = |location: Location| {
        let path = host_path(&location.path, shares)?;
        Some(Location { path, ..location })
    };
    locations.into_iter().filter_map(on_host).collect()
}

/// The content, with each diff of a file inside a share at its host path,
/// and with no diff of another file.
fn contents(content: Vec<ToolContent>, shares: &[Share]) -> Vec<ToolContent> {
    let on_host = |item| match item {
        ToolContent::Diff {
            path,
            old_text,
            new_text,
        } => Some(ToolContent::Diff {
            path: host_path(&path, shares)?,
            old_text,
            new_text,
        }),
        other => Some(other),
    };
    content.into_iter().filter_map(on_host).collect()
}

/// The host path of `path`, a guest path, if it is absolute, has no `.`,
/// `..`, or empty name in it, and is inside a share.
fn host_path(path: &str, shares: &[Share]) -> Option<String> {
    let mut names = path.strip_prefix('/')?.split('/');
    if names.any(|name| matches!(name, "" | "." | "..")) {
        return None;
    }
    shares.iter().find_map(|share| {
        let inside = Path::new(path).strip_prefix(&share.guest).ok()?;
        let host = match inside.as_os_str().is_empty() {
            true => share.host.clone(),
            false => share.host.join(inside),
        };
        host.into_os_string().into_string().ok()
    })
}
