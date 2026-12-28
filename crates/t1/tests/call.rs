//! Agents calling agents, from SPEC.md's `Agents calling agents` and
//! `POLICY`, on the fake harness, with the static `ap` in a scratch home.
//! The fake client, in place of an editor, starts `ap acp boss`, and each
//! session it opens is the first run of a chain. A turn of that run calls
//! the built-in server's tools from its prompt, as a model would. The check
//! also calls them from inside a run with `ap exec`, as any code in the
//! agent can, which is how a called run calls, and how two calls go on at
//! once.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::symlink;
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant};

use agentfile::{print_argument, printable};
use extensions::json::{self, Layout, Value};
use t1::client::{Client, LINE_WAIT, at, editor, ended, ps, runs_of};
use t1::os;
use t1::report::{array, seen, string};
use t1::scratch::Scratch;
use t1::server::{self, answered, refused, start, start_agent, turn};

/// How long each `ap` that the check runs may take, `ap acp` too, which
/// runs for the whole check: a guard against a hang, far past the slowest
/// run seen.
const TIMEOUT: Duration = Duration::from_secs(600);
/// The values of `$GREETING` and `$TOKEN` in the environment of `ap acp`,
/// and so of the `ap` process of each first run that it starts.
const GREETING: &str = "hello from the first run's ap";
const TOKEN: &str = "a token from the first run's ap";

fn scratch(test: &str) -> Scratch {
    let name = format!("call-{test}");
    Scratch::new(env!("CARGO_TARGET_TMPDIR"), &name, os::put, TIMEOUT)
}

/// An agent of the fake harness that reaches nothing, with `more` after.
fn agentfile(more: &str) -> String {
    format!("AGENT claude:0.0.0\nOS minimal\nNETWORK -\n{more}")
}

/// The fake client, as an editor that started `ap acp boss`, whose
/// environment holds `$GREETING` and `$TOKEN`.
fn editor_of_boss(scratch: &Scratch) -> Client {
    let mut acp = scratch.command(&["acp", "boss"]);
    acp.env("GREETING", GREETING).env("TOKEN", TOKEN);
    Client::start(&mut editor(&acp))
}

/// Opens a session of `boss`, the first run of a chain, and returns its ID,
/// which is the run's name.
fn first_run(scratch: &Scratch, client: &mut Client) -> String {
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    client.new_session("boss", &project)
}

/// What each tool call of a turn's `updates` said, as the fake harness
/// says it, `called ap <tool> <result>`: the tool, and the text of its
/// result. A result that is an error fails the turn instead.
fn called(updates: &[Value]) -> Vec<(String, String)> {
    let mut said = Vec::new();
    for update in updates {
        let update = update.get("params").and_then(|params| params.get("update"));
        let Some(update) = update else { continue };
        if at(update, &["sessionUpdate"]).as_deref() != Some("tool_call_update") {
            continue;
        }
        let contents = update.get("content").and_then(Value::as_array);
        for content in contents.unwrap_or_default() {
            let Some(text) = at(content, &["content", "text"]) else {
                continue;
            };
            for line in text.lines() {
                let Some(rest) = line.strip_prefix("called ap ") else {
                    continue;
                };
                let (tool, result) = rest.split_once(' ').unwrap();
                let result = json::parse(result).unwrap_or_else(|| panic!("{line}"));
                let (text, failed) = server::result(&result);
                assert!(!failed, "{line}");
                said.push((tool.to_owned(), text));
            }
        }
    }
    said
}

