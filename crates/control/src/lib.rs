//! The control API's server: the Agent Client Protocol (ACP), at its stable
//! version 1, on one client's stream, against the runs that a [`Host`]
//! starts.
//!
//! [`serve`] reads one JSON-RPC message per line from the client, with
//! `acp`'s strict and bounded reader, and answers it. A session is a run that
//! the host starts, and its ID is the run's name. A session's run gives the
//! bytes of each ACP message that its guest sends, and the guest chose every
//! byte. It also gives each question that `ap` asks the client itself, which
//! the server takes as it takes the guest's. Of those, the server passes the
//! client only a session's update, a permission request, and the answer to
//! a prompt, and drops every other message. It writes the fields that it
//! owns over what the guest sent: the session's ID, and the host path of a
//! file inside a share. A guest path outside every share is never given as a
//! file's location. The other way, a prompt's link to a file inside a share
//! reaches the run as the file's guest path, once each symlink in the link's
//! path is followed. A turn that fails with ACP's error for an agent that
//! isn't signed in stops the run, and each of its turns ends once the run
//! has, with an error that says where you sign in.
//!
//! [`Connection`] decides what each message does, and does no I/O. `serve`
//! finds a message's [`linked_files`] for it, and carries out the
//! [`Effect`]s that it returns, both with no lock held. It writes each
//! message that it passes on as a line once. A message too long to write is
//! never cut: an answer becomes an error that says so, a question is
//! answered as cancelled, and an update is dropped. The connection has a
//! thread that reads the client, and each session has one that starts its
//! run, and then one that reads it.
//!
//! [`calls`] answers a guest's calls to other agents on the same traits: a
//! called run is a session's run, which `ap` talks to as the server does.

#![forbid(unsafe_code)]

pub mod calls;

use acp::{
    AgentCapabilities, AgentInfo, Answer, Content, Error, Id, Location, Message, Method,
    NewSession, Notification, Outcome, Refusal, Request, RequestPermission, RunInfo, SessionInfo,
    SessionUpdate, StopReason, ToolCallUpdate, ToolContent, TranscriptMeta, TurnUsage, Value,
};
use agentfile::Policy;
use guest::protocol::Call;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, Scope};

/// ACP's error for a session, or another resource, that isn't there.
pub const NOT_FOUND: i32 = -32002;

/// The most questions that one session's run can have open with the client.
/// A question past it is answered as cancelled, so a guest that asks without
/// end holds a bounded amount of your host's memory, as long as the run
/// bounds the answers that wait for its guest, as [`Run::send`] says.
const MAX_QUESTIONS: usize = 16;

/// The most symlinks that a link's path can go through, which is what Linux
/// follows in one path. A symlink can lead back to itself.
const MAX_SYMLINKS: usize = 40;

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
    type Run: Run + 'static;

    /// The agents in your store, in any order.
    fn agents(&self) -> Vec<AgentInfo>;

    /// Every active run, newest first, as `ap ps` lists them.
    fn runs(&self) -> Vec<RunInfo>;

    /// Starts a session's run, or gives the error that answers its
    /// `session/new`. Several threads can each start one at once.
    fn start(&self, start: &Start) -> Result<Started<Self::Run>, Error>;

    /// Tells you something, on standard error.
    fn warn(&self, warning: &str);
}

/// A session's run, which one thread reads while another sends it messages.
pub trait Run: Send + Sync {
    /// Sends `line`, one message with no line feed, to the run's guest, or to
    /// `ap`, when it answers a question that `ap` asked. It doesn't wait for
    /// the guest to read it, and a run that ended drops it. A run whose guest
    /// leaves too much unread ends.
    fn send(&self, line: &str);

    /// The next message that the run's guest sends, or that `ap` asks
    /// itself, or why the run ended, in your host's words. It waits for one
    /// or the other.
    fn receive(&self) -> Result<Received, String>;

    /// Answers the call with this ID that the run's guest made, with the
    /// frames of `guest::protocol::ToGuest` messages in `frames`, as
    /// [`calls`] makes them. A run that ended drops it.
    fn answer(&self, id: u32, frames: &[u8]);

