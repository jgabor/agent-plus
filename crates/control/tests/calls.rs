//! The chain that answers a guest's calls to other agents, served against a
//! fake host, whose runs the test plays the guests of. Each test's chain has
//! a first run, `first`, of the agent `boss`, whose `POLICY` it gives.

mod fake;

use acp::{AgentInfo, OptionKind, Outcome, PermissionOption};
use agentfile::{Policy, Sign};
use control::calls::{self, Caller, Effect, First, MAX_QUEUED, Question, Queue, To};
use control::{Host, Start};
use fake::{Client, Fake, FakeRun, PATIENCE, result, said, update};
use guest::protocol::{Call, ToGuest};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};

/// A `POLICY` that allows only the agents in `allowed`.
fn policy(allowed: &[&str]) -> Policy {
    let rules = allowed.iter().map(|agent| (Sign::Allow, agent.to_string()));
    Policy {
        default: Sign::Deny,
        rules: rules.collect(),
    }
}

/// A fake whose store holds `agents`, each with the `POLICY` beside it.
fn store(agents: &[(&str, &[&str])]) -> Arc<Fake> {
    let mut fake = Fake::new();
    for (agent, allowed) in agents {
        fake.agents.push(AgentInfo {
            name: agent.to_string(),
            harness: "fake".into(),
        });
        fake.policies.insert(agent.to_string(), policy(allowed));
    }
    Arc::new(fake)
}

/// The first run of a chain, a run of `boss` whose `POLICY` allows the
/// agents in `allowed`.
fn first(allowed: &[&str]) -> First {
    First {
        name: "first".into(),
        agent: "boss".into(),
        policy: policy(allowed),
    }
}

/// A chain served on a thread of its own, the answers to its first run's
/// calls, and the questions of the runs it called, which the test answers
/// for whoever started the first run.
struct Chain {
    calls: Arc<Queue>,
    answers: Receiver<(u32, Vec<u8>)>,
    answered: BTreeMap<u32, Vec<u8>>,
    questions: Receiver<Question>,
    served: Option<JoinHandle<()>>,
}

impl Chain {
    /// The chain of [`first`], whose `POLICY` allows the agents in
    /// `allowed`.
    fn serve(fake: &Arc<Fake>, allowed: &[&str]) -> Chain {
        let first = first(allowed);
        let calls = Arc::new(Queue::default());
        let taken = Arc::clone(&calls);
        let (answer, answers) = mpsc::channel();
        let (ask, questions) = mpsc::channel();
        let fake = fake.clone();
        let served = thread::spawn(move || {
            let answer = |id, frames: &[u8]| answer.send((id, frames.to_vec())).unwrap();
            // A test that has ended answers none, as no one does.
            let ask = |question| drop(ask.send(question));
            calls::serve(&*fake, first, &taken, answer, ask);
        });
        Chain {
            calls,
            answers,
            answered: BTreeMap::new(),
            questions,
            served: Some(served),
        }
    }

    /// The first run's guest makes `call`, whose answer has this ID.
    fn call(&self, id: u32, call: Call) {
        assert!(self.calls.push(id, Some(call)), "no room for call {id}");
    }

    /// The first run's guest gives up on its call with this ID.
    fn give_up(&self, id: u32) {
        assert!(self.calls.push(id, None), "no room to give up on {id}");
    }

    /// The answer to the first run's call with this ID, once it has one.
    fn answer(&mut self, id: u32) -> Vec<ToGuest> {
        while !self.answered.contains_key(&id) {
            let (answered, frames) = self.answers.recv_timeout(PATIENCE).unwrap();
            let first = self.answered.insert(answered, frames);
            assert!(first.is_none(), "call {answered} has two answers");
        }
        fake::read_frames(&self.answered[&id])
    }

    /// Whether the first run's call with this ID has its answer.
    fn answered(&mut self, id: u32) -> bool {
        while let Ok((answered, frames)) = self.answers.try_recv() {
            self.answered.insert(answered, frames);
        }
        self.answered.contains_key(&id)
    }

    /// The next question of a run that the chain called, once it has one.
    fn question(&self) -> Question {
        self.questions.recv_timeout(PATIENCE).unwrap()
    }

    /// The first run ends.
    fn hang_up(&self) {
        self.calls.end();
    }

    /// The first run ends, and the chain with it, once each run it called
    /// has ended.
    fn end(&mut self) {
        self.hang_up();
        self.served.take().unwrap().join().unwrap();
    }
}

fn start(agent: &str, prompt: &str) -> Call {
    Call::Start {
        agent: agent.into(),
        prompt: prompt.into(),
    }
}

fn message(run: &str, prompt: &str) -> Call {
    Call::Message {
        run: run.into(),
        prompt: prompt.into(),
    }
}

fn wait(run: &str) -> Call {
    Call::Wait { run: run.into() }
}

fn stop(run: &str) -> Call {
    Call::Stop { run: run.into() }
}

fn refused(why: &str) -> Vec<ToGuest> {
    vec![ToGuest::Refused(why.as_bytes().to_vec())]
}