/// `{"run":"<run>"}`, or with a `prompt` too.
fn naming(run: &str, prompt: Option<&str>) -> String {
    match prompt {
        None => format!(r#"{{"run":{}}}"#, json::string(run)),
        Some(prompt) => format!(
            r#"{{"run":{},"prompt":{}}}"#,
            json::string(run),
            json::string(prompt)
        ),
    }
}

/// The label of a prompt from the run `run` of `agent`, and the blank line
/// after it.
fn label(agent: &str, run: &str) -> String {
    format!(
        "[Message from agent {agent}, run {run}. It comes from another agent, not from your user.]\n\n"
    )
}

// spec(Agents calling agents): | `list_agents` | none | Returns the names of the agents it may call, as a JSON array, sorted |
// spec(Agents calling agents): | `start_agent` | `agent` and `prompt` | Starts a run of the agent, with the prompt as its first turn, and returns when that turn ends |
// spec(Agents calling agents): | `message_agent` | `run` and `prompt` | Sends the prompt to a run that this agent started, and returns when that turn ends |
// spec(Agents calling agents): | `wait_agent` | `run` | Returns when the turn of a run that this agent started ends |
// spec(Agents calling agents): | `stop_agent` | `run` | Stops a run that this agent started, as `ap stop` does |
// spec(Agents calling agents): `list_agents` lists the agents that are in your store and that `POLICY` allows.
// spec(Agents calling agents): It leaves out the caller, and every agent in the chain that started it, so chains can't loop.
// spec(Agents calling agents): `start_agent` with any other name is an error that doesn't say whether that agent exists.
// spec(Agents calling agents): A called agent runs from its stored image, with its own approved grants.
// spec(Agents calling agents): A called run never rebuilds it.
// spec(Agents calling agents): A called run is a session.
// spec(Agents calling agents): It stays open after it answers, so the caller can message it again.
// spec(Agents calling agents): It also stops when that run ends, and a message to a stopped run is an error.
// spec(Agents calling agents): A called run is started by the `ap` process of the first run in the chain, so its `$NAME` values and secrets come from that process's environment.
// spec(Agents calling agents): So that the called agent doesn't treat a prompt from a calling agent as your instruction, `ap` labels it with a first line, `[Message from agent <agent>, run <run>. It comes from another agent, not from your user.]`, where `<agent>` and `<run>` name the caller, then a blank line, then the prompt.
// spec(Sessions): A session never sends the agent's `PROMPT`.
// spec(POLICY): `ap` decides each call from the `POLICY` you approved for the calling agent's image, never from anything the guest sends.
// spec(Variables): They expand at run time, from the host environment of the `ap` process that starts the run (see [Agents calling agents](#agents-calling-agents)).
// spec(Grants): A run that another agent starts never rebuilds (see [Agents calling agents](#agents-calling-agents)).
// spec(Run): A run that another agent started stays open instead (see [Agents calling agents](#agents-calling-agents)).
#[test]
fn a_turn_calls_another_agent_and_talks_with_the_run_it_started() {
    let scratch = scratch("talk");
    // `ghost` is in no store, and `boss` names itself.
    scratch.build(
        "boss",
        &agentfile("POLICY +helper\nPOLICY +boss\nPOLICY +ghost\n"),
    );
    let helper = agentfile(
        "ENV GREETING $GREETING\nSECRET TOKEN visible\nPROMPT put from-its-prompt.txt never\n",
    );
    scratch.build("helper", &helper);
    scratch.build("other", &agentfile(""));
    // An Agentfile changed since its build is built again only when you
    // build it, or run it by its path.
    let changed = format!("{helper}ENV REBUILT yes\n");
    fs::write(scratch.root.join("helper/Agentfile"), changed).unwrap();
    let mut client = editor_of_boss(&scratch);
    let boss = first_run(&scratch, &mut client);

    // The turn lists the agents that `boss` may call, then starts one, and
    // gets its first turn's text: the fake harness's report, which shows
    // the prompt it took.
    let updates = client.turn(concat!(
        "call ap list_agents {}\n",
        r#"call ap start_agent {"agent":"helper","prompt":"put from-boss.txt hello"}"#,
    ));
    let said = called(&updates);
    assert_eq!(
        said[0],
        ("list_agents".to_owned(), r#"["helper"]"#.to_owned())
    );
    assert_eq!(said[1].0, "start_agent");
    let (run, stop, report) = turn(&said[1].1);
    assert_eq!(stop.as_deref(), Some("end_turn"));
    assert_eq!(runs_of(&scratch, "helper"), std::slice::from_ref(&run));
    assert_eq!(
        string(&report, &["prompt"]),
        format!("{}put from-boss.txt hello", label("boss", &boss))
    );
    // From the `ap` process of `boss`'s run, with `helper`'s own grants,
    // and from the image that `helper` was built to.
    assert_eq!(seen(&report, "GREETING"), GREETING);
    assert_eq!(seen(&report, "TOKEN"), TOKEN);
    assert!(!report.contains("REBUILT"), "{report}");

    // The run stayed open: its file is still there for the next turn.
    let prompt = naming(&run, Some("put again.txt twice"));
    let updates = client.turn(&format!("call ap message_agent {prompt}"));
    let said = called(&updates);
    let (again, stop, report) = turn(&said[0].1);
    assert_eq!(
        (again.as_str(), stop.as_deref()),
        (run.as_str(), Some("end_turn"))
    );
    assert_eq!(
        string(&report, &["prompt"]),
        format!("{}put again.txt twice", label("boss", &boss))
    );
    let files = array(&report, &["files"]);
    assert!(
        files.iter().any(|file| file == "from-boss.txt"),
        "{files:?}"
    );
    assert!(
        !files.iter().any(|file| file == "from-its-prompt.txt"),
        "{files:?}"
    );

    // A turn that has ended is waited for at once, and gives its text.
    let updates = client.turn(&format!("call ap wait_agent {}", naming(&run, None)));
    assert_eq!(turn(&called(&updates)[0].1), (run.clone(), stop, report));

    // `_ap/runs` names the run that called each run.
    let (_, runs) = client.request("_ap/runs", "{}");
    let runs = runs.get("result").and_then(|result| result.get("runs"));
    let callers: Vec<(String, Option<String>)> = (runs.and_then(Value::as_array))
        .unwrap_or_else(|| panic!("{runs:?}"))
        .iter()
        .map(|row| (at(row, &["run"]).unwrap(), at(row, &["caller"])))
        .collect();
    assert!(callers.contains(&(boss.clone(), None)), "{callers:?}");
    assert!(
        callers.contains(&(run.clone(), Some(boss.clone()))),
        "{callers:?}"
    );

    // `boss`'s `POLICY` allows neither `other` nor `ghost`, which isn't in
    // the store, and `boss` can't call itself: each is the same error, but
    // for its name, and starts nothing.
    let refusal = |agent: &str| {
        let arguments = format!(r#"{{"agent":"{agent}","prompt":"put never.txt x"}}"#);
        refused(&scratch, &boss, "start_agent", &arguments).replace(agent, "<agent>")
    };
    let other = refusal("other");
    assert_eq!(other, "agent <agent> isn't one that this agent may call");
    assert_eq!(refusal("ghost"), other);
    assert_eq!(refusal("boss"), other);
    assert_eq!(runs_of(&scratch, "other"), Vec::<String>::new());
    assert_eq!(runs_of(&scratch, "boss"), std::slice::from_ref(&boss));

    // Stopped as `ap stop` stops a run, after which a message is an error,
    // and a stop does nothing.
    let updates = client.turn(&format!("call ap stop_agent {}", naming(&run, None)));
    let stopped = ("stop_agent".to_owned(), "The run stopped.".to_owned());
    assert_eq!(called(&updates), std::slice::from_ref(&stopped));
    assert_eq!(runs_of(&scratch, "helper"), Vec::<String>::new());
    assert_eq!(ended(&scratch, &run), ["exited", "143"]);
    let message = naming(&run, Some("put late.txt x"));
    let why = refused(&scratch, &boss, "message_agent", &message);
    assert_eq!(why, format!("run {run} has stopped"));
    let updates = client.turn(&format!("call ap stop_agent {}", naming(&run, None)));
    assert_eq!(called(&updates), [stopped]);

    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}

// spec(Agents calling agents): Only the run that started it can message or stop it.
// spec(Agents calling agents): It also stops when that run ends, and a message to a stopped run is an error.
// spec(Agents calling agents): `message_agent` to a run whose turn goes on is an error.
// spec(Agents calling agents): It leaves out the caller, and every agent in the chain that started it, so chains can't loop.
// spec(Agents calling agents): `start_agent` with any other name is an error that doesn't say whether that agent exists.
// spec(Agents calling agents): A called run is at most 3 calls below the first run of its chain, and a chain holds at most 8 called runs open at once.
// spec(Agents calling agents): A call past either limit is an error that names the limit.
// spec(POLICY): A called agent can call the agents its own `POLICY` allows, so a chain can reach further than this agent's own list.
#[test]
fn a_chain_reaches_as_far_as_each_policy_allows_and_no_further() {
    let scratch = scratch("chain");
    scratch.build("boss", &agentfile("POLICY +helper\n"));
    scratch.build(
        "helper",
        &agentfile("POLICY +boss\nPOLICY +helper\nPOLICY +deep\nENV FAKE_HARNESS_WAIT 300\n"),
    );
    scratch.build("deep", &agentfile("POLICY +helper\nPOLICY +last\n"));
    scratch.build("last", &agentfile("POLICY +extra\n"));
    scratch.build("extra", &agentfile(""));
    let mut client = editor_of_boss(&scratch);
    let boss = first_run(&scratch, &mut client);
    let neighbour = first_run(&scratch, &mut client);

    // Each run lists what its own `POLICY` allows, but for the agents in
    // its chain, and starts a run of one that `boss` couldn't.
    let helper = start(&scratch, &boss, "helper", "put a.txt b");
    let listed = answered(&scratch, &helper, "list_agents", "{}");
    assert_eq!(listed, r#"["deep"]"#);
    let looped = r#"{"agent":"boss","prompt":"put never.txt x"}"#;
    let why = refused(&scratch, &helper, "start_agent", looped);
    assert_eq!(why, "agent boss isn't one that this agent may call");
    let deep = start(&scratch, &helper, "deep", "put a.txt b");
    assert_eq!(
        answered(&scratch, &deep, "list_agents", "{}"),
        r#"["last"]"#
    );
    let last = start(&scratch, &deep, "last", "put a.txt b");
    assert_eq!(
        answered(&scratch, &last, "list_agents", "{}"),
        r#"["extra"]"#
    );
    let deeper = r#"{"agent":"extra","prompt":"put never.txt x"}"#;
    assert_eq!(
        refused(&scratch, &last, "start_agent", deeper),
        "can't start agent extra: a called run is at most 3 calls below the first run of its chain"
    );
    assert_eq!(runs_of(&scratch, "extra"), Vec::<String>::new());

    // Only the run that started a run can message or stop it.
    for (from, run) in [(&boss, &deep), (&neighbour, &helper)] {
        let why = format!("run {run} isn't one that this agent started");
        let message = naming(run, Some("put never.txt x"));
        assert_eq!(refused(&scratch, from, "message_agent", &message), why);
        assert_eq!(
            refused(&scratch, from, "wait_agent", &naming(run, None)),
            why
        );
        assert_eq!(
            refused(&scratch, from, "stop_agent", &naming(run, None)),
            why
        );
    }

    // While a turn goes on, the run takes no other prompt.
    let (busy, waited) = thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            let started = r#"{"agent":"helper","prompt":"await /tmp/go"}"#;
            answered(&scratch, &boss, "start_agent", started)
        });
        let busy = await_another_run(&scratch, "helper", std::slice::from_ref(&helper));
        let why = await_known(&scratch, &boss, &busy);
        assert_eq!(why, format!("the turn of run {busy} goes on"));
        give_up_on_waits(&scratch, &boss, &busy);
        // They were given up on, and didn't end with the turn.
        assert_eq!(await_known(&scratch, &boss, &busy), why);
        let touched = scratch.ap(&["exec", &busy, "touch", "/tmp/go"]);
        assert_eq!(touched.status.code(), Some(0), "{touched:?}");
        (busy, waiting.join().unwrap())
    });
    let (run, stop, _) = turn(&waited);
    assert_eq!(
        (run.as_str(), stop.as_deref()),
        (busy.as_str(), Some("end_turn"))
    );

    // `helper`, `deep`, `last`, and this one are 4 of the chain's 8.
    let mut open = Vec::new();
    for _ in 0..4 {
        open.push(start(&scratch, &boss, "helper", "put a.txt b"));
    }
    let ninth = r#"{"agent":"helper","prompt":"put never.txt x"}"#;
    assert_eq!(
        refused(&scratch, &boss, "start_agent", ninth),
        "can't start agent helper: a chain holds at most 8 called runs open at once"
    );
    // Another chain holds none of them.
    let other = start(&scratch, &neighbour, "helper", "put a.txt b");

    // Once the first run ends, each run below it stops, down the chain.
    let (_, closed) = client.request(
        "session/close",
        &format!(r#"{{"sessionId":{}}}"#, json::string(&boss)),
    );
    assert!(closed.get("result").is_some(), "{closed:?}");
    let mut left: Vec<String> = ps(&scratch, false)
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    left.sort();
    let mut expected = [neighbour.clone(), other];
    expected.sort();
    assert_eq!(left, expected);
    for run in [&helper, &deep, &last, &busy].into_iter().chain(&open) {
        assert_eq!(ended(&scratch, run), ["exited", "143"], "{run}");
    }

    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}

/// The body of a call of `tool` with `arguments`, a JSON object, in MCP's
/// `2026-07-28`, whose client gives up on it by closing its connection.
fn modern_call(tool: &str, arguments: &str) -> String {
    format!(
        concat!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":{},"#,
            r#""arguments":{},"_meta":{{"io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
            r#""io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
        ),
        json::string(tool),
        arguments
    )
}