    /// Ends the run, after which [`Run::receive`] says why it ended.
    fn stop(&self);
}

/// What a session's run sends.
#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    /// The bytes of one ACP message, from the run's guest, or from `ap`.
    Acp(Vec<u8>),
    /// A call to another agent that the run's guest made, with the ID that
    /// its answer goes back with, or with `None`, that the guest gave up on
    /// that call. Only a run that another agent called passes one on, for
    /// its chain's first run to answer.
    Call(u32, Option<Call>),
}

/// The run that a `session/new` asks for, or that an agent calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    /// The agent that `ap/agent` names, or the one that `ap acp` runs.
    pub agent: String,
    /// The client's working directory, as it sent it, or nothing for a
    /// called run, which shares none.
    pub cwd: String,
    /// `ap/network`: rules, each as `ap run --network` takes one.
    pub network: Vec<String>,
    /// `ap/share`: whether `cwd` is shared.
    pub share: bool,
    /// For a run that an agent calls, the names of the runs of the chain
    /// that calls it, from the first run down to the caller. Empty for a
    /// session that a client starts.
    pub chain: Vec<String>,
}

/// A session's run, as the host started it.
pub struct Started<R> {
    /// The run's name, which is the session's ID.
    pub name: String,
    /// The run's shares, which say a file's host path.
    pub shares: Vec<Share>,
    /// The `POLICY` that you approved for the image the run started from,
    /// which decides each call that its guest makes.
    pub policy: Policy,
    /// Where its agent's credential comes from.
    pub credential: Credential,
    pub run: R,
}

/// Where an agent's credential comes from, which its `AUTH` line decides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credential {
    /// With `AUTH login`, a sign-in that `ap` keeps between runs.
    Login,
    /// With `AUTH key` or `AUTH token`, this variable on your host.
    Variable(String),
    /// With no `AUTH` line, nothing that `ap` keeps or reads.
    Unkept,
}

impl Credential {
    /// The error of a session whose `agent` isn't signed in, which names what
    /// signs it in, and ends with what its harness `said`. The client and the
    /// run's transcript both get it.
    pub fn signed_out(&self, agent: &str, said: &str) -> String {
        let fix = match self {
            Credential::Login => format!("Sign in with `ap run {agent} -p \"\"`."),
            Credential::Variable(name) => format!(
                "Set the environment variable `{name}` on your host to a credential that works."
            ),
            Credential::Unkept => {
                "Add `AUTH login` to its Agentfile, which keeps a sign-in between runs.".to_owned()
            }
        };
        format!("{agent} isn't signed in. {fix} Its run ended with the harness's error: {said}")
    }
}

/// Where a share is, in the guest and on your host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    /// An absolute path, with no `.` or `..` in it.
    pub guest: PathBuf,
    /// Its real path, which goes through no symlink.
    pub host: PathBuf,
}

/// What the server does, in the order that a [`Connection`] gives. A line is
/// one message, at most [`acp::MAX_MESSAGE`] bytes, with no line feed.
pub enum Effect<R> {
    /// Writes a line to the client.
    Write(String),
    /// Sends a line to a session's run.
    Send(Arc<R>, String),
    /// Answers the `_ap/agents` request with this ID with the host's agents.
    Agents(Id),
    /// Answers the `_ap/runs` request with this ID with the host's runs.
    Runs(Id),
    /// Has the host tell you something.
    Warn(String),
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
        connection: Mutex::new(Connection::new(agent)),
        output: Mutex::new(output),
    };
    thread::scope(|scope| {
        let mut input = BufReader::new(input);
        while let Some(line) = read_line(&mut input) {
            let message = line.and_then(|line| acp::read(&line));
            let files = (message.as_ref())
                .map(|sent| linked_files(sent, Path::read_link))
                .unwrap_or_default();
            let effects = lock(&server.connection).from_client(message, &files);
            server.perform(scope, effects);
        }
        let effects = lock(&server.connection).hang_up();
        server.perform(scope, effects);
    });
}

/// What the threads of one connection share.
struct Server<'a, H: Host, W> {
    host: &'a H,
    connection: Mutex<Connection<'a, H::Run>>,
    output: Mutex<W>,
}