/// The answer to `list_agents` that lists `agents`.
fn listed(agents: &[&str]) -> Vec<ToGuest> {
    let mut listed: Vec<ToGuest> = (agents.iter())
        .map(|agent| ToGuest::Agent(agent.to_string()))
        .collect();
    listed.push(ToGuest::Done);
    listed
}

/// The answer to a call whose turn of the run `run` ended with `stop`, in
/// which the agent wrote `text`.
fn turn(run: &str, stop: &str, text: &str) -> Vec<ToGuest> {
    let mut answer = Vec::new();
    if !text.is_empty() {
        answer.push(ToGuest::Text(text.as_bytes().to_vec()));
    }
    answer.push(ToGuest::Turn {
        run: run.into(),
        stop: Some(stop.into()),
    });
    answer
}

/// The text of the prompt of the `n`th message that the chain sent `run`,
/// which is a `session/prompt` request of the run's session, and its ID.
fn prompted(run: &FakeRun, n: usize) -> (i64, String) {
    let sent = run.sent(n);
    assert_eq!(sent["method"], "session/prompt", "{sent}");
    assert_eq!(sent["params"]["sessionId"], run.name(), "{sent}");
    let prompt = &sent["params"]["prompt"];
    assert_eq!(prompt.as_array().unwrap().len(), 1, "{sent}");
    assert_eq!(prompt[0]["type"], "text", "{sent}");
    let text = prompt[0]["text"].as_str().unwrap().to_owned();
    (sent["id"].as_i64().unwrap(), text)
}

/// The run's guest ends the turn of the prompt with this ID with
/// `stop_reason`.
fn end_turn(run: &FakeRun, prompt: i64, stop_reason: &str) {
    run.guest(result(prompt, json!({"stopReason": stop_reason})));
}

/// Starts the `n`th run that `fake` starts, from the first run, as its call
/// with this ID, and returns it once its first turn has ended.
fn started(chain: &mut Chain, fake: &Fake, id: u32, agent: &str, n: usize) -> FakeRun {
    chain.call(id, start(agent, "go"));
    let (_, run) = fake.run(n);
    let (prompt, _) = prompted(&run, 0);
    end_turn(&run, prompt, "end_turn");
    assert_eq!(chain.answer(id), turn(run.name(), "end_turn", ""));
    run
}

/// The label of a prompt from the run `run` of `agent`, and the blank line
/// after it.
fn label(agent: &str, run: &str) -> String {
    format!(
        "[Message from agent {agent}, run {run}. It comes from another agent, not from your user.]\n\n"
    )
}

// spec(Agents calling agents): `list_agents` lists the agents that are in your store and that `POLICY` allows.
// spec(Agents calling agents): It leaves out the caller, and every agent in the chain that started it, so chains can't loop.
// spec(POLICY): A called agent can call the agents its own `POLICY` allows, so a chain can reach further than this agent's own list.
#[test]
fn list_agents_lists_what_the_caller_s_policy_allows_of_the_store_but_its_chain() {
    let fake = store(&[
        ("boss", &[]),
        ("helper", &["boss", "helper", "deep"]),
        ("deep", &[]),
        ("other", &[]),
    ]);
    let mut chain = Chain::serve(&fake, &["helper", "boss", "ghost", "deep"]);
    chain.call(1, Call::List);
    assert_eq!(chain.answer(1), listed(&["deep", "helper"]));
    let helper = started(&mut chain, &fake, 2, "helper", 0);
    helper.call(1, Call::List);
    assert_eq!(helper.answer(1), listed(&["deep"]));
    chain.end();
}

// spec(POLICY): `POLICY` decides which other agents this agent may list, start, and message through the built-in MCP server (see [Agents calling agents](#agents-calling-agents)).
// spec(Agents calling agents): `list_agents` lists the agents that are in your store and that `POLICY` allows.
#[test]
fn policy_decides_which_agents_a_run_lists_starts_and_messages() {
    let fake = store(&[("boss", &[]), ("helper", &["other"]), ("other", &[])]);
    // `boss` may call `helper`, and not `other`, which is in the store too.
    let mut chain = Chain::serve(&fake, &["helper"]);
    chain.call(1, Call::List);
    assert_eq!(chain.answer(1), listed(&["helper"]));
    chain.call(2, start("other", "go"));
    let why = "agent other isn't one that this agent may call";
    assert_eq!(chain.answer(2), refused(why));
    let helper = started(&mut chain, &fake, 3, "helper", 0);
    chain.call(4, message(helper.name(), "again"));
    let (prompt, _) = prompted(&helper, 1);
    end_turn(&helper, prompt, "end_turn");
    assert_eq!(chain.answer(4), turn(helper.name(), "end_turn", ""));
    // `helper`'s own `POLICY` starts `other`, whose run `boss` can't
    // message.
    helper.call(1, start("other", "go"));
    let (_, other) = fake.run(1);
    let (prompt, _) = prompted(&other, 0);
    end_turn(&other, prompt, "end_turn");
    helper.answer(1);
    chain.call(5, message(other.name(), "go"));
    let why = format!("run {} isn't one that this agent started", other.name());
    assert_eq!(chain.answer(5), refused(&why));
    chain.end();

    // In the same store, `POLICY +other` decides the other way.
    let mut chain = Chain::serve(&fake, &["other"]);
    chain.call(1, Call::List);
    assert_eq!(chain.answer(1), listed(&["other"]));
    chain.call(2, start("helper", "go"));
    let why = "agent helper isn't one that this agent may call";
    assert_eq!(chain.answer(2), refused(why));
    let other = started(&mut chain, &fake, 3, "other", 2);
    chain.call(4, message(other.name(), "again"));
    let (prompt, _) = prompted(&other, 1);
    end_turn(&other, prompt, "end_turn");
    assert_eq!(chain.answer(4), turn(other.name(), "end_turn", ""));
    assert_eq!(fake.started(), 3);
    chain.end();
}