/// Calls `wait_agent` from inside the run `from`, for the turn of the run
/// `run`, which goes on, on more connections than the server holds at once,
/// a half of them at a time, and closes each half once all of it is open.
/// The server frees a connection a little after its client closes it, and
/// closes one past its limit, maybe before the request is written. So each
/// call goes on a connection that the server holds already, and it has room
/// for the second half only once it freed most of the first.
fn give_up_on_waits(scratch: &Scratch, from: &str, run: &str) {
    const SCRIPT: &str = r#"
trap '' PIPE
hold() {
  until exec {fd}<>/dev/tcp/127.0.0.1/999 && printf %s "$1" >&"$fd" &&
    read -r line <&"$fd" && [[ "$line" == *" 202 "* ]]; do
    exec {fd}>&-
  done
  while [[ "$line" != $'\r' ]] && read -r line <&"$fd"; do :; done
}
for _ in 1 2; do
  open=()
  for _ in {1..12}; do
    hold "$2"
    printf %s "$1" >&"$fd" || exit
    open+=("$fd")
  done
  for fd in "${open[@]}"; do exec {fd}>&-; done
done
hold "$2"
echo answered
"#;
    let wait = server::post("", &modern_call("wait_agent", &naming(run, None)));
    let quiet = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let quiet = server::post_and_go_on("", quiet);
    let tried = scratch.ap(&["exec", from, "bash", "-c", SCRIPT, "bash", &wait, &quiet]);
    let stdout = String::from_utf8_lossy(&tried.stdout);
    assert_eq!(stdout, "answered\n", "{tried:?}");
}

