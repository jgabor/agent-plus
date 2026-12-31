//! A fake host for the server's tests, and a client that speaks to the server
//! on a socket. Each run the fake starts is a queue: a test fills it with what
//! the run's guest sends, and reads what the server sent the run.

#![allow(dead_code, reason = "each test file uses its own part of the fake")]

use acp::{AgentInfo, Error, RunInfo};
use agentfile::{Policy, Sign};
use control::{Credential, Host, Received, Run, Share, Start, Started};
use guest::protocol::{Call, ToGuest};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// How long a test waits for what it needs before it fails, as a guard
/// against a hang. No run of a test comes near it.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// The agent that the fake can't start.
pub const MISSING: &str = "missing";

/// The agent whose run the fake starts only once the test says.
pub const SLOW: &str = "slow";

/// A value that threads change, and that a test waits on.
pub(crate) struct Watched<T> {
    value: Mutex<T>,
    changed: Condvar,
}

impl<T> Watched<T> {
    fn new(value: T) -> Self {
        Watched {
            value: Mutex::new(value),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, T> {
        self.value.lock().unwrap()
    }

    fn change(&self, change: impl FnOnce(&mut T)) {
        change(&mut self.lock());
        self.changed.notify_all();
    }

    /// What `found` finds in the value, once it finds something.
    fn wait<U>(&self, mut found: impl FnMut(&T) -> Option<U>) -> U {
        let deadline = Instant::now() + PATIENCE;
        let mut value = self.lock();
        loop {
            if let Some(found) = found(&value) {
                return found;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "waited {PATIENCE:?} for the fake");
            value = self.changed.wait_timeout(value, left).unwrap().0;
        }
    }
}

pub struct Fake {
    pub agents: Vec<AgentInfo>,
    pub runs: Vec<RunInfo>,
    /// The shares of each run that it starts.
    pub shares: Vec<Share>,
    /// The `POLICY` of each agent's image. An agent that has none here
    /// may call no agent.
    pub policies: BTreeMap<String, Policy>,
    /// Where the credential of each agent comes from.
    pub credential: Credential,
    pub(crate) started: Watched<Vec<(Start, FakeRun)>>,
    /// Whether the server has asked for a run of [`SLOW`], and whether the
    /// test has let it start.
    pub(crate) slow: Watched<(bool, bool)>,
    /// How many times the server has asked for the agents, and whether the
    /// test holds each answer back.
    pub(crate) lists: Watched<(usize, bool)>,
    pub(crate) warnings: Mutex<Vec<String>>,
}

impl Fake {
    /// A fake whose store holds no agent, which has no run, and whose runs
    /// have no share.
    pub fn new() -> Fake {
        Fake {
            agents: Vec::new(),
            runs: Vec::new(),
            shares: Vec::new(),
            policies: BTreeMap::new(),
            credential: Credential::Unkept,
            started: Watched::new(Vec::new()),
            slow: Watched::new((false, false)),
            lists: Watched::new((0, false)),
            warnings: Mutex::new(Vec::new()),
        }
    }

    pub fn shared() -> Arc<Fake> {
        Arc::new(Fake::new())
    }

    /// What the `n`th run that the fake started was asked to be, and the run,
    /// once the fake has started it.
    pub fn run(&self, n: usize) -> (Start, FakeRun) {
        self.started.wait(|started| started.get(n).cloned())
    }

    /// How many runs the fake has started.
    pub fn started(&self) -> usize {
        self.started.lock().len()
    }

    /// Waits until the server asks for a run of [`SLOW`].
    pub fn wait_asked_for_slow(&self) {
        self.slow.wait(|(asked, _)| asked.then_some(()));
    }

    /// Lets each run of [`SLOW`] start.
    pub fn let_slow_start(&self) {
        self.slow.change(|(_, let_start)| *let_start = true);
    }

    /// Holds back each list of the agents, until [`Fake::let_list`].
    pub fn hold_lists(&self) {
        self.lists.change(|(_, held)| *held = true);
    }

    /// Lets the server have each list of the agents.
    pub fn let_list(&self) {
        self.lists.change(|(_, held)| *held = false);
    }

    /// How many times the server has asked for the agents.
    pub fn lists(&self) -> usize {
        self.lists.lock().0
    }

    /// Waits until the server has asked for the agents `count` times.
    pub fn wait_lists(&self, count: usize) {
        self.lists
            .wait(|(asked, _)| (*asked >= count).then_some(()));
    }

    pub fn warnings(&self) -> Vec<String> {
        self.warnings.lock().unwrap().clone()
    }
}

impl Host for Fake {
    type Run = FakeRun;

    fn agents(&self) -> Vec<AgentInfo> {
        self.lists.change(|(asked, _)| *asked += 1);
        self.lists.wait(|(_, held)| (!held).then_some(()));
        self.agents.clone()
    }

    fn runs(&self) -> Vec<RunInfo> {
        self.runs.clone()
    }

    fn start(&self, start: &Start) -> Result<Started<FakeRun>, Error> {
        if start.agent == MISSING {
            return Err(Error {
                code: Error::INVALID_PARAMS,
                message: format!("your store has no agent {MISSING}"),
                data: None,
            });
        }
        if start.agent == SLOW {
            self.slow.change(|(asked, _)| *asked = true);
            self.slow.wait(|(_, let_start)| let_start.then_some(()));
        }
        let mut run = None;
        self.started.change(|started| {
            let name = format!("{}{}", start.agent, started.len() + 1);
            let started_run = FakeRun::new(&name);
            started.push((start.clone(), started_run.clone()));
            run = Some(started_run);
        });
        let run = run.unwrap();
        let policy = (self.policies.get(&start.agent).cloned()).unwrap_or(Policy {
            default: Sign::Deny,
            rules: Vec::new(),
        });
        Ok(Started {
            name: run.0.name.clone(),
            shares: self.shares.clone(),
            policy,
            credential: self.credential.clone(),
            run,
        })
    }

    fn warn(&self, warning: &str) {
        self.warnings.lock().unwrap().push(warning.to_string());
    }
}

/// A run of the fake's, which the server and the test hold alike.
#[derive(Clone)]
pub struct FakeRun(Arc<Inner>);

struct Inner {
    name: String,
    guest: Sender<Result<Received, String>>,
    from_guest: Mutex<Receiver<Result<Received, String>>>,
    sent: Watched<Vec<String>>,
    answered: Watched<BTreeMap<u32, Vec<u8>>>,
    stopped: Watched<bool>,
}

impl FakeRun {
    fn new(name: &str) -> FakeRun {
        let (guest, from_guest) = mpsc::channel();
        FakeRun(Arc::new(Inner {
            name: name.to_string(),
            guest,
            from_guest: Mutex::new(from_guest),
            sent: Watched::new(Vec::new()),
            answered: Watched::new(BTreeMap::new()),
            stopped: Watched::new(false),
        }))
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// The guest sends `message`.
    pub fn guest(&self, message: Json) {
        self.guest_line(&message.to_string());
    }

    /// The guest sends `line`, which can be anything.
    pub fn guest_line(&self, line: &str) {
        let line = Received::Acp(line.as_bytes().to_vec());
        self.0.guest.send(Ok(line)).unwrap();
    }

    /// The guest makes `call`, whose answer has this ID.
    pub fn call(&self, id: u32, call: Call) {
        self.0
            .guest
            .send(Ok(Received::Call(id, Some(call))))
            .unwrap();
    }

    /// The guest gives up on its call with this ID.
    pub fn give_up(&self, id: u32) {
        self.0.guest.send(Ok(Received::Call(id, None))).unwrap();
    }

    /// The answer to the guest's call with this ID, once it has one.
    pub fn answer(&self, id: u32) -> Vec<ToGuest> {
        let frames = self.0.answered.wait(|answered| answered.get(&id).cloned());
        read_frames(&frames)
    }

    /// Whether the guest's call with this ID has its answer.
    pub fn answered(&self, id: u32) -> bool {
        self.0.answered.lock().contains_key(&id)
    }

    /// The run ends by itself, for this reason.
    pub fn end(&self, why: &str) {
        self.0.guest.send(Err(why.to_string())).unwrap();
    }

    /// The `n`th message that the server sent the run, once it has, as JSON.
    pub fn sent(&self, n: usize) -> Json {
        let line = self.0.sent.wait(|sent| sent.get(n).cloned());
        serde_json::from_str(&line).unwrap()
    }

    /// How many messages the server has sent the run.
    pub fn sent_count(&self) -> usize {
        self.0.sent.lock().len()
    }

    /// Whether the server has stopped the run.
    pub fn stopped(&self) -> bool {
        *self.0.stopped.lock()
    }

    /// Waits until the server stops the run.
    pub fn wait_stopped(&self) {
        self.0.stopped.wait(|stopped| stopped.then_some(()));
    }
}

impl Run for FakeRun {
    fn send(&self, line: &str) {
        self.0.sent.change(|sent| sent.push(line.to_string()));
    }

    fn receive(&self) -> Result<Received, String> {
        let from_guest = self.0.from_guest.lock().unwrap();
        from_guest.recv().unwrap_or_else(|_| Err("ended".into()))
    }

    fn answer(&self, id: u32, frames: &[u8]) {
        self.0.answered.change(|answered| {
            let first = answered.insert(id, frames.to_vec());
            assert!(first.is_none(), "call {id} has two answers");
        });
    }

    fn stop(&self) {
        self.0.stopped.change(|stopped| *stopped = true);
        self.0.guest.send(Err("stopped".into())).unwrap();
    }
}

/// A client of the server, on one end of a socket, with the server on a
/// thread at the other.
pub struct Client {
    to_server: UnixStream,
    from_server: BufReader<UnixStream>,
    /// Says when `serve` returns.
    served: Receiver<()>,
}

impl Client {
    /// A client of `ap api`.
    pub fn api(fake: &Arc<Fake>) -> Client {
        Client::new(fake, None)
    }

    /// A client of `ap acp`, which runs `agent`.
    pub fn acp(fake: &Arc<Fake>, agent: &str) -> Client {
        Client::new(fake, Some(agent))
    }

    fn new(fake: &Arc<Fake>, agent: Option<&str>) -> Client {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(PATIENCE)).unwrap();
        let (done, served) = mpsc::channel();
        let fake = fake.clone();
        let agent = agent.map(str::to_string);
        thread::spawn(move || {
            let input = theirs.try_clone().unwrap();
            control::serve(&*fake, agent.as_deref(), input, theirs);
            // A test that is done with the client no longer waits.
            done.send(()).ok();
        });
        Client {
            to_server: ours.try_clone().unwrap(),
            from_server: BufReader::new(ours),
            served,
        }
    }

    /// An `ap api` client that has sent `initialize`, and read its answer.
    pub fn initialized(fake: &Arc<Fake>) -> Client {
        let mut client = Client::api(fake);
        client.initialize();
        client
    }

    pub fn initialize(&mut self) -> Json {
        self.request(0, "initialize", json!({"protocolVersion": 1}))
    }

    /// Sends `line` as it is.
    pub fn send_line(&mut self, line: &str) {
        self.to_server.write_all(line.as_bytes()).unwrap();
        self.to_server.write_all(b"\n").unwrap();
    }

    pub fn send(&mut self, message: Json) {
        self.send_line(&message.to_string());
    }

    /// Sends a request, and reads the next message, which a test expects to
    /// be its answer.
    pub fn request(&mut self, id: i64, method: &str, params: Json) -> Json {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send(request);
        self.read()
    }

    pub fn notify(&mut self, method: &str, params: Json) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Starts a session of `agent` in `cwd`, and gives its ID.
    pub fn new_session(&mut self, id: i64, agent: &str, cwd: &str) -> String {
        let params = json!({"cwd": cwd, "mcpServers": [], "_meta": {"ap/agent": agent}});
        let answer = self.request(id, "session/new", params);
        answer["result"]["sessionId"].as_str().unwrap().to_string()
    }

    /// The next message from the server.
    pub fn read(&mut self) -> Json {
        self.next().expect("the server hung up")
    }

    /// The next message from the server, or `None` once it hangs up.
    pub fn next(&mut self) -> Option<Json> {
        let mut line = String::new();
        let read = self.from_server.read_line(&mut line).unwrap();
        (read > 0).then(|| {
            assert!(line.ends_with('\n'), "{line:?} ends with no line feed");
            serde_json::from_str(&line).unwrap()
        })
    }

    /// Hangs up, and waits until `serve` returns.
    pub fn hang_up(&mut self) {
        self.stop_sending();
        self.wait_served();
    }

    /// Hangs up, and doesn't wait.
    pub fn stop_sending(&mut self) {
        self.to_server.shutdown(Shutdown::Write).unwrap();
    }

    /// Waits until `serve` returns.
    pub fn wait_served(&mut self) {
        self.served.recv_timeout(PATIENCE).unwrap();
    }
}

/// The messages in `frames`, each of which reads.
pub fn read_frames(mut frames: &[u8]) -> Vec<ToGuest> {
    let mut messages = Vec::new();
    while let Some(message) = ToGuest::read(&mut frames).unwrap() {
        messages.push(message);
    }
    messages
}

/// A JSON-RPC answer with this ID and result.
pub fn result(id: i64, result: Json) -> Json {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// The code of the error in `answer`, which has this ID.
pub fn error_code(answer: &Json, id: Json) -> i64 {
    assert_eq!(answer["id"], id, "{answer}");
    assert!(answer.get("result").is_none(), "{answer}");
    answer["error"]["code"].as_i64().unwrap()
}

/// What the guest sends: a notification of an update to `session_id`.
pub fn update(session_id: &str, update: Json) -> Json {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id, "update": update},
    })
}

/// An update with the agent's text.
pub fn said(text: &str) -> Json {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}
