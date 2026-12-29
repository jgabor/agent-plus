//! The calls that a guest makes to other agents, from SPEC.md's `Agents
//! calling agents`, which the `ap` process of a chain's first run answers
//! for every run in the chain.
//!
//! A chain is its first run, and each run that a run in it called. The host
//! starts a called run as a session's run, with the caller's prompt as its
//! first turn, and the chain talks to it as the control API's server talks
//! to a session's run. A called run passes on each call that its own guest
//! makes, so the first run's `ap` answers them all.
//!
//! [`Chain`] decides what each call does, and does no I/O. It decides from
//! the `POLICY` that the host read from the calling agent's image, and from
//! what the chain has started, never from anything a guest sends, whose
//! every byte the guest chose. It returns [`Effect`]s, which [`serve`]
//! carries out with no lock held. The chain has a thread that takes the
//! first run's calls, and each called run has one that reads it.
//!
//! A called run's questions go to whoever started the first run, never to
//! the run that called it: [`serve`] gives each [`Question`] to the asker
//! that `ap` gives it, which asks you, or drops it, which answers no.

use crate::{Host, Received, Run, Start, Started, lock, next, outcome_line, prompt_answer};
use acp::{Content, Error, Id, Message, Notification, Outcome, Request};
use acp::{OptionKind, PermissionOption, RequestPermission, SessionUpdate, StopReason};
use agentfile::Policy;
use guest::protocol::{Call, MAX_OUTPUT, MAX_TEXT, ToGuest, frames};
use std::collections::{BTreeMap, VecDeque};
use std::mem;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::{self, Scope};

/// How many calls below its chain's first run a called run can be.
pub const MAX_DEPTH: usize = 3;
/// How many called runs a chain can have open at once.
pub const MAX_OPEN: usize = 8;
/// How many bytes of a turn's text the chain keeps: the last ones, so a
/// guest that writes without end holds a bounded amount of your host's
/// memory.
pub const MAX_TURN_TEXT: usize = 64 * 1024;
/// How many calls can wait on one run at once. Only the run that started it
/// calls it, whose guest has at most this many connections open, and a call
/// that the guest gave up on no longer waits.
const MAX_WAITING: usize = 64;
/// How many entries a [`Queue`] holds: a call for each connection that the
/// first run's guest can have open at once, and as many that the chain took
/// and the guest has since given up on.
pub const MAX_QUEUED: usize = 2 * MAX_WAITING;

/// The run that made a call: the chain's first run, or a run that the chain
/// called, by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    First,
    Called(String),
}

/// A chain's first run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct First {
    /// The run's name.
    pub name: String,
    /// Its agent.
    pub agent: String,
    /// The `POLICY` that you approved for the image it started from.
    pub policy: Policy,
}

/// Where the answer to a call goes: back to the run that made it.
pub enum To<R> {
    First,
    Run(Arc<R>),
}

/// What the chain does, in the order that a [`Chain`] gives.
pub enum Effect<R> {
    /// Answers the call with this ID with these frames, which end it.
    Answer(To<R>, u32, Vec<u8>),
    /// Asks the host to start a called run, and gives what the host did to
    /// [`Chain::started`], with this token.
    Start(i64, Start),
    /// Sends a line, one ACP message, to a called run.
    Send(Arc<R>, String),
    /// Reads a new called run, which has this name, until it ends, and gives
    /// each message to [`Chain::from_run`], each call to [`Chain::call`], each
    /// call that it gave up on to [`Chain::gave_up`], and its end to
    /// [`Chain::ended`].
    Relay(String, Arc<R>),
    /// Stops a called run.
    Stop(Arc<R>),
    /// Gives a called run's question to whoever started the first run.
    Ask(Question),
}