impl<H: Host, W: Write + Send> Server<'_, H, W> {
    /// Carries out `effects`, with no lock held, so that a client or a run
    /// that is slow to read, or a run that is slow to start, holds up no
    /// other.
    fn perform<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        effects: Vec<Effect<H::Run>>,
    ) {
        for effect in effects {
            match effect {
                Effect::Write(line) => self.write(&line),
                Effect::Send(run, line) => run.send(&line),
                Effect::Agents(id) => {
                    let mut agents = self.host.agents();
                    agents.sort_by(|one, other| one.name.cmp(&other.name));
                    self.write(&response(id, Ok(Answer::Agents(agents))));
                }
                Effect::Runs(id) => self.write(&response(id, Ok(Answer::Runs(self.host.runs())))),
                Effect::Warn(warning) => self.host.warn(&warning),
                Effect::Start(id, start) => {
                    scope.spawn(move || {
                        let started = self.host.start(&start);
                        let effects = lock(&self.connection).started(id, start, started);
                        self.perform(scope, effects);
                    });
                }
                Effect::Relay(session, run) => {
                    scope.spawn(move || self.relay(scope, &session, &*run));
                }
                Effect::Stop(run) => run.stop(),
            }
        }
    }

    /// Passes on what a session's run sends, until it ends. A session's run
    /// is the first of its chain, so it answers its guest's calls itself,
    /// and passes on none.
    fn relay<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, session: &str, run: &H::Run) {
        loop {
            let (effects, ended) = match run.receive() {
                Ok(Received::Acp(bytes)) => {
                    (lock(&self.connection).from_run(session, &bytes), false)
                }
                Ok(Received::Call(..)) => (Vec::new(), false),
                Err(why) => (lock(&self.connection).ended(session, &why), true),
            };
            self.perform(scope, effects);
            if ended {
                return;
            }
        }
    }

    /// Writes `line` to the client, with its line feed, or nothing once the
    /// client can no longer read.
    fn write(&self, line: &str) {
        let mut output = lock(&self.output);
        let written = (output.write_all(line.as_bytes())).and_then(|()| output.write_all(b"\n"));
        if written.is_ok() {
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
pub fn read_line(input: &mut impl BufRead) -> Option<Result<Vec<u8>, Refusal>> {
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
pub struct Connection<'a, R> {
    /// The agent that `ap acp` runs, or `None` for `ap api`.
    agent: Option<&'a str>,
    initialized: bool,
    /// The sessions that this connection started, by ID, until each one's
    /// run ends.
    sessions: BTreeMap<String, Session<R>>,
    /// The ID of the last request that the server sent, to the client or to
    /// a run.
    sent: i64,
    /// Whether the client hung up, after which each run stops as it starts.
    hung_up: bool,
}

struct Session<R> {
    run: Arc<R>,
    /// The agent that the session runs.
    agent: String,
    cwd: String,
    shares: Vec<Share>,
    credential: Credential,
    /// The prompts sent to the run, by the ID of the request to it.
    prompts: BTreeMap<i64, Prompt>,
    /// The ID of each question that the run asked, and the client hasn't
    /// answered, by the ID of the request to the client.
    questions: BTreeMap<i64, Id>,
    /// The `session/close` requests, which are answered once the run ends.
    closes: Vec<Id>,
    /// The error that answers each prompt once the run ends, when `ap`
    /// stopped it because the agent isn't signed in.
    signed_out: Option<String>,
}

struct Prompt {
    /// The ID of the client's request.
    id: Id,
    /// Whether the client cancelled the turn, which then ends as cancelled.
    cancelled: bool,
}

impl<'a, R> Connection<'a, R> {
    /// A connection of `ap acp` when `agent` is given, and of `ap api` when
    /// it isn't.
    pub fn new(agent: Option<&'a str>) -> Self {
        Connection {
            agent,
            initialized: false,
            sessions: BTreeMap::new(),
            sent: 0,
            hung_up: false,
        }
    }

    /// What a message from the client does, whose [`linked_files`] are
    /// `files`, or what answers one that `acp::read` refused.
    pub fn from_client(
        &mut self,
        message: Result<Message, Refusal>,
        files: &LinkedFiles,
    ) -> Vec<Effect<R>> {
        match message {
            Ok(Message::Request { id, request }) => self.request(id, request, files),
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
            // A client can't send these as requests, however `acp::read`
            // reads their params.
            Err(Refusal::Invalid {
                id: Some(id),
                method:
                    method @ (Method::Authenticate
                    | Method::LoadSession
                    | Method::SetMode
                    | Method::SetConfigOption
                    | Method::Cancel
                    | Method::Update
                    | Method::RequestPermission),
                ..
            }) => vec![not_taken(id, method)],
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

    fn request(&mut self, id: Id, request: Request, files: &LinkedFiles) -> Vec<Effect<R>> {
        let answered = match request {
            Request::Initialize { .. } => {
                self.initialized = true;
                Ok(Answer::Initialize {
                    protocol_version: acp::VERSION,
                    capabilities: CAPABILITIES,
                    auth_methods: Vec::new(),
                })
            }
            // `ap` asks this of a client, and offers none of these to one.
            Request::RequestPermission(_)
            | Request::Authenticate { .. }
            | Request::LoadSession(_)
            | Request::SetMode { .. }
            | Request::SetConfigOption { .. } => {
                return vec![not_taken(id, request.method())];
            }
            _ if !self.initialized => Err(error(
                Error::INVALID_REQUEST,
                "a connection starts with initialize",
            )),
            Request::NewSession(new) => return self.new_session(id, new),
            Request::Prompt { session_id, prompt } => {
                return self.prompt(id, &session_id, prompt, files);
            }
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
            Request::Agents => return vec![Effect::Agents(id)],
            Request::Runs => return vec![Effect::Runs(id)],
        };
        vec![answer(id, answered)]
    }

    fn new_session(&mut self, id: Id, new: NewSession) -> Vec<Effect<R>> {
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
        let mut effects = Vec::new();
        if !new.mcp_servers.is_empty() {
            effects.push(Effect::Warn(format!(
                "ap starts none of the {} MCP servers that the client sent, because an agent's MCP servers come from its Agentfile",
                new.mcp_servers.len()
            )));
        }
        let start = Start {
            agent,
            cwd: new.cwd,
            network: new.network,
            share: new.share,
            chain: Vec::new(),
        };
        effects.push(Effect::Start(id, start));
        effects
    }

    /// What the server does once the host started the run that the
    /// `session/new` with this ID asked for, or failed to. A run that starts
    /// after the client hung up is stopped at once.
    pub fn started(
        &mut self,
        id: Id,
        start: Start,
        started: Result<Started<R>, Error>,
    ) -> Vec<Effect<R>> {
        let started = match started {
            Ok(started) => started,
            Err(failed) => return vec![answer(id, Err(failed))],
        };
        let run = Arc::new(started.run);
        let session = Session {
            run: run.clone(),
            agent: start.agent,
            cwd: start.cwd,
            shares: started.shares,
            credential: started.credential,
            prompts: BTreeMap::new(),
            questions: BTreeMap::new(),
            closes: Vec::new(),
            signed_out: None,
        };
        self.sessions.insert(started.name.clone(), session);
        let session_id = started.name.clone();
        // It stops before the answer, which a client that hung up may never
        // read.
        let stop = self.hung_up.then(|| Effect::Stop(run.clone()));
        // The client learns the session's ID before anything its run sends.
        let begin = [
            answer(
                id,
                Ok(Answer::NewSession {
                    session_id,
                    modes: None,
                    config_options: Vec::new(),
                }),
            ),
            Effect::Relay(started.name, run),
        ];
        stop.into_iter().chain(begin).collect()
    }

    fn prompt(
        &mut self,
        id: Id,
        session_id: &str,
        prompt: Vec<Content>,
        files: &LinkedFiles,
    ) -> Vec<Effect<R>> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return vec![not_found(id, session_id)];
        };
        // A prompt to a session that is closing ends as cancelled at once.
        if !session.closes.is_empty() {
            let cancelled = Answer::Prompt {
                stop_reason: StopReason::Cancelled,
            };
            return vec![answer(id, Ok(cancelled))];
        }
        let sent = next(&mut self.sent);
        let request = Request::Prompt {
            session_id: session_id.to_string(),
            prompt: in_guest(prompt, files, &session.shares),
        };
        let Ok(line) = (Message::Request {
            id: Id::Number(sent),
            request,
        })
        .write() else {
            let why = format!(
                "the prompt is longer than {} bytes once ap passes it on",
                acp::MAX_MESSAGE
            );
            return vec![answer(id, Err(error(Error::INVALID_REQUEST, why)))];
        };
        session.prompts.insert(
            sent,
            Prompt {
                id,
                cancelled: false,
            },
        );
        vec![Effect::Send(session.run.clone(), line)]
    }

    /// Cancels the session's turn, and answers each question that its run
    /// asked as cancelled, as ACP asks a client to.
    fn cancel(&mut self, session_id: &str) -> Vec<Effect<R>> {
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
        let cancel = Message::Notification(cancel).write().ok();
        let run = &session.run;
        let cancel = cancel.map(|line| Effect::Send(run.clone(), line));
        let answers = questions.filter_map(|asked| outcome(run, asked, Outcome::Cancelled));
        cancel.into_iter().chain(answers).collect()
    }

    /// Cancels the session's turn, stops its run, and answers once the run
    /// has ended, after the turn ends as cancelled, as ACP asks of
    /// `session/close`.
    fn close(&mut self, id: Id, session_id: &str) -> Vec<Effect<R>> {
        let mut effects = self.cancel(session_id);
        let Some(session) = self.sessions.get_mut(session_id) else {
            return vec![not_found(id, session_id)];
        };
        session.closes.push(id);
        effects.push(Effect::Stop(session.run.clone()));
        effects
    }

    /// Passes the client's answer to a question on to the run that asked it.
    /// An answer that isn't an outcome is taken as cancelled.
    fn answered(&mut self, id: &Id, result: Result<Value, Error>) -> Vec<Effect<R>> {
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
        outcome(run, asked, chosen).into_iter().collect()
    }

    /// What a message from the run of the session with this ID does: it is
    /// passed on to the client if it is an update, a question, or the answer
    /// to a prompt, and dropped otherwise. A question is answered as
    /// cancelled instead while the newest turn is cancelled, when the session
    /// has as many open as it can, and when it is too long to write.
    pub fn from_run(&mut self, session_id: &str, bytes: &[u8]) -> Vec<Effect<R>> {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return Vec::new();
        };
        let Ok(message) = acp::read(bytes) else {
            return Vec::new();
        };
        let session_id = session_id.to_string();
        match message {
            Message::Notification(Notification::Update { update, .. }) => {
                if matches!(update, SessionUpdate::UserMessage(_)) {
                    return Vec::new();
                }
                let update = on_host(update, &session.shares);
                let update = Notification::Update { session_id, update };
                let line = Message::Notification(update).write().ok();
                line.map(Effect::Write).into_iter().collect()
            }
            Message::Request {
                id,
                request: Request::RequestPermission(asked),
            } => {
                // A question is about the newest turn.
                let newest = session.prompts.values().next_back();
                let cancelled =
                    !session.closes.is_empty() || newest.is_some_and(|prompt| prompt.cancelled);
                if cancelled || session.questions.len() >= MAX_QUESTIONS {
                    return outcome(&session.run, id, Outcome::Cancelled)
                        .into_iter()
                        .collect();
                }
                let sent = next(&mut self.sent);
                let asked = RequestPermission {
                    session_id,
                    tool_call: call_on_host(asked.tool_call, &session.shares),
                    options: asked.options,
                };
                let Ok(line) = (Message::Request {
                    id: Id::Number(sent),
                    request: Request::RequestPermission(asked),
                })
                .write() else {
                    return outcome(&session.run, id, Outcome::Cancelled)
                        .into_iter()
                        .collect();
                };
                session.questions.insert(sent, id);
                vec![Effect::Write(line)]
            }
            Message::Response {
                id: Id::Number(sent),
                result,
            } => {
                let Some(prompt) = session.prompts.remove(&sent) else {
                    return Vec::new();
                };
                let answered = match (prompt.cancelled, result) {
                    (true, result) => {
                        let usage = (result.ok())
                            .and_then(|result| prompt_answer(&result).ok())
                            .and_then(|(_, usage)| usage);
                        Ok(prompt_result(StopReason::Cancelled, usage))
                    }
                    (false, Ok(result)) => prompt_answer(&result)
                        .map(|(stop_reason, usage)| prompt_result(stop_reason, usage))
                        .map_err(|why| error(Error::INTERNAL, why)),
                    (false, Err(failed)) if failed.code == Error::AUTH_REQUIRED => {
                        // The turn ends once the run has.
                        let credential = &session.credential;
                        session.signed_out =
                            Some(credential.signed_out(&session.agent, &failed.message));
                        session.prompts.insert(sent, prompt);
                        return vec![Effect::Stop(session.run.clone())];
                    }
                    (false, Err(failed)) => Err(error(
                        Error::INTERNAL,
                        format!("the agent's turn failed: {}", failed.message),
                    )),
                };
                vec![answer_value(prompt.id, answered)]
            }
            _ => Vec::new(),
        }
    }

    /// What the end of the run of the session with this ID does. Its turn
    /// ends, as cancelled if the client cancelled it, and otherwise with an
    /// error that says why the run ended.
    pub fn ended(&mut self, session_id: &str, why: &str) -> Vec<Effect<R>> {
        let Some(session) = self.sessions.remove(session_id) else {
            return Vec::new();
        };
        let ended =
            (session.signed_out).unwrap_or_else(|| format!("the session's run ended: {why}"));
        let prompts = session.prompts.into_values().map(|prompt| {
            let answered = match prompt.cancelled {
                true => Ok(Answer::Prompt {
                    stop_reason: StopReason::Cancelled,
                }),
                false => Err(error(Error::INTERNAL, ended.clone())),
            };
            answer(prompt.id, answered)
        });
        let closes = (session.closes.into_iter()).map(|id| answer(id, Ok(Answer::CloseSession)));
        prompts.chain(closes).collect()
    }

    /// What the client's hanging up does: it stops the run of each session
    /// that the connection started, and [`Connection::started`] stops each
    /// one that is still starting.
    pub fn hang_up(&mut self) -> Vec<Effect<R>> {
        self.hung_up = true;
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

/// The stop reason and the tokens in `result`, the guest's answer to a
/// prompt, or why it is refused. The client, the run's transcript, and an
/// agent that called the run all have the turn end as this says.
pub fn prompt_answer(result: &Value) -> Result<(StopReason, Option<TurnUsage>), String> {
    match Answer::read_with_meta(Method::Prompt, result) {
        Ok((Answer::Prompt { stop_reason }, meta)) => Ok((stop_reason, meta.usage)),
        Ok(_) => unreachable!("Method::Prompt only returns Answer::Prompt"),
        Err(why) => Err(format!(
            "the agent's answer to the prompt is refused: {}",
            why.0
        )),
    }
}

/// The result of a `session/prompt` response, preserving only `ap/usage` in
/// `_meta` when present.
fn prompt_result(stop_reason: StopReason, usage: Option<TurnUsage>) -> Value {
    let answer = Answer::Prompt { stop_reason };
    let meta = TranscriptMeta {
        usage,
        ..TranscriptMeta::default()
    };
    answer
        .value_with_meta(&meta)
        .unwrap_or_else(|_| answer.value())
}

/// The answer to the client's request with this ID.
fn answer<R>(id: Id, answered: Result<Answer, Error>) -> Effect<R> {
    answer_value(id, answered.map(|answer| answer.value()))
}

/// The answer to the client's request with this ID, from an already encoded
/// result value.
fn answer_value<R>(id: Id, answered: Result<Value, Error>) -> Effect<R> {
    Effect::Write(response_value(id, answered))
}

/// The line that answers the client's request with this ID. One too long to
/// write is an error that says so, which has no ID if the client's own ID is
/// too long for it.
fn response(id: Id, answered: Result<Answer, Error>) -> String {
    response_value(id, answered.map(|answer| answer.value()))
}

fn response_value(id: Id, result: Result<Value, Error>) -> String {
    let too_long = || {
        let why = format!("the answer is longer than {} bytes", acp::MAX_MESSAGE);
        Err(error(Error::INTERNAL, why))
    };
    let line = (Message::Response {
        id: id.clone(),
        result,
    })
    .write()
    .or_else(|_| {
        let result = too_long();
        Message::Response { id, result }.write()
    })
    .or_else(|_| {
        let result = too_long();
        Message::Response {
            id: Id::Null,
            result,
        }
        .write()
    });
    line.expect("an error with no ID is short")
}

/// The answer to a request for a method that `ap` sends a client, or takes
/// only as a notification, which is the same as for one it doesn't know.
fn not_taken<R>(id: Id, method: Method) -> Effect<R> {
    let method = method.name().to_string();
    let refusal = Refusal::UnknownMethod { id: None, method };
    answer(id, Err(error(refusal.code(), refused(refusal))))
}

fn not_found<R>(id: Id, session_id: &str) -> Effect<R> {
    let why = format!("{session_id} isn't a session that this connection started");
    answer(id, Err(error(NOT_FOUND, why)))
}

/// The answer to the question that a run asked with this ID, as cancelled if
/// the chosen outcome makes it too long to write. None if the run's own ID
/// is too long for any answer.
fn outcome<R>(run: &Arc<R>, asked: Id, chosen: Outcome) -> Option<Effect<R>> {
    Some(Effect::Send(run.clone(), outcome_line(asked, chosen)?))
}

/// The line of [`outcome`]'s answer.
fn outcome_line(asked: Id, chosen: Outcome) -> Option<String> {
    let answer = |chosen| {
        let result = Ok(Answer::RequestPermission(chosen).value());
        let id = asked.clone();
        Message::Response { id, result }.write().ok()
    };
    answer(chosen).or_else(|| answer(Outcome::Cancelled))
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

/// The real path on your host of the file that each link in a message names,
/// by the link's URI, as [`linked_files`] finds it.
pub type LinkedFiles = BTreeMap<String, PathBuf>;

/// Reads a symlink's target, as [`std::fs::read_link`] does.
pub type ReadLink = fn(&Path) -> io::Result<PathBuf>;

/// The files that the links in `message` name, when it is a prompt, each at
/// the path that the symlinks on its way lead to, whether or not the file is
/// there. A link has none when its URI gives no [`file_path`], when that path
/// holds a `.`, a `..`, an empty name, or a NUL, or when your host can't say
/// where it leads. Your host's file system can be slow to `read_link`.
pub fn linked_files(message: &Message, read_link: ReadLink) -> LinkedFiles {
    let Message::Request {
        request: Request::Prompt { prompt, .. },
        ..
    } = message
    else {
        return LinkedFiles::new();
    };
    let real = |content: &Content| {
        let Content::Link { uri, .. } = content else {
            return None;
        };
        let path = file_path(uri)?;
        let mut real = real_path(plain(&path)?, read_link)?;
        // The path of a directory that ends with `/` keeps it.
        if path.ends_with('/') {
            real.push("");
        }
        Some((uri.clone(), real))
    };
    prompt.iter().filter_map(real).collect()
}

/// `path`, with each symlink in it followed, or `None` when your host can't
/// say where it leads, or it goes through more than [`MAX_SYMLINKS`]. The file
/// needn't be there, because an agent can make one that your host doesn't have
/// yet.
fn real_path(path: &Path, read_link: ReadLink) -> Option<PathBuf> {
    let mut real = PathBuf::new();
    // The names still to follow, the next one last.
    let mut names: Vec<OsString> = path.iter().rev().map(OsString::from).collect();
    let mut symlinks = 0;
    // Nothing is below a name that isn't there, so nothing below is read.
    let mut there = true;
    while let Some(name) = names.pop() {
        if name == "." {
            continue;
        }
        if name == ".." {
            if !there {
                return None;
            }
            real.pop();
            continue;
        }
        // An absolute target starts again at `/`.
        real.push(name);
        if !there {
            continue;
        }
        match read_link(&real) {
            Ok(target) => {
                symlinks += 1;
                if symlinks > MAX_SYMLINKS {
                    return None;
                }
                real.pop();
                let target = target.components().rev();
                names.extend(target.map(|name| name.as_os_str().to_owned()));
            }
            Err(error) => match error.kind() {
                // It is there, and is no symlink.
                ErrorKind::InvalidInput => {}
                ErrorKind::NotFound | ErrorKind::NotADirectory => there = false,
                _ => return None,
            },
        }
    }
    Some(real)
}

/// `prompt`, with each link to a file inside a share at the file's guest
/// path, where `files` says which file each link names. A link to any other
/// file, or to anything else, is left as it is.
fn in_guest(prompt: Vec<Content>, files: &LinkedFiles, shares: &[Share]) -> Vec<Content> {
    let in_guest = |content| match content {
        Content::Link {
            uri,
            name,
            mime_type,
            size,
        } => Content::Link {
            uri: (files.get(&uri).and_then(|path| guest_path(path, shares))).unwrap_or(uri),
            name,
            mime_type,
            size,
        },
        other => other,
    };
    prompt.into_iter().map(in_guest).collect()
}

/// The path of the file on your host that `uri` names, a `file:` URI with
/// no host but `localhost`, as RFC 8089 has it. Its query and fragment are
/// left off, and each escape in its path is decoded, as RFC 3986 says.
/// `None` when an escape is broken, or decodes to bytes that aren't UTF-8.
pub fn file_path(uri: &str) -> Option<String> {
    let scheme = uri.get(..5)?;
    if !scheme.eq_ignore_ascii_case("file:") {
        return None;
    }
    let rest = &uri[5..];
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let path = match rest.strip_prefix("//") {
        Some(after) => {
            let (host, path) = after.split_at(after.find('/')?);
            (host.is_empty() || host.eq_ignore_ascii_case("localhost")).then_some(path)?
        }
        None => rest.strip_prefix('/').map(|_| rest)?,
    };
    agentfile::percent_decoded(path)
}

/// The guest path of `path`, a host path, as [`across`] gives it.
fn guest_path(path: &Path, shares: &[Share]) -> Option<String> {
    across(path, shares, |share| (&share.host, &share.guest))
}

/// `update`, with each file's guest path made its host path, and with no file
/// outside every share.
pub fn on_host(update: SessionUpdate, shares: &[Share]) -> SessionUpdate {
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

/// The host path of `path`, a guest path, as [`across`] gives it, if it is
/// [`plain`].
fn host_path(path: &str, shares: &[Share]) -> Option<String> {
    across(plain(path)?, shares, |share| (&share.guest, &share.host))
}

/// `path`, if it is absolute, and has no `.`, `..`, or empty name in it, nor
/// a NUL. One `/` can end it, as a directory's path can.
fn plain(path: &str) -> Option<&Path> {
    let names = path.strip_prefix('/')?;
    let mut names = names.strip_suffix('/').unwrap_or(names).split('/');
    let plain = !names.any(|name| matches!(name, "" | "." | "..") || name.contains('\0'));
    plain.then_some(Path::new(path))
}

/// `path`, on the side of a share that `sides` gives first, at its place on
/// the other side, if it is inside a share, and in the innermost one if it
/// is inside several. A `/` that ends it is kept.
fn across(
    path: &Path,
    shares: &[Share],
    sides: fn(&Share) -> (&PathBuf, &PathBuf),
) -> Option<String> {
    let (inside, to) = (shares.iter().map(sides))
        .filter_map(|(from, to)| Some((path.strip_prefix(from).ok()?, to)))
        .min_by_key(|(inside, _)| inside.as_os_str().len())?;
    let mut across = match inside.as_os_str().is_empty() {
        true => to.clone(),
        false => to.join(inside),
    };
    if path.as_os_str().as_encoded_bytes().ends_with(b"/") {
        // An empty name adds a `/`, unless one is there.
        across.push("");
    }
    across.into_os_string().into_string().ok()
}