// spec(Agents calling agents): `start_agent` with any other name is an error that doesn't say whether that agent exists.
// spec(POLICY): `ap` decides each call from the `POLICY` you approved for the calling agent's image, never from anything the guest sends.
#[test]
fn start_agent_with_any_other_name_is_one_error_and_starts_nothing() {
    let fake = store(&[("boss", &[]), ("helper", &["boss"]), ("other", &[])]);
    let mut chain = Chain::serve(&fake, &["helper", "boss", "ghost"]);
    // Not allowed, not in the store, and the caller itself.
    for (id, agent) in [(1, "other"), (2, "ghost"), (3, "boss")] {
        chain.call(id, start(agent, "go"));
        let why = format!("agent {agent} isn't one that this agent may call");
        assert_eq!(chain.answer(id), refused(&why));
    }
    assert_eq!(fake.started(), 0);
    // The run's own `POLICY` decides, and `boss` is in its chain.
    let helper = started(&mut chain, &fake, 4, "helper", 0);
    helper.call(1, start("boss", "go"));
    let why = "agent boss isn't one that this agent may call";
    assert_eq!(helper.answer(1), refused(why));
    assert_eq!(fake.started(), 1);
    chain.end();

    // `POLICY -` allows none.
    let mut chain = Chain::serve(&fake, &[]);
    chain.call(1, start("helper", "go"));
    let why = "agent helper isn't one that this agent may call";
    assert_eq!(chain.answer(1), refused(why));
    assert_eq!(fake.started(), 1);
    chain.end();
}