/// A question that a called run asks, such as its harness's request under
/// `MODE ask`, for whoever started the chain's first run to answer. One
/// that is dropped unanswered is answered no.
pub struct Question {
    /// The agent of the run that asks.
    pub agent: String,
    /// The run that asks, by name.
    pub run: String,
    /// What it asks: the title of its tool call, as the guest wrote it.
    pub title: Option<String>,
    /// The options that it offers, as the guest wrote them.
    pub options: Vec<PermissionOption>,
    /// The run, which the question doesn't keep from ending, and the ID of
    /// its request, until the question is answered.
    asked: Option<(Weak<dyn Run>, Id)>,
}

impl Question {
    /// The question that `asked`, the request with this ID, asks of the run
    /// `run` of `agent`, which `to` is.
    pub fn new<R: Run + 'static>(
        agent: &str,
        run: &str,
        asked: RequestPermission,
        to: &Arc<R>,
        id: Id,
    ) -> Question {
        let to: Weak<dyn Run> = Arc::<R>::downgrade(to);
        Question {
            agent: agent.to_owned(),
            run: run.to_owned(),
            title: asked.tool_call.title,
            options: asked.options,
            asked: Some((to, id)),
        }
    }

    /// Whether the run that asks has ended, so that no answer reaches it.
    pub fn is_gone(&self) -> bool {
        (self.asked.as_ref()).is_none_or(|(run, _)| run.strong_count() == 0)
    }

    /// Answers the question with `chosen`, such as an option it offers.
    pub fn answer(mut self, chosen: Outcome) {
        self.send(chosen);
    }

    /// Answers the question yes or no, as [`yes_or_no`] picks an option.
    pub fn answer_yes(mut self, yes: bool) {
        let chosen = yes_or_no(&self.options, yes);
        self.send(chosen);
    }

    fn send(&mut self, chosen: Outcome) {
        if let Some((run, id)) = self.asked.take()
            && let Some(run) = run.upgrade()
            && let Some(line) = outcome_line(id, chosen)
        {
            run.send(&line);
        }
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        let no = yes_or_no(&self.options, false);
        self.send(no);
    }
}

/// The answer, yes or no, to a question that offers `options`: yes picks the
/// first option that allows once, or else the first that allows always, and
/// no the first that rejects once, or else always. With no such option, the
/// question is cancelled, which says no.
fn yes_or_no(options: &[PermissionOption], yes: bool) -> Outcome {
    let kinds = match yes {
        true => [OptionKind::AllowOnce, OptionKind::AllowAlways],
        false => [OptionKind::RejectOnce, OptionKind::RejectAlways],
    };
    (kinds.iter())
        .find_map(|kind| options.iter().find(|option| option.kind == *kind))
        .map_or(Outcome::Cancelled, |option| {
            Outcome::Selected(option.id.clone())
        })
}

/// A chain: the runs that it called, and what each one does. It decides
/// what each call does, and does no I/O.
pub struct Chain<R> {
    first: First,
    /// Each run that the chain called, by name, the stopped ones too, so a
    /// call can tell a stopped run from one that the caller never started.
    runs: BTreeMap<String, Called<R>>,
    /// The starts under way, by token.
    starting: BTreeMap<i64, Starting>,
    /// The last token given.
    tokens: i64,
    /// The ID of the last prompt sent to a run.
    sent: i64,
    /// Whether the first run has ended, after which the chain stops each run
    /// as it starts.
    ended: bool,
}

/// A run that the chain called.
struct Called<R> {
    /// The run, until it ends.
    run: Option<Arc<R>>,
    agent: String,
    policy: Policy,
    /// The run that started it.
    caller: Caller,
    /// The ID of that run's call that started it.
    start: u32,
    turn: Turn,
    /// The `stop_agent` calls that wait for it to end.
    stopping: Vec<u32>,
}

/// A run's turn, or its end.
enum Turn {
    /// A turn goes on: the ID of its prompt, what the agent wrote in it so
    /// far, and the calls that wait for it to end.
    Going {
        prompt: i64,
        text: String,
        waiting: Vec<u32>,
        /// Why the turn fails once the run ends, when the chain stopped the
        /// run because its agent isn't signed in.
        signed_out: Option<String>,
    },
    /// The last turn ended, with its stop reason, or why it failed, and what
    /// the agent wrote in it.
    Ended {
        stop: Result<StopReason, String>,
        text: String,
    },
    /// The run has stopped.
    Stopped,
}