// spec(Agents calling agents): When a client gives up on `start_agent`, the run that the call started stops, because its caller never got its name.
#[test]
fn a_run_whose_start_was_given_up_on_stops_while_its_turn_goes_on() {
    /// Sends its first argument to the server, and hangs up once told to.
    const SCRIPT: &str = r#"
exec 3<>/dev/tcp/127.0.0.1/999 && printf %s "$1" >&3
until [[ -e /tmp/give-up ]]; do sleep 0.1; done
"#;
    let scratch = scratch("give-up");
    scratch.build("boss", &agentfile("POLICY +helper\n"));
    scratch.build("helper", &agentfile(""));
    let mut client = editor_of_boss(&scratch);
    let boss = first_run(&scratch, &mut client);

    let started = r#"{"agent":"helper","prompt":"await /tmp/go"}"#;
    let request = server::post("", &modern_call("start_agent", started));
    let run = thread::scope(|scope| {
        let calling =
            scope.spawn(|| scratch.ap(&["exec", &boss, "bash", "-c", SCRIPT, "bash", &request]));
        let run = await_another_run(&scratch, "helper", &[]);
        let why = await_known(&scratch, &boss, &run);
        assert_eq!(why, format!("the turn of run {run} goes on"));
        let told = scratch.ap(&["exec", &boss, "touch", "/tmp/give-up"]);
        assert_eq!(told.status.code(), Some(0), "{told:?}");
        let called = calling.join().unwrap();
        assert_eq!(called.status.code(), Some(0), "{called:?}");
        run
    });
    // Nothing else stops it: a turn that ends leaves its run open.
    let deadline = Instant::now() + LINE_WAIT;
    while !runs_of(&scratch, "helper").is_empty() {
        assert!(Instant::now() < deadline, "run {run} goes on");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(ended(&scratch, &run), ["exited", "143"]);

    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}

// spec(AUTH): A headless run can't complete a login flow, so one that isn't signed in, including a called run, ends with the harness's error and status, except under OpenCode with no `MODEL` (see [MODEL under OpenCode](#model-under-opencode)).
#[test]
fn a_called_run_whose_agent_isn_t_signed_in_ends_with_the_harness_s_error() {
    let scratch = scratch("signed-out");
    scratch.build("boss", &agentfile("POLICY +helper\n"));
    scratch.build("helper", &agentfile("AUTH login\n"));
    let mut client = editor_of_boss(&scratch);
    let boss = first_run(&scratch, &mut client);

    let unsigned = r#"{"agent":"helper","prompt":"signed-in"}"#;
    let why = refused(&scratch, &boss, "start_agent", unsigned);
    // The harness's own error, as the fake says it the way Claude Code does.
    let run = (why.strip_prefix("the turn of run "))
        .and_then(|rest| rest.strip_suffix(" failed: Not logged in · Please run /login"))
        .unwrap_or_else(|| panic!("{why}"));
    // The run has ended by the time its caller has the error.
    assert_eq!(runs_of(&scratch, "helper"), Vec::<String>::new());
    assert_eq!(ended(&scratch, run)[0], "exited");
    assert_eq!(runs_of(&scratch, "boss"), [boss]);

    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}

/// Why `message_agent` from the run `from` to the run `run` is an error,
/// once `run` is one that `from` started. `ap ps` lists a run from just
/// before its start returns.
fn await_known(scratch: &Scratch, from: &str, run: &str) -> String {
    let unknown = format!("run {run} isn't one that this agent started");
    let message = naming(run, Some("put never.txt x"));
    let deadline = Instant::now() + LINE_WAIT;
    loop {
        let why = refused(scratch, from, "message_agent", &message);
        if why != unknown {
            return why;
        }
        assert!(Instant::now() < deadline, "{why}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
}

/// The name of the active run of `agent` that isn't one of `known`, once
/// `ap ps` lists it.
fn await_another_run(scratch: &Scratch, agent: &str, known: &[String]) -> String {
    let deadline = Instant::now() + LINE_WAIT;
    loop {
        let runs = runs_of(scratch, agent);
        if let Some(run) = runs.into_iter().find(|run| !known.contains(run)) {
            return run;
        }
        assert!(Instant::now() < deadline, "no new run of {agent}");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
}

/// The question that the client got about the session `session`, once it
/// got one, while `call` waits for the question's answer. The fake client
/// reads what `ap acp` sends only while it waits for an answer of its own,
/// so this asks for the runs until the question comes before their answer.
fn question(client: &mut Client, session: &str, call: &ScopedJoinHandle<'_, String>) -> Value {
    let deadline = Instant::now() + LINE_WAIT;
    loop {
        let (before, _) = client.request("_ap/runs", "{}");
        let asks = |message: &Value| {
            at(message, &["method"]).as_deref() == Some("session/request_permission")
        };
        if let Some(asked) = before.into_iter().find(asks) {
            let about = at(&asked, &["params", "sessionId"]);
            assert_eq!(about.as_deref(), Some(session), "{asked:?}");
            return asked;
        }
        assert!(!call.is_finished(), "the call ended, and no question came");
        assert!(Instant::now() < deadline, "no question came");
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        thread::sleep(Duration::from_millis(100));
    }
}

/// The run of `agent` that `question`'s title names, and what the title
/// says it asks after that.
fn asks(question: &Value, agent: &str) -> (String, String) {
    let title = at(question, &["params", "toolCall", "title"]);
    let title = title.unwrap_or_else(|| panic!("{question:?}"));
    let named = format!("ap: approve for agent {agent}, run ");
    let rest = title
        .strip_prefix(&named)
        .unwrap_or_else(|| panic!("{title}"));
    let (run, asked) = rest.split_once("? ").unwrap_or_else(|| panic!("{title}"));
    (run.to_owned(), asked.to_owned())
}

/// The options that `question` offers, as one line of JSON.
fn options(question: &Value) -> String {
    let options = question
        .get("params")
        .and_then(|params| params.get("options"));
    json::text(
        options.unwrap_or_else(|| panic!("{question:?}")),
        Layout::Compact,
    )
}

// spec(Agents calling agents): Approvals for a called run, such as a share that now resolves somewhere new or a request under `MODE ask`, go to you, never to the calling agent (see [Grants](#grants) and [MODE](#mode)).
// spec(Agents calling agents): When the chain's first run is a session, its client gets a called run's questions, in the first run's session, with a tool call of `ap`'s own whose title names the called agent and its run (see [Questions](#questions)).
// spec(Agents calling agents): One question is open at a time, and a called run's question that arrives while one is open is denied.
// spec(Grants): When it needs approval, `ap` asks you, on the terminal or control API client that started the first run, never the calling agent.
// spec(MODE): A run that another agent started sends its requests to whoever started the first run in the chain, never to the calling agent.
// spec(Agents calling agents): A called run's question names its agent and run as `ap: approve for agent <agent>, run <run>?`, and shows the run's own title after it, escaped as approval prompts are.
// spec(Agents calling agents): It gets the options that the run offers, and its choice goes back to the run.
#[test]
fn a_called_run_s_questions_go_to_the_first_run_s_client_and_never_to_the_caller() {
    let scratch = scratch("questions");
    scratch.build("boss", &agentfile("POLICY +helper\nPOLICY +sharing\n"));
    scratch.build("helper", &agentfile("MODE ask\n"));
    let context = scratch.root.join("sharing");
    fs::create_dir_all(context.join("data")).unwrap();
    scratch.build("sharing", &agentfile("SHARE data /data\n"));
    // Once `sharing` is built, `data` becomes a link to a directory outside
    // its build context, which you haven't approved.
    let elsewhere = scratch.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("seen.txt"), "from elsewhere\n").unwrap();
    fs::remove_dir(context.join("data")).unwrap();
    symlink(&elsewhere, context.join("data")).unwrap();
    let mut client = editor_of_boss(&scratch);
    let boss = first_run(&scratch, &mut client);

    thread::scope(|scope| {
        // `helper`'s harness asks before it takes a step, as `MODE ask`
        // has it ask. The question reaches the client of `boss`'s session,
        // in that session, with a tool call of `ap`'s own, and the options
        // that the harness offers. `boss` called, and gets no question.
        let first = scope.spawn(|| start_agent(&scratch, &boss, "helper", "ask may I?"));
        let asked = question(&mut client, &boss, &first);
        let (run, what) = asks(&asked, "helper");
        assert_eq!(what, "ask may I?");
        assert_eq!(runs_of(&scratch, "helper"), std::slice::from_ref(&run));
        let call = at(&asked, &["params", "toolCall", "toolCallId"]).unwrap();
        assert!(call.starts_with("ap-"), "{asked:?}");
        assert_eq!(
            options(&asked),
            r#"[{"optionId":"allow_once","name":"Allow","kind":"allow_once"},{"optionId":"reject_once","name":"Reject","kind":"reject_once"}]"#
        );

        // While it is open, another called run's question is denied, so
        // that run's turn goes on without an answer from you.
        let (second, stop, _) = turn(&start_agent(&scratch, &boss, "helper", "ask again?"));
        assert_eq!(stop.as_deref(), Some("end_turn"));
        assert_ne!(second, run);
        assert!(!first.is_finished());

        // The client's answer reaches the run that asked, and its turn ends.
        client.choose(&asked, "allow_once");
        let (called, stop, _) = turn(&first.join().unwrap());
        assert_eq!(
            (called.as_str(), stop.as_deref()),
            (run.as_str(), Some("end_turn"))
        );

        // `sharing`'s share now resolves somewhere new, so its run asks in
        // its first turn, before its VM starts, as a session's run does.
        let started = scope.spawn(|| start_agent(&scratch, &boss, "sharing", "put made.txt x"));
        let asked = question(&mut client, &boss, &started);
        let (run, what) = asks(&asked, "sharing");
        let agentfile = print_argument(context.join("Agentfile").to_str().unwrap());
        let grant = format!("PATH {}", print_argument(elsewhere.to_str().unwrap()));
        let grants =
            format!("{agentfile} asks for more than you approved:\n  {grant}\nApprove them?");
        assert_eq!(what, printable(&grants));
        assert_eq!(
            options(&asked),
            r#"[{"optionId":"yes","name":"Yes","kind":"allow_always"},{"optionId":"no","name":"No","kind":"reject_once"}]"#
        );
        assert_eq!(runs_of(&scratch, "sharing"), Vec::<String>::new());
        client.choose(&asked, "yes");
        let (called, stop, _) = turn(&started.join().unwrap());
        assert_eq!(
            (called.as_str(), stop.as_deref()),
            (run.as_str(), Some("end_turn"))
        );
        let seen = scratch.ap(&["exec", &run, "cat", "/data/seen.txt"]);
        assert_eq!(seen.stdout, b"from elsewhere\n", "{seen:?}");
    });

    client.hang_up();
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}