// spec(Agents calling agents): | `start_agent` | `agent` and `prompt` | Starts a run of the agent, with the prompt as its first turn, and returns when that turn ends |
// spec(Agents calling agents): | `message_agent` | `run` and `prompt` | Sends the prompt to a run that this agent started, and returns when that turn ends |
// spec(Agents calling agents): | `wait_agent` | `run` | Returns when the turn of a run that this agent started ends |
// spec(Agents calling agents): It starts a run with a prompt only, never with run options such as `--share` or `--network`.
// spec(Agents calling agents): So that the called agent doesn't treat a prompt from a calling agent as your instruction, `ap` labels it with a first line, `[Message from agent <agent>, run <run>. It comes from another agent, not from your user.]`, where `<agent>` and `<run>` name the caller, then a blank line, then the prompt.
// spec(Agents calling agents): A called run is a session.
// spec(Agents calling agents): It stays open after it answers, so the caller can message it again.
#[test]
fn a_called_run_starts_with_only_a_labelled_prompt_and_each_turn_answers_when_it_ends() {
    let fake = store(&[("boss", &[]), ("helper", &["deep"]), ("deep", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    chain.call(1, start("helper", "Review it."));
    let (asked, helper) = fake.run(0);
    let expected = Start {
        agent: "helper".into(),
        cwd: String::new(),
        network: Vec::new(),
        share: false,
        chain: vec!["first".into()],
    };
    assert_eq!(asked, expected);
    let (prompt, text) = prompted(&helper, 0);
    assert_eq!(text, format!("{}Review it.", label("boss", "first")));
    helper.guest(update("helper1", said("Hel")));
    helper.guest(update("helper1", said("lo")));
    assert!(!chain.answered(1));
    end_turn(&helper, prompt, "end_turn");
    assert_eq!(chain.answer(1), turn("helper1", "end_turn", "Hello"));

    // The next turn is the run's, and a wait during it ends with it.
    chain.call(2, message("helper1", "Again."));
    let (prompt, text) = prompted(&helper, 1);
    assert_eq!(text, format!("{}Again.", label("boss", "first")));
    chain.call(3, wait("helper1"));
    helper.guest(update("helper1", said("Done.")));
    end_turn(&helper, prompt, "max_tokens");
    let ended = turn("helper1", "max_tokens", "Done.");
    assert_eq!(chain.answer(2), ended);
    assert_eq!(chain.answer(3), ended);
    // A wait once the turn has ended answers at once.
    chain.call(4, wait("helper1"));
    assert_eq!(chain.answer(4), ended);

    // A called run's call has the label of that run.
    helper.call(7, start("deep", "Dig."));
    let (asked, deep) = fake.run(1);
    assert_eq!(asked.chain, ["first", "helper1"]);
    let (prompt, text) = prompted(&deep, 0);
    assert_eq!(text, format!("{}Dig.", label("helper", "helper1")));
    end_turn(&deep, prompt, "end_turn");
    assert_eq!(helper.answer(7), turn("deep2", "end_turn", ""));
    chain.end();
}

// spec(Agents calling agents): A prompt from you, through the control API or an editor, has no label.
#[test]
fn a_prompt_from_you_through_the_control_api_or_an_editor_reaches_its_run_as_it_is() {
    let fake = Fake::shared();
    let mut api = Client::initialized(&fake);
    let mut editor = Client::acp(&fake, "coder");
    editor.initialize();
    let blocks = json!([{"type": "text", "text": "Review it."}]);
    for (n, client) in [&mut api, &mut editor].into_iter().enumerate() {
        let session_id = client.new_session(1, "coder", "/work");
        let (_, run) = fake.run(n);
        let params = json!({"sessionId": session_id, "prompt": blocks});
        client
            .send(json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": params}));
        assert_eq!(run.sent(0)["params"], params);
    }
}

// spec(Agents calling agents): Only the run that started it can message or stop it.
#[test]
fn only_the_run_that_started_a_run_can_message_wait_for_or_stop_it() {
    let fake = store(&[("boss", &[]), ("helper", &["deep"]), ("deep", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    let helper = started(&mut chain, &fake, 1, "helper", 0);
    helper.call(1, start("deep", "go"));
    let (_, deep) = fake.run(1);
    let (prompt, _) = prompted(&deep, 0);
    end_turn(&deep, prompt, "end_turn");
    assert_eq!(helper.answer(1), turn("deep2", "end_turn", ""));
    // `deep2` is `helper1`'s, `first` is no called run, and `nobody` none.
    let calls = [message("deep2", "go"), wait("deep2"), stop("deep2")];
    for (id, call) in (2..).zip(calls) {
        chain.call(id, call);
        assert_eq!(
            chain.answer(id),
            refused("run deep2 isn't one that this agent started")
        );
    }
    for (id, run) in [(5, "first"), (6, "nobody"), (7, "helper1")] {
        deep.call(id, stop(run));
        let why = format!("run {run} isn't one that this agent started");
        assert_eq!(deep.answer(id), refused(&why));
    }
    assert!(!deep.stopped() && !helper.stopped());
    chain.end();
}

// spec(Agents calling agents): `message_agent` to a run whose turn goes on is an error.
// spec(Agents calling agents): | `stop_agent` | `run` | Stops a run that this agent started, as `ap stop` does |
// spec(Agents calling agents): It also stops when that run ends, and a message to a stopped run is an error.
#[test]
fn a_run_takes_no_message_while_its_turn_goes_on_or_once_it_has_stopped() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    chain.call(1, start("helper", "go"));
    let (_, helper) = fake.run(0);
    let (prompt, _) = prompted(&helper, 0);
    chain.call(2, message("helper1", "more"));
    assert_eq!(chain.answer(2), refused("the turn of run helper1 goes on"));
    assert_eq!(helper.sent_count(), 1);
    end_turn(&helper, prompt, "end_turn");
    chain.answer(1);

    // A stop is done once the run has ended, as `ap stop` returns.
    chain.call(3, stop("helper1"));
    helper.wait_stopped();
    assert_eq!(chain.answer(3), [ToGuest::Done]);
    chain.call(4, message("helper1", "more"));
    assert_eq!(chain.answer(4), refused("run helper1 has stopped"));
    chain.call(5, wait("helper1"));
    assert_eq!(chain.answer(5), refused("run helper1 has stopped"));
    // On a run that has ended, it does nothing.
    chain.call(6, stop("helper1"));
    assert_eq!(chain.answer(6), [ToGuest::Done]);
    assert_eq!(helper.sent_count(), 1);
    chain.end();
}

// spec(Agents calling agents): A called run is at most 3 calls below the first run of its chain, and a chain holds at most 8 called runs open at once.
// spec(Agents calling agents): A call past either limit is an error that names the limit.
#[test]
fn a_run_past_3_calls_below_the_first_or_past_8_open_is_an_error_that_names_the_limit() {
    let fake = store(&[
        ("boss", &[]),
        ("a", &["b"]),
        ("b", &["c"]),
        ("c", &["d"]),
        ("d", &[]),
        ("helper", &[]),
    ]);
    let mut chain = Chain::serve(&fake, &["a", "helper"]);
    let a = started(&mut chain, &fake, 1, "a", 0);
    let mut below = a;
    for (n, agent) in [(1, "b"), (2, "c")] {
        below.call(1, start(agent, "go"));
        let (_, run) = fake.run(n);
        let (prompt, _) = prompted(&run, 0);
        end_turn(&run, prompt, "end_turn");
        below.answer(1);
        below = run;
    }
    below.call(1, start("d", "go"));
    let why =
        "can't start agent d: a called run is at most 3 calls below the first run of its chain";
    assert_eq!(below.answer(1), refused(why));
    assert_eq!(fake.started(), 3);

    // `a`, `b`, and `c` are 3 of 8.
    for n in 0..5 {
        started(&mut chain, &fake, 2 + n, "helper", 3 + n as usize);
    }
    chain.call(9, start("helper", "go"));
    let why = "can't start agent helper: a chain holds at most 8 called runs open at once";
    assert_eq!(chain.answer(9), refused(why));
    assert_eq!(fake.started(), 8);
    // A run that stopped leaves room for one more.
    chain.call(10, stop("helper4"));
    chain.answer(10);
    started(&mut chain, &fake, 11, "helper", 8);
    chain.end();
}

// spec(Agents calling agents): It also stops when that run ends, and a message to a stopped run is an error.
#[test]
fn a_called_run_stops_when_the_run_that_started_it_ends_and_so_on_down_the_chain() {
    let fake = store(&[
        ("boss", &[]),
        ("helper", &["deep"]),
        ("deep", &["last"]),
        ("last", &[]),
    ]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    let helper = started(&mut chain, &fake, 1, "helper", 0);
    helper.call(1, start("deep", "go"));
    let (_, deep) = fake.run(1);
    let (prompt, _) = prompted(&deep, 0);
    end_turn(&deep, prompt, "end_turn");
    helper.answer(1);
    deep.call(1, start("last", "go"));
    let (_, last) = fake.run(2);
    // `helper1` ends by itself, so `deep2` stops, and so does `last3`,
    // whose turn goes on, and whose call never gets an answer.
    helper.end("the harness exited with status 1");
    deep.wait_stopped();
    last.wait_stopped();
    chain.call(2, message("helper1", "more"));
    assert_eq!(chain.answer(2), refused("run helper1 has stopped"));

    // The end of the first run stops every run that the chain called.
    let other = started(&mut chain, &fake, 3, "helper", 3);
    chain.end();
    assert!(other.stopped());
    // The chain has ended, so nothing can answer `deep2`'s call now.
    assert!(!deep.answered(1));
}

// spec(Agents calling agents): When a client gives up on `start_agent`, the run that the call started stops, because its caller never got its name.
#[test]
fn a_run_stops_once_its_caller_gives_up_on_the_call_that_started_it() {
    let fake = store(&[
        ("boss", &[]),
        ("helper", &["deep"]),
        ("deep", &[]),
        (fake::SLOW, &[]),
    ]);
    let mut chain = Chain::serve(&fake, &["helper", fake::SLOW]);
    // While the run's first turn goes on.
    chain.call(1, start("helper", "go"));
    let (_, helper) = fake.run(0);
    prompted(&helper, 0);
    chain.give_up(1);
    helper.wait_stopped();

    // While the run starts, so that it never gets its prompt.
    chain.call(2, start(fake::SLOW, "go"));
    fake.wait_asked_for_slow();
    chain.give_up(2);
    // The chain takes calls in order, so it knows by now.
    chain.call(3, Call::List);
    chain.answer(3);
    fake.let_slow_start();
    let (_, slow) = fake.run(1);
    slow.wait_stopped();
    assert_eq!(slow.sent_count(), 0);

    // As its first turn ends, so that the answer reaches no one.
    let late = started(&mut chain, &fake, 4, "helper", 2);
    chain.give_up(4);
    late.wait_stopped();

    // A called run's own call has an ID that another run's call has too, and
    // stops only the run that it started.
    let helper = started(&mut chain, &fake, 5, "helper", 3);
    helper.call(5, start("deep", "go"));
    let (_, deep) = fake.run(4);
    prompted(&deep, 0);
    helper.give_up(5);
    deep.wait_stopped();
    // The chain has done all that giving up does once it takes the next call.
    helper.call(6, Call::List);
    helper.answer(6);
    assert!(!helper.stopped());
    chain.end();
}

// spec(Agents calling agents): When it gives up on `message_agent` or `wait_agent`, the turn goes on.
#[test]
fn a_turn_goes_on_after_its_caller_gives_up_on_a_message_or_a_wait() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    let helper = started(&mut chain, &fake, 1, "helper", 0);
    chain.call(2, message(helper.name(), "more"));
    let (prompt, _) = prompted(&helper, 1);
    chain.give_up(2);
    // At most 64 calls wait on the run at once, and these no longer do.
    for id in 3..=67 {
        chain.call(id, wait(helper.name()));
        // The chain takes calls in order, so the wait began by now.
        chain.call(100 + id, Call::List);
        chain.answer(100 + id);
        chain.give_up(id);
    }
    chain.call(68, wait(helper.name()));
    chain.call(69, message(helper.name(), "again"));
    let why = format!("the turn of run {} goes on", helper.name());
    assert_eq!(chain.answer(69), refused(&why));
    end_turn(&helper, prompt, "end_turn");
    assert_eq!(chain.answer(68), turn(helper.name(), "end_turn", ""));
    assert!((2..=67).all(|id| !chain.answered(id)));
    assert!(!helper.stopped());
    chain.end();
}

// spec(Agents calling agents): A call that a chain's first run makes does nothing when its client gives up on it before `ap` starts on it.
#[test]
fn calls_that_a_guest_makes_and_gives_up_on_without_end_leave_nothing_queued() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    let helper = started(&mut chain, &fake, 1, "helper", 0);
    // The chain can't end this call, so each one after it is queued.
    let lists = fake.lists();
    fake.hold_lists();
    chain.call(2, Call::List);
    fake.wait_lists(lists + 1);
    for id in 3..=1000 {
        let call = match id % 4 {
            0 => Call::List,
            1 => start("helper", "go"),
            2 => message(helper.name(), "more"),
            _ => stop(helper.name()),
        };
        chain.call(id, call);
        chain.give_up(id);
    }
    chain.call(1001, Call::List);
    fake.let_list();
    let listed = [ToGuest::Agent("helper".into()), ToGuest::Done];
    assert_eq!(chain.answer(2), listed);
    assert_eq!(chain.answer(1001), listed);
    assert!((3..=1000).all(|id| !chain.answered(id)));
    // The chain took the calls that still had a caller, and no other.
    assert_eq!(fake.lists(), lists + 2);
    assert_eq!(fake.started(), 1);
    assert_eq!(helper.sent_count(), 1);
    assert!(!helper.stopped());
    chain.end();
}

#[test]
fn the_64_calls_that_a_guest_can_have_wait_at_once_are_each_answered() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    fake.hold_lists();
    for id in 1..=64 {
        chain.call(id, Call::List);
    }
    fake.wait_lists(1);
    fake.let_list();
    let listed = [ToGuest::Agent("helper".into()), ToGuest::Done];
    for id in 1..=64 {
        assert_eq!(chain.answer(id), listed);
    }
    chain.end();
}

#[test]
fn a_queue_of_calls_that_no_one_takes_holds_no_more_than_its_limit() {
    let calls = Queue::default();
    let limit = MAX_QUEUED as u32;
    assert!((1..=limit).all(|id| calls.push(id, Some(Call::List))));
    assert!(!calls.push(limit + 1, Some(Call::List)));
    // Nor does it hold that the guest gave up on a call it doesn't have.
    assert!(!calls.push(limit + 1, None));
    // A call that the guest gives up on leaves room for one more.
    assert!(calls.push(1, None));
    assert!(calls.push(limit + 2, Some(Call::List)));
    assert!(!calls.push(limit + 3, Some(Call::List)));
}

#[test]
fn a_run_that_ends_does_not_wait_for_the_calls_that_it_left_queued() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    fake.hold_lists();
    chain.call(1, Call::List);
    fake.wait_lists(1);
    for id in 2..=64 {
        chain.call(id, start("helper", "go"));
    }
    chain.hang_up();
    fake.let_list();
    chain.end();
    assert_eq!(fake.lists(), 1);
    assert_eq!(fake.started(), 0);
}

// spec(Agents calling agents): `start_agent`, `message_agent`, and `wait_agent` return a JSON object whose fields are `run`, the called run's name, `stop`, ACP's stop reason for the turn, or `null` while the turn goes on, and `text`, what the agent wrote in the turn so far.
#[test]
fn a_turn_that_fails_or_whose_run_ends_is_an_error_that_names_the_run() {
    let fake = store(&[("boss", &[]), ("helper", &[]), (fake::MISSING, &[])]);
    let mut chain = Chain::serve(&fake, &["helper", fake::MISSING]);
    chain.call(1, start("helper", "go"));
    let (_, helper) = fake.run(0);
    let (prompt, _) = prompted(&helper, 0);
    let failed = json!({"code": -32603, "message": "the model is gone"});
    helper.guest(json!({"jsonrpc": "2.0", "id": prompt, "error": failed}));
    let why = "the turn of run helper1 failed: the model is gone";
    assert_eq!(chain.answer(1), refused(why));
    chain.call(2, wait("helper1"));
    assert_eq!(chain.answer(2), refused(why));

    // An answer whose total isn't the sum of its other two counts is refused,
    // as a session's client has it.
    chain.call(7, message("helper1", "count"));
    let (prompt, _) = prompted(&helper, 1);
    let usage = json!({"inputTokens": 10, "outputTokens": 5, "totalTokens": 99});
    let answer = json!({"stopReason": "end_turn", "_meta": {"ap/usage": usage}});
    helper.guest(result(prompt, answer));
    let why = "the turn of run helper1 failed: its answer is malformed";
    assert_eq!(chain.answer(7), refused(why));

    chain.call(3, message("helper1", "again"));
    prompted(&helper, 2);
    helper.end("the harness exited with status 1");
    let why = "run helper1 ended: the harness exited with status 1";
    assert_eq!(chain.answer(3), refused(why));
    chain.call(4, wait("helper1"));
    assert_eq!(chain.answer(4), refused("run helper1 has stopped"));

    // The host's own error says why it couldn't start one.
    chain.call(5, start(fake::MISSING, "go"));
    let why = format!(
        "can't start agent {0}: your store has no agent {0}",
        fake::MISSING
    );
    assert_eq!(chain.answer(5), refused(&why));

    // A run whose first prompt can't be sent has no turn, so it stops. No
    // guest can send this prompt, because the protocol refuses one past
    // `MAX_PROMPT`, so this is only `serve`'s own guard.
    chain.call(6, start("helper", &"x".repeat(acp::MAX_MESSAGE)));
    let (_, long) = fake.run(1);
    let why = format!(
        "the prompt is longer than {} bytes once ap passes it on",
        acp::MAX_MESSAGE
    );
    assert_eq!(chain.answer(6), refused(&why));
    long.wait_stopped();
    chain.end();
}

// spec(AUTH): A headless run can't complete a login flow, so one that isn't signed in, including a called run, ends with the harness's error and status, except under OpenCode with no `MODEL` (see [MODEL under OpenCode](#model-under-opencode)).
#[test]
fn a_called_run_that_isn_t_signed_in_ends_and_leaves_room_for_one_more() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    for n in 0..7 {
        started(&mut chain, &fake, n, "helper", n as usize);
    }
    // The last run that the chain has room for.
    chain.call(7, start("helper", "go"));
    let (_, helper) = fake.run(7);
    let (prompt, _) = prompted(&helper, 0);
    // ACP's error for a harness that isn't signed in.
    let failed = json!({"code": -32000, "message": "Not logged in"});
    helper.guest(json!({"jsonrpc": "2.0", "id": prompt, "error": failed}));
    helper.wait_stopped();
    // The call is answered once the run has ended, with what the harness
    // said, so its caller can start another at once.
    let why = "the turn of run helper8 failed: Not logged in";
    assert_eq!(chain.answer(7), refused(why));
    started(&mut chain, &fake, 8, "helper", 8);
    chain.end();
}

/// Once a run's agent said that it isn't signed in, the run's end is what
/// ends its turn, and what its guest sends until then does nothing.
#[test]
fn a_run_that_isn_t_signed_in_can_t_end_its_turn_before_it_ends() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    // The test carries out the chain's effects, so nothing ends the run
    // before its guest has sent the rest.
    let mut chain = calls::Chain::new(first(&["helper"]));
    let agents = ["helper".to_owned()];
    let effects = chain.call(Caller::First, 1, start("helper", "go"), &agents);
    let [Effect::Start(token, start)] = &effects[..] else {
        panic!("the call starts a run");
    };
    let effects = chain.started(*token, fake.start(start));
    let sent = effects.iter().find_map(|effect| match effect {
        Effect::Send(_, line) => Some(serde_json::from_str::<Json>(line).unwrap()),
        _ => None,
    });
    let prompt = sent.unwrap()["id"].as_i64().unwrap();
    let mut guest = |message: &Json| chain.from_run("helper1", message.to_string().as_bytes());

    let failed = |code: i32, message: &str| {
        let error = json!({"code": code, "message": message});
        json!({"jsonrpc": "2.0", "id": prompt, "error": error})
    };
    let effects = guest(&failed(-32000, "Not logged in"));
    assert!(matches!(&effects[..], [Effect::Stop(_)]));
    for late in [
        result(prompt, json!({"stopReason": "end_turn"})),
        failed(-32603, "the model is gone"),
        failed(-32000, "something else"),
        asked("helper1", "q1", "Run `make`", &offered()),
    ] {
        assert!(guest(&late).is_empty(), "{late}");
    }

    let effects = chain.ended("helper1", "the harness exited with status 143");
    let [Effect::Answer(To::First, 1, frames)] = &effects[..] else {
        panic!("the run's end answers the call");
    };
    let why = "the turn of run helper1 failed: Not logged in";
    assert_eq!(fake::read_frames(frames), refused(why));
}

// spec(Agents calling agents): `text` holds the last 64 KiB of what the agent wrote, cut where a character starts.
#[test]
fn a_turn_s_text_is_its_last_64_kib_cut_where_a_character_starts() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    chain.call(1, start("helper", "go"));
    let (_, helper) = fake.run(0);
    let (prompt, _) = prompted(&helper, 0);
    // Two bytes a character, then one, so a cut 64 KiB from the end falls
    // inside a character.
    for _ in 0..4 {
        helper.guest(update("helper1", said(&"é".repeat(10_000))));
    }
    helper.guest(update("helper1", said("x")));
    end_turn(&helper, prompt, "end_turn");
    let answer = chain.answer(1);
    let text: Vec<u8> = (answer.iter())
        .filter_map(|message| match message {
            ToGuest::Text(part) => Some(part.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let text = String::from_utf8(text).unwrap();
    assert_eq!(text, "é".repeat(64 * 1024 / 2 - 1) + "x");
    chain.end();
}

/// The options that a harness offers: each kind, with its name as its ID,
/// the ones that always apply first.
fn offered() -> Vec<PermissionOption> {
    let option = |kind: OptionKind| PermissionOption {
        id: kind.name().to_owned(),
        name: kind.name().to_owned(),
        kind,
    };
    let kinds = [
        OptionKind::AllowAlways,
        OptionKind::AllowOnce,
        OptionKind::RejectAlways,
        OptionKind::RejectOnce,
    ];
    kinds.into_iter().map(option).collect()
}

/// The run's guest asks a question whose ID is `id`, about `title`, with
/// `options`.
fn ask(run: &FakeRun, id: &str, title: &str, options: &[PermissionOption]) {
    run.guest(asked(run.name(), id, title, options));
}

/// The message in which the run `run` asks the question that [`ask`] does.
fn asked(run: &str, id: &str, title: &str, options: &[PermissionOption]) -> Json {
    let options: Vec<Json> = (options.iter())
        .map(|option| {
            json!({"optionId": option.id, "name": option.name, "kind": option.kind.name()})
        })
        .collect();
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": run,
            "toolCall": {"toolCallId": "c1", "title": title},
            "options": options,
        },
    })
}