/// A start under way: the call that asked for it, and what it asked.
struct Starting {
    caller: Caller,
    id: u32,
    /// Whether the caller has given up on the call.
    given_up: bool,
    agent: String,
    prompt: String,
}

impl<R: Run + 'static> Chain<R> {
    /// A chain whose first run is `first`, which has called no run yet.
    pub fn new(first: First) -> Self {
        Chain {
            first,
            runs: BTreeMap::new(),
            starting: BTreeMap::new(),
            tokens: 0,
            sent: 0,
            ended: false,
        }
    }

    /// What the call with this ID, which `from` made, does. `agents` are
    /// the agents in your store.
    pub fn call(&mut self, from: Caller, id: u32, call: Call, agents: &[String]) -> Vec<Effect<R>> {
        // A run that stopped calls nothing, and nothing would read an answer.
        let Some(to) = self.to(&from) else {
            return Vec::new();
        };
        let answered = match call {
            Call::List => {
                let line = self.line(&from);
                let mut callable: Vec<&String> = (agents.iter())
                    .filter(|agent| self.policy(&from).allows(agent))
                    .filter(|agent| !line.iter().any(|(_, of)| of == agent))
                    .collect();
                callable.sort();
                callable.dedup();
                let mut listed: Vec<ToGuest> = (callable.into_iter())
                    .map(|agent| ToGuest::Agent(agent.clone()))
                    .collect();
                listed.push(ToGuest::Done);
                Ok(frames(&listed))
            }
            Call::Start { agent, prompt } => {
                return self.start(to, from, id, agent, prompt, agents);
            }
            Call::Message { run, prompt } => return self.message(to, &from, id, &run, &prompt),
            Call::Wait { run } => self.wait(&from, id, &run),
            Call::Stop { run } => return self.stop(to, &from, id, &run),
        };
        match answered {
            Ok(frames) if frames.is_empty() => Vec::new(),
            Ok(frames) => vec![Effect::Answer(to, id, frames)],
            Err(why) => vec![Effect::Answer(to, id, refusal(&why))],
        }
    }

    /// What `from` giving up on its call with this ID does: the call waits
    /// for nothing more, and the run that it started stops, even as it
    /// starts, or once its first turn has ended, because `from` never got
    /// its name.
    pub fn gave_up(&mut self, from: &Caller, id: u32) -> Vec<Effect<R>> {
        for starting in self.starting.values_mut() {
            starting.given_up |= starting.caller == *from && starting.id == id;
        }
        let mut effects = Vec::new();
        for called in self.runs.values_mut().filter(|run| run.caller == *from) {
            if let Turn::Going { waiting, .. } = &mut called.turn {
                waiting.retain(|call| *call != id);
            }
            called.stopping.retain(|call| *call != id);
            if called.start == id {
                effects.extend(called.run.clone().map(Effect::Stop));
            }
        }
        effects
    }

    fn start(
        &mut self,
        to: To<R>,
        from: Caller,
        id: u32,
        agent: String,
        prompt: String,
        agents: &[String],
    ) -> Vec<Effect<R>> {
        let refuse = |why: String| vec![Effect::Answer(to, id, refusal(&why))];
        // One error for each agent it can't call, so that it says nothing of
        // what your store holds.
        let line = self.line(&from);
        let callable = self.policy(&from).allows(&agent)
            && agents.contains(&agent)
            && !line.iter().any(|(_, of)| *of == agent);
        if !callable {
            return refuse(format!("agent {agent} isn't one that this agent may call"));
        }
        if line.len() > MAX_DEPTH {
            return refuse(format!(
                "can't start agent {agent}: a called run is at most {MAX_DEPTH} calls below the first run of its chain"
            ));
        }
        let open = (self.runs.values()).filter(|run| run.run.is_some()).count();
        if open + self.starting.len() >= MAX_OPEN {
            return refuse(format!(
                "can't start agent {agent}: a chain holds at most {MAX_OPEN} called runs open at once"
            ));
        }
        let chain = line.iter().map(|(name, _)| name.to_string()).collect();
        let start = Start {
            agent: agent.clone(),
            cwd: String::new(),
            network: Vec::new(),
            share: false,
            chain,
        };
        let token = next(&mut self.tokens);
        let starting = Starting {
            caller: from,
            id,
            given_up: false,
            agent,
            prompt,
        };
        self.starting.insert(token, starting);
        vec![Effect::Start(token, start)]
    }

    /// What the chain does once the host started the run that the start with
    /// this token asked for, or failed to: its first turn starts, with the
    /// caller's prompt.
    pub fn started(&mut self, token: i64, started: Result<Started<R>, Error>) -> Vec<Effect<R>> {
        let Some(starting) = self.starting.remove(&token) else {
            return Vec::new();
        };
        let Starting {
            caller,
            id,
            given_up,
            agent,
            prompt,
        } = starting;
        let to = self.to(&caller).filter(|_| !given_up);
        let started = match started {
            Ok(started) => started,
            Err(failed) => {
                let why = format!("can't start agent {agent}: {}", failed.message);
                return to
                    .map(|to| Effect::Answer(to, id, refusal(&why)))
                    .into_iter()
                    .collect();
            }
        };
        let run = Arc::new(started.run);
        let name = started.name;
        let mut effects = vec![Effect::Relay(name.clone(), run.clone())];
        // Its caller has ended, or gave up on it, so it stops as it starts.
        let Some(to) = to.filter(|_| !self.ended) else {
            effects.push(Effect::Stop(run.clone()));
            let called = Called {
                run: Some(run),
                agent,
                policy: started.policy,
                caller,
                start: id,
                turn: Turn::Stopped,
                stopping: Vec::new(),
            };
            self.runs.insert(name, called);
            return effects;
        };
        let labelled = self.labelled(&caller, &prompt);
        let (turn, sent) = match self.prompt(&name, labelled, id) {
            Ok((turn, line)) => (turn, Effect::Send(run.clone(), line)),
            // A run with no first turn is of no use to its caller.
            Err(why) => {
                effects.push(Effect::Answer(to, id, refusal(&why)));
                (Turn::Stopped, Effect::Stop(run.clone()))
            }
        };
        effects.push(sent);
        let called = Called {
            run: Some(run),
            agent,
            policy: started.policy,
            caller,
            start: id,
            turn,
            stopping: Vec::new(),
        };
        self.runs.insert(name, called);
        effects
    }

    fn message(
        &mut self,
        to: To<R>,
        from: &Caller,
        id: u32,
        name: &str,
        prompt: &str,
    ) -> Vec<Effect<R>> {
        let refuse = |why: String| vec![Effect::Answer(to, id, refusal(&why))];
        let labelled = self.labelled(from, prompt);
        let run = match self.started_by(from, name) {
            Ok(run) => run,
            Err(why) => return refuse(why),
        };
        let live = match (&run.turn, &run.run) {
            (Turn::Stopped, _) | (_, None) => return refuse(format!("run {name} has stopped")),
            (Turn::Going { .. }, _) => return refuse(format!("the turn of run {name} goes on")),
            (Turn::Ended { .. }, Some(live)) => live.clone(),
        };
        match self.prompt(name, labelled, id) {
            Ok((turn, line)) => {
                self.runs.get_mut(name).expect("found above").turn = turn;
                vec![Effect::Send(live, line)]
            }
            Err(why) => refuse(why),
        }
    }

    /// A new turn of the run `name`, with `text` as its prompt, which the
    /// call with this ID waits for, and the line that starts it.
    fn prompt(&mut self, name: &str, text: String, id: u32) -> Result<(Turn, String), String> {
        let sent = next(&mut self.sent);
        let request = Request::Prompt {
            session_id: name.to_owned(),
            prompt: vec![Content::Text(text)],
        };
        let line = (Message::Request {
            id: Id::Number(sent),
            request,
        })
        .write()
        .map_err(|_| {
            format!(
                "the prompt is longer than {} bytes once ap passes it on",
                acp::MAX_MESSAGE
            )
        })?;
        let turn = Turn::Going {
            prompt: sent,
            text: String::new(),
            waiting: vec![id],
            signed_out: None,
        };
        Ok((turn, line))
    }

    fn wait(&mut self, from: &Caller, id: u32, name: &str) -> Result<Vec<u8>, String> {
        let run = self.started_by_mut(from, name)?;
        match &mut run.turn {
            Turn::Stopped => Err(format!("run {name} has stopped")),
            Turn::Going { waiting, .. } if waiting.len() >= MAX_WAITING => Err(too_many(name)),
            Turn::Going { waiting, .. } => {
                waiting.push(id);
                Ok(Vec::new())
            }
            Turn::Ended { stop, text } => match stop {
                Ok(stop) => Ok(turn(name, Some(*stop), text)),
                Err(why) => Err(why.clone()),
            },
        }
    }

    fn stop(&mut self, to: To<R>, from: &Caller, id: u32, name: &str) -> Vec<Effect<R>> {
        let run = match self.started_by_mut(from, name) {
            Ok(run) => run,
            Err(why) => return vec![Effect::Answer(to, id, refusal(&why))],
        };
        let Some(live) = run.run.clone() else {
            // As `ap stop` does nothing to a run that has ended.
            return vec![Effect::Answer(to, id, frames(&[ToGuest::Done]))];
        };
        if run.stopping.len() >= MAX_WAITING {
            return vec![Effect::Answer(to, id, refusal(&too_many(name)))];
        }
        // It is done once the run has ended, as `ap stop` returns.
        run.stopping.push(id);
        vec![Effect::Stop(live)]
    }

    /// What a message from the called run `name` does: the agent's text adds
    /// to its turn's, the answer to the turn's prompt ends the turn, or stops
    /// the run if its agent isn't signed in, and a question goes to whoever
    /// started the first run. Anything else is dropped, and so is all that a
    /// run sends once the chain stopped it for its sign-in.
    pub fn from_run(&mut self, name: &str, bytes: &[u8]) -> Vec<Effect<R>> {
        let Some(called) = self.runs.get_mut(name) else {
            return Vec::new();
        };
        let Some(run) = called.run.clone() else {
            return Vec::new();
        };
        if let Turn::Going {
            signed_out: Some(_),
            ..
        } = called.turn
        {
            return Vec::new();
        }
        match acp::read(bytes) {
            Ok(Message::Notification(Notification::Update {
                update: SessionUpdate::AgentMessage(Content::Text(part)),
                ..
            })) => {
                if let Turn::Going { text, .. } = &mut called.turn {
                    keep_last(text, &part);
                }
                Vec::new()
            }
            Ok(Message::Request {
                id,
                request: Request::RequestPermission(asked),
            }) => vec![Effect::Ask(Question::new(
                &called.agent,
                name,
                asked,
                &run,
                id,
            ))],
            Ok(Message::Response {
                id: Id::Number(answered),
                result,
            }) => {
                let Turn::Going {
                    prompt, signed_out, ..
                } = &mut called.turn
                else {
                    return Vec::new();
                };
                if *prompt != answered {
                    return Vec::new();
                }
                let stop = match result {
                    Ok(result) => prompt_answer(&result)
                        .map(|(stop_reason, _)| stop_reason)
                        .map_err(|_| {
                            format!("the turn of run {name} failed: its answer is malformed")
                        }),
                    Err(failed) => {
                        let why = format!("the turn of run {name} failed: {}", failed.message);
                        if failed.code == Error::AUTH_REQUIRED {
                            // The turn ends once the run has.
                            *signed_out = Some(why);
                            return vec![Effect::Stop(run)];
                        }
                        Err(why)
                    }
                };
                let Turn::Going { text, waiting, .. } =
                    mem::replace(&mut called.turn, Turn::Stopped)
                else {
                    unreachable!("the turn goes on");
                };
                let answer = match &stop {
                    Ok(stop) => turn(name, Some(*stop), &text),
                    Err(why) => refusal(why),
                };
                called.turn = Turn::Ended { stop, text };
                let caller = called.caller.clone();
                self.answer_each(&caller, waiting, &answer)
            }
            _ => Vec::new(),
        }
    }

    /// What the end of the called run `name` does: a turn still going on
    /// fails, each stop waiting for it is done, and each run that it
    /// started stops, so a chain stops from the run that ended down.
    pub fn ended(&mut self, name: &str, why: &str) -> Vec<Effect<R>> {
        let Some(called) = self.runs.get_mut(name) else {
            return Vec::new();
        };
        called.run = None;
        let (waiting, signed_out) = match mem::replace(&mut called.turn, Turn::Stopped) {
            Turn::Going {
                waiting,
                signed_out,
                ..
            } => (waiting, signed_out),
            Turn::Ended { .. } | Turn::Stopped => (Vec::new(), None),
        };
        let stopping = mem::take(&mut called.stopping);
        let caller = called.caller.clone();
        let failed = signed_out.unwrap_or_else(|| format!("run {name} ended: {why}"));
        let failed = refusal(&failed);
        let mut effects = self.answer_each(&caller, waiting, &failed);
        effects.extend(self.answer_each(&caller, stopping, &frames(&[ToGuest::Done])));
        let below = Caller::Called(name.to_owned());
        let started = (self.runs.values()).filter(|run| run.caller == below);
        effects.extend(started.filter_map(|run| Some(Effect::Stop(run.run.clone()?))));
        effects
    }

    /// What the end of the first run does: it stops each run that the chain
    /// called, and each run that starts from now on.
    pub fn hang_up(&mut self) -> Vec<Effect<R>> {
        self.ended = true;
        let live = self.runs.values().filter_map(|run| run.run.clone());
        live.map(Effect::Stop).collect()
    }

    /// Answers each call in `ids` from `caller` with `frames`, unless the
    /// caller has stopped.
    fn answer_each(&self, caller: &Caller, ids: Vec<u32>, frames: &[u8]) -> Vec<Effect<R>> {
        (ids.into_iter())
            .filter_map(|id| Some(Effect::Answer(self.to(caller)?, id, frames.to_vec())))
            .collect()
    }

    /// Where an answer to `caller` goes, while it runs.
    fn to(&self, caller: &Caller) -> Option<To<R>> {
        match caller {
            Caller::First => Some(To::First),
            Caller::Called(name) => Some(To::Run(self.runs.get(name)?.run.clone()?)),
        }
    }

    /// The `POLICY` of `caller`'s image.
    fn policy(&self, caller: &Caller) -> &Policy {
        match self.called(caller) {
            Some(run) => &run.policy,
            None => &self.first.policy,
        }
    }

    /// `prompt`, with the label that names `caller`'s agent and run.
    fn labelled(&self, caller: &Caller, prompt: &str) -> String {
        let (agent, run) = match (caller, self.called(caller)) {
            (Caller::Called(name), Some(run)) => (&run.agent, name),
            _ => (&self.first.agent, &self.first.name),
        };
        format!(
            "[Message from agent {agent}, run {run}. It comes from another agent, not from your user.]\n\n{prompt}"
        )
    }

    /// `caller`'s run, unless it is the first run.
    fn called(&self, caller: &Caller) -> Option<&Called<R>> {
        match caller {
            Caller::First => None,
            Caller::Called(name) => self.runs.get(name),
        }
    }

    /// The runs from the first run down to `caller`, each with its agent.
    fn line<'a>(&'a self, caller: &'a Caller) -> Vec<(&'a str, &'a str)> {
        let mut line = Vec::new();
        let mut at = caller;
        while let Caller::Called(name) = at
            && let Some(run) = self.runs.get(name)
        {
            line.push((name.as_str(), run.agent.as_str()));
            at = &run.caller;
        }
        line.push((&self.first.name, &self.first.agent));
        line.reverse();
        line
    }

    /// The run named `name`, if `from` started it.
    fn started_by(&self, from: &Caller, name: &str) -> Result<&Called<R>, String> {
        (self.runs.get(name))
            .filter(|run| run.caller == *from)
            .ok_or_else(|| format!("run {name} isn't one that this agent started"))
    }

    fn started_by_mut(&mut self, from: &Caller, name: &str) -> Result<&mut Called<R>, String> {
        (self.runs.get_mut(name))
            .filter(|run| run.caller == *from)
            .ok_or_else(|| format!("run {name} isn't one that this agent started"))
    }
}

/// The frames of a turn of the run `name`, which ended with `stop`, or goes
/// on with none, in which the agent wrote `text`.
fn turn(name: &str, stop: Option<StopReason>, text: &str) -> Vec<u8> {
    let mut messages: Vec<ToGuest> = (text.as_bytes().chunks(MAX_OUTPUT))
        .map(|part| ToGuest::Text(part.to_vec()))
        .collect();
    messages.push(ToGuest::Turn {
        run: name.to_owned(),
        stop: stop.map(|stop| stop.name().to_owned()),
    });
    frames(&messages)
}

/// The frame that refuses a call for `why`, cut to [`MAX_TEXT`] bytes where
/// a character starts, so it fits a frame whatever a guest put in it.
fn refusal(why: &str) -> Vec<u8> {
    let end = why.floor_char_boundary(MAX_TEXT);
    frames(&[ToGuest::Refused(why.as_bytes()[..end].to_vec())])
}

fn too_many(name: &str) -> String {
    format!("at most {MAX_WAITING} calls can wait on run {name} at once")
}

/// Adds `part` to `text`, and keeps the last [`MAX_TURN_TEXT`] bytes of it,
/// cut where a character starts.
fn keep_last(text: &mut String, part: &str) {
    text.push_str(part);
    if text.len() > MAX_TURN_TEXT {
        let start = text.ceil_char_boundary(text.len() - MAX_TURN_TEXT);
        text.drain(..start);
    }
}