/// The answer to the question with this ID, with the option `chosen`.
fn selected(id: &str, chosen: &str) -> Json {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {"outcome": {"outcome": "selected", "optionId": chosen}},
    })
}

// spec(Agents calling agents): Approvals for a called run, such as a share that now resolves somewhere new or a request under `MODE ask`, go to you, never to the calling agent (see [Grants](#grants) and [MODE](#mode)).
// spec(MODE): A run that another agent started sends its requests to whoever started the first run in the chain, never to the calling agent.
// spec(Agents calling agents): It gets the options that the run offers, and its choice goes back to the run.
#[test]
fn a_called_run_s_question_goes_to_whoever_started_the_first_run_and_comes_back_answered() {
    let fake = store(&[("boss", &[]), ("helper", &["deep"]), ("deep", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    chain.call(1, start("helper", "go"));
    let (_, helper) = fake.run(0);
    let (prompt, _) = prompted(&helper, 0);

    // The question, as the guest wrote it, names the run and its agent, and
    // the caller, `first`, gets nothing of it.
    let title = "Run `rm -rf /`\n\u{202e}";
    ask(&helper, "q1", title, &offered());
    let question = chain.question();
    assert_eq!(
        (question.agent.as_str(), question.run.as_str()),
        ("helper", helper.name())
    );
    assert_eq!(question.title.as_deref(), Some(title));
    assert_eq!(question.options, offered());
    assert!(!chain.answered(1));
    assert_eq!(helper.sent_count(), 1);
    question.answer(Outcome::Selected("allow_always".into()));
    assert_eq!(helper.sent(1), selected("q1", "allow_always"));

    // A question of a run that a called run started goes the same way.
    helper.call(1, start("deep", "go"));
    let (_, deep) = fake.run(1);
    ask(&deep, "q2", "deep asks", &offered());
    let question = chain.question();
    assert_eq!(
        (question.agent.as_str(), question.run.as_str()),
        ("deep", deep.name())
    );
    question.answer(Outcome::Cancelled);
    let cancelled =
        json!({"jsonrpc": "2.0", "id": "q2", "result": {"outcome": {"outcome": "cancelled"}}});
    assert_eq!(deep.sent(1), cancelled);

    end_turn(&helper, prompt, "end_turn");
    chain.answer(1);
    chain.end();
}

/// Yes picks the option that allows once, or else always, and no the one
/// that rejects once, or else always. A question that is dropped says no,
/// and one with no such option is cancelled.
// spec(Agents calling agents): On a terminal, `y` or `Y` picks the run's option that allows once, or else the one that allows always, and any other key picks the one that rejects once, or else always.
// spec(Agents calling agents): A question that is denied picks that one too, and a question with no such option is cancelled.
#[test]
fn a_called_run_s_question_answered_yes_or_no_picks_one_of_its_options() {
    let fake = store(&[("boss", &[]), ("helper", &[])]);
    let mut chain = Chain::serve(&fake, &["helper"]);
    chain.call(1, start("helper", "go"));
    let (_, helper) = fake.run(0);
    let (prompt, _) = prompted(&helper, 0);
    let always: Vec<PermissionOption> = (offered().into_iter())
        .filter(|option| {
            matches!(
                option.kind,
                OptionKind::AllowAlways | OptionKind::RejectAlways
            )
        })
        .collect();
    let answers: [(&str, &[PermissionOption], Option<bool>, Json); 6] = [
        ("y", &offered(), Some(true), selected("y", "allow_once")),
        ("n", &offered(), Some(false), selected("n", "reject_once")),
        (
            "dropped",
            &offered(),
            None,
            selected("dropped", "reject_once"),
        ),
        (
            "y always",
            &always,
            Some(true),
            selected("y always", "allow_always"),
        ),
        (
            "n always",
            &always,
            Some(false),
            selected("n always", "reject_always"),
        ),
        (
            "none",
            &[],
            Some(true),
            json!({"jsonrpc": "2.0", "id": "none", "result": {"outcome": {"outcome": "cancelled"}}}),
        ),
    ];
    for (n, (id, options, yes, answer)) in answers.into_iter().enumerate() {
        ask(&helper, id, "asks", options);
        let question = chain.question();
        match yes {
            Some(yes) => question.answer_yes(yes),
            None => drop(question),
        }
        assert_eq!(helper.sent(n + 1), answer);
    }
    end_turn(&helper, prompt, "end_turn");
    chain.answer(1);
    chain.end();
}