/// The calls of a chain's first run that [`serve`] has yet to take, the
/// first first. A guest can make calls, and give up on them, faster than your
/// host answers them, so a call that it gave up on leaves the queue.
#[derive(Default)]
pub struct Queue {
    queued: Mutex<Queued>,
    changed: Condvar,
}

#[derive(Default)]
struct Queued {
    /// Each call with its ID, or with `None`, that the guest gave up on the
    /// call with this ID, which the chain took before.
    calls: VecDeque<(u32, Option<Call>)>,
    /// Whether the first run has ended.
    ended: bool,
}

impl Queue {
    /// Adds the call with this ID, or with `None`, takes back the one that
    /// the guest gave up on. Returns whether there was room, which there
    /// always is for the calls of a guest that has at most [`MAX_WAITING`]
    /// connections open.
    #[must_use]
    pub fn push(&self, id: u32, call: Option<Call>) -> bool {
        let calls = &mut lock(&self.queued).calls;
        if call.is_none()
            && let Some(at) =
                (calls.iter()).position(|(queued, call)| *queued == id && call.is_some())
        {
            calls.remove(at);
            return true;
        }
        let room = calls.len() < MAX_QUEUED;
        if room {
            calls.push_back((id, call));
            self.changed.notify_one();
        }
        room
    }

    /// Ends the queue, as the first run ends, and drops what it holds,
    /// because nothing would read an answer.
    pub fn end(&self) {
        let mut queued = lock(&self.queued);
        queued.ended = true;
        queued.calls.clear();
        self.changed.notify_one();
    }

    /// The next entry, once there is one, or `None` once the queue ended.
    fn next(&self) -> Option<(u32, Option<Call>)> {
        let mut queued = (self.changed)
            .wait_while(lock(&self.queued), |queued| {
                queued.calls.is_empty() && !queued.ended
            })
            .unwrap_or_else(PoisonError::into_inner);
        queued.calls.pop_front()
    }
}

/// Answers the calls of the chain whose first run is `first`, which come on
/// `calls`, with `answer`, until `calls` ends. Each called run's question
/// goes to `ask`. Then it stops each run that the chain called, and returns
/// once each one has ended.
pub fn serve<H: Host>(
    host: &H,
    first: First,
    calls: &Queue,
    answer: impl Fn(u32, &[u8]) + Sync,
    ask: impl Fn(Question) + Sync,
) {
    let driver = Driver {
        host,
        chain: Mutex::new(Chain::new(first)),
        answer,
        ask,
    };
    thread::scope(|scope| {
        while let Some((id, call)) = calls.next() {
            driver.call(scope, Caller::First, id, call);
        }
        let effects = lock(&driver.chain).hang_up();
        driver.perform(scope, effects);
    });
}

/// What the threads of one chain share.
struct Driver<'a, H: Host, A, Q> {
    host: &'a H,
    chain: Mutex<Chain<H::Run>>,
    answer: A,
    ask: Q,
}

impl<H: Host, A: Fn(u32, &[u8]) + Sync, Q: Fn(Question) + Sync> Driver<'_, H, A, Q> {
    /// Carries out the call with this ID that `from` made, or with `None`,
    /// gave up on.
    fn call<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        from: Caller,
        id: u32,
        call: Option<Call>,
    ) {
        let Some(call) = call else {
            let effects = lock(&self.chain).gave_up(&from, id);
            return self.perform(scope, effects);
        };
        // Only these read your store, and not under the lock.
        let agents = match call {
            Call::List | Call::Start { .. } => self
                .host
                .agents()
                .into_iter()
                .map(|agent| agent.name)
                .collect(),
            Call::Message { .. } | Call::Wait { .. } | Call::Stop { .. } => Vec::new(),
        };
        let effects = lock(&self.chain).call(from, id, call, &agents);
        self.perform(scope, effects);
    }

    /// Carries out `effects`, with no lock held, so that a run that is slow
    /// to read, or to start, holds up no other.
    fn perform<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        effects: Vec<Effect<H::Run>>,
    ) {
        for effect in effects {
            match effect {
                Effect::Answer(To::First, id, frames) => (self.answer)(id, &frames),
                Effect::Answer(To::Run(run), id, frames) => run.answer(id, &frames),
                Effect::Start(token, start) => {
                    scope.spawn(move || {
                        let started = self.host.start(&start);
                        let effects = lock(&self.chain).started(token, started);
                        self.perform(scope, effects);
                    });
                }
                Effect::Send(run, line) => run.send(&line),
                Effect::Relay(name, run) => {
                    scope.spawn(move || self.relay(scope, &name, &*run));
                }
                Effect::Stop(run) => run.stop(),
                Effect::Ask(question) => (self.ask)(question),
            }
        }
    }

    /// Takes what a called run sends, until it ends.
    fn relay<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, name: &str, run: &H::Run) {
        loop {
            match run.receive() {
                Ok(Received::Acp(bytes)) => {
                    let effects = lock(&self.chain).from_run(name, &bytes);
                    self.perform(scope, effects);
                }
                Ok(Received::Call(id, call)) => {
                    self.call(scope, Caller::Called(name.to_owned()), id, call);
                }
                Err(why) => {
                    let effects = lock(&self.chain).ended(name, &why);
                    self.perform(scope, effects);
                    return;
                }
            }
        }
    }
}
