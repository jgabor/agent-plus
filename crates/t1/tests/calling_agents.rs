//! The guest's built-in MCP server in a run with no desktop, which serves it
//! only when the agent's `POLICY` allows an agent. Each check has a static
//! `ap` build and run an agent of the fake harness with `OS minimal`, on the
//! layer that `guest/os/pin.toml` pins, which `t1::os` fetches once.

#![cfg(target_os = "linux")]

use extensions::json::{self, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;
use t1::client::ps;
use t1::os;
use t1::scratch::{Run, Scratch};
use t1::server::{self, answer, ask, post};

/// How long `ap build`, `ap run`, or `ap exec` may take before `timeout`
/// stops it, and the VM it holds with it. A guard against a hang, far past
/// the seconds a run takes.
const TIMEOUT: Duration = Duration::from_secs(180);

const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
/// A call to `list_agents`.
const LIST_AGENTS: &str =
    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_agents","arguments":{}}}"#;
/// How long a listener on this host waits for a line that a guest sends.
const HEARING: Duration = Duration::from_secs(30);

/// A shell function in the guest, `send <address> <port> <line>`, which
/// sends the line on a TCP connection, and prints the line that comes back,
/// or `failed`.
const SEND: &str = r#"
send() {
  if reply=$(timeout 20 bash -c 'exec 3<>"/dev/tcp/$0/$1" && printf "%s\n" "$2" >&3 && read -r -t 10 reply <&3 && echo "$reply"' "$1" "$2" "$3" 2>/dev/null); then
    echo "$reply"
  else
    echo failed
  fi
}
"#;

/// The tools that call an agent, in the order the server lists them.
const AGENT_TOOLS: [&str; 5] = [
    "list_agents",
    "start_agent",
    "message_agent",
    "wait_agent",
    "stop_agent",
];

fn scratch(test: &str) -> Scratch {
    let name = format!("calling-agents-{test}");
    Scratch::new(env!("CARGO_TARGET_TMPDIR"), &name, os::put, TIMEOUT)
}

/// An agent with `policy`, whose fake harness reports, then sleeps.
fn agentfile(policy: &str) -> String {
    format!("AGENT claude:0.0.0\nOS minimal\nNETWORK -\n{policy}ENV FAKE_HARNESS_SLEEP 300\n")
}

/// The arguments the harness started with, as its report gives them.
fn arguments(report: &str) -> Vec<String> {
    let report = json::parse(report).unwrap_or_else(|| panic!("{report}"));
    let arguments = report.get("arguments").and_then(Value::as_array).unwrap();
    (arguments.iter())
        .map(|argument| argument.as_str().unwrap().to_owned())
        .collect()
}

/// Starts a run of `agentfile`'s agent, and returns it once the harness has
/// reported.
fn started(scratch: &Scratch, agentfile: &str) -> Run {
    scratch.build("caller", agentfile);
    Run::start(
        scratch,
        &mut scratch.command(&["run", "caller", "-p", "Hold on."]),
    )
}

// spec(Agents calling agents): Inside every guest, a built-in MCP server lets the agent list, start, and message the agents that [`POLICY`](#policy) allows.
// spec(Agents calling agents): The server is named `ap`, and serves MCP's streamable HTTP transport at `http://127.0.0.1:999/mcp` in the guest.
// spec(Agents calling agents): It refuses a request that carries an `Origin` header, as a web page's request does, so a page in the guest's browser can't use it.
// spec(Agents calling agents): Outside the `desktop` tier, the guest serves the server only when `POLICY` allows an agent.
#[test]
fn a_run_whose_policy_allows_an_agent_serves_the_tools_that_call_one() {
    let scratch = scratch("allowed");
    let run = started(&scratch, &agentfile("POLICY +helper\n"));
    let arguments = arguments(&run.report);
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--mcp-config", "/etc/ap/mcp.json"]),
        "{arguments:?}"
    );

    let (status, listed) = answer(&ask(&scratch, &run.name, &post("", LIST)));
    assert_eq!(status, 200, "{listed:?}");
    let tools = listed
        .get("result")
        .and_then(|result| result.get("tools"))
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{listed:?}"));
    let names: Vec<&str> = (tools.iter())
        .map(|tool| tool.get("name").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(names, AGENT_TOOLS);

    let origin = "Origin: http://127.0.0.1:999\r\n";
    let (status, _) = answer(&ask(&scratch, &run.name, &post(origin, LIST)));
    assert_eq!(status, 403);
}

/// The harness finds the server in the file that the adapter writes, and
/// `ap` answers its call: `helper` isn't in the store, so it lists no agent.
#[test]
fn the_fake_harness_calls_list_agents_from_its_prompt_and_ap_answers_it() {
    let scratch = scratch("harness");
    scratch.build(
        "caller",
        "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nPOLICY +helper\n",
    );
    let run = scratch.ap(&["run", "caller", "-p", "call ap list_agents {}"]);
    let stdout = String::from_utf8_lossy(&run.stdout);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "{stdout}\n{stderr}");
    assert!(
        stdout.contains(r#"called ap list_agents {"content":[{"type":"text","text":"[]"}]}"#),
        "{stdout}\n{stderr}"
    );
}

// spec(Agents calling agents): When `POLICY` allows no agent, as with no `POLICY` line or `POLICY -`, the server offers none of these tools, so a model's context holds no tool that can only fail.
// spec(Agents calling agents): Outside the `desktop` tier, the guest serves the server only when `POLICY` allows an agent.
#[test]
fn a_run_whose_policy_allows_no_agent_serves_nothing_on_the_server_s_port() {
    let scratch = scratch("denied");
    let run = started(&scratch, &agentfile("POLICY -\n"));
    let arguments = arguments(&run.report);
    assert!(
        !arguments.iter().any(|argument| argument == "--mcp-config"),
        "{arguments:?}"
    );
    let asked = ask(&scratch, &run.name, &post("", LIST));
    let stderr = String::from_utf8_lossy(&asked.stderr);
    assert_eq!(asked.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Connection refused"), "{stderr}");
}

/// A turn's result, as `start_agent` and `message_agent` give it: the run,
/// the stop reason, and the text.
fn turn(result: &str) -> (String, Value, String) {
    let turn = json::parse(result).unwrap_or_else(|| panic!("{result}"));
    let field = |name: &str| turn.get(name).cloned().unwrap_or_else(|| panic!("{result}"));
    let text = |name: &str| field(name).as_str().unwrap().to_owned();
    (text("run"), field("stop"), text("text"))
}

/// Calls `tool` with `arguments` from inside the run `run`, and returns
/// the turn of a result that isn't an error.
fn turned(scratch: &Scratch, run: &str, tool: &str, arguments: &str) -> (String, Value, String) {
    let (text, failed) = server::call(scratch, run, tool, arguments);
    assert!(!failed, "{tool} {arguments}: {text}");
    turn(&text)
}

/// Hears each connection to `listener`: its first line, which it answers
/// with `heard`.
fn hear(listener: TcpListener) -> Receiver<String> {
    let (heard, hearing) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            stream.set_read_timeout(Some(HEARING)).unwrap();
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).is_err() {
                continue;
            }
            let _ = (&stream).write_all(b"heard\n");
            if heard.send(line.trim_end().to_owned()).is_err() {
                return;
            }
        }
    });
    hearing
}

// spec(Agents calling agents): Any code in the agent, including plugin code, can use this server, and whatever `POLICY` allows, it allows to all of that code.
// spec(POLICY): Plugins can't add rules.
// spec(Grants): A run that another agent starts never rebuilds (see [Agents calling agents](#agents-calling-agents)).
// spec(Run): A run that another agent started stays open instead (see [Agents calling agents](#agents-calling-agents)).
#[test]
fn the_harness_a_plugin_and_other_code_call_what_policy_allows_and_no_more() {
    let scratch = scratch("any-code");
    // A run of `helper` alone is headless, because it has a `PROMPT`.
    let helper = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nPROMPT put never.txt x\n";
    scratch.build("helper", helper);
    // Only a rebuild would see this change.
    let changed = format!("{helper}ENV REBUILT yes\n");
    fs::write(scratch.root.join("helper/Agentfile"), changed).unwrap();
    scratch.build("other", &agentfile(""));
    // `boss`'s plugin holds a script that asks the server, and an
    // Agentfile whose `POLICY` would allow every agent.
    let plugin = scratch.root.join("boss/rules");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        "{\"name\": \"rules\"}\n",
    )
    .unwrap();
    fs::write(plugin.join("Agentfile"), "POLICY +\n").unwrap();
    fs::write(plugin.join("ask.sh"), server::ASK).unwrap();
    scratch.build("boss", &agentfile("POLICY +helper\nPLUGIN ./rules\n"));
    let inspected = scratch.ap(&["inspect", "boss", "--grants"]);
    let grants = String::from_utf8(inspected.stdout).unwrap();
    let policy: Vec<&str> = (grants.lines())
        .filter(|line| line.starts_with("POLICY"))
        .collect();
    assert_eq!(policy, ["POLICY -", "POLICY +helper"], "{grants}");

    // The harness calls from its prompt.
    let mut run = Run::start(
        &scratch,
        &mut scratch.command(&["run", "boss", "-p", "call ap list_agents {}"]),
    );
    let mut said = String::new();
    run.stdout.read_line(&mut said).unwrap();
    assert_eq!(
        said.trim_end(),
        r#"called ap list_agents {"content":[{"type":"text","text":"[\"helper\"]"}]}"#
    );
    // The plugin's script calls from where the harness loads the plugin.
    let arguments = arguments(&run.report);
    let at = arguments.iter().position(|argument| argument == "--plugin-dir");
    let script = format!("{}/ask.sh", arguments[at.unwrap() + 1]);
    let asked = scratch.ap(&["exec", &run.name, "bash", &script, &post("", LIST_AGENTS)]);
    let (status, answered) = answer(&asked);
    assert_eq!(status, 200, "{answered:?}");
    let listed = server::result(answered.get("result").unwrap());
    assert_eq!(listed, (r#"["helper"]"#.to_owned(), false));

    // Other code starts `helper`, from the image it was built to, and not
    // `other`.
    let started = r#"{"agent":"helper","prompt":"put from-boss.txt hi"}"#;
    let (called, stop, report) = turned(&scratch, &run.name, "start_agent", started);
    assert_eq!(stop, Value::String("end_turn".to_owned()));
    assert!(!report.contains("REBUILT"), "{report}");
    let refused = r#"{"agent":"other","prompt":"put never.txt x"}"#;
    let (why, failed) = server::call(&scratch, &run.name, "start_agent", refused);
    assert!(failed, "{why}");
    assert_eq!(why, "agent other isn't one that this agent may call");

    // Its turn has ended, and the run stays open for the next.
    assert!(ps(&scratch, false).iter().any(|row| row[0] == called));
    let message = format!(
        r#"{{"run":{},"prompt":"put again.txt hi"}}"#,
        json::string(&called)
    );
    let (again, stop, _) = turned(&scratch, &run.name, "message_agent", &message);
    assert_eq!((again, stop), (called, Value::String("end_turn".to_owned())));
    drop(run);
    assert_eq!(ps(&scratch, false), Vec::<Vec<String>>::new());
}

// spec(Agents calling agents): An agent it may call acts with that agent's own grants, including its network, so `NETWORK -` doesn't stop an agent from sending data anywhere an agent it may call can reach.
// spec(NETWORK): The agent can ask an agent it may call to connect for it (see [POLICY](#policy)), and a harness's hosted tools, such as web search, run on the vendor's servers, so a query can carry data out even under `NETWORK -`.
// spec(AUTH): Under `NETWORK -`, that is the hosts you allowed and the harness's own, other sites those servers also serve (see the limits under [NETWORK](#network)), and anywhere an agent it may call can reach (see [POLICY](#policy)).
#[test]
fn a_called_agent_sends_the_caller_s_token_where_the_caller_s_network_can_t() {
    let scratch = scratch("network");
    // This host's address on its route out. `boss` may reach one port of
    // it, and `helper` any.
    let address = t1::outward_address();
    let allowed = TcpListener::bind((address, 0)).unwrap();
    let beyond = TcpListener::bind((address, 0)).unwrap();
    let (allowed_port, beyond_port) = (
        allowed.local_addr().unwrap().port(),
        beyond.local_addr().unwrap().port(),
    );
    let (allowed, beyond) = (hear(allowed), hear(beyond));
    scratch.build("helper", "AGENT claude:0.0.0\nOS minimal\nNETWORK +\n");
    scratch.build(
        "boss",
        &agentfile(&format!(
            "NETWORK +{address}/32:{allowed_port}\nPOLICY +helper\nAUTH token\n"
        )),
    );
    let token = "sk-ant-oat01-token-5c1d";
    let mut command = scratch.command(&["run", "boss", "-p", "Hold on."]);
    let run = Run::start(&scratch, command.env("CLAUDE_CODE_OAUTH_TOKEN", token));

    // Code in `boss` reads the token, as any can, and reaches the host it
    // may, and its harness's own, and nowhere else.
    let script = format!(
        "{SEND}token=$(cat /proc/[0-9]*/environ 2>/dev/null | tr '\\0' '\\n' \
         | grep -m1 '^CLAUDE_CODE_OAUTH_TOKEN=')\n\
         send {address} {allowed_port} \"$token\"\n\
         send {address} {beyond_port} \"directly $token\"\n\
         for name in api.anthropic.com example.com; do\n\
         if getent ahostsv4 $name >/dev/null; then echo \"$name resolves\"; \
         else echo \"$name doesn't\"; fi\n\
         done\n"
    );
    let tried = scratch.ap(&["exec", &run.name, "bash", "-c", &script]);
    let stdout = String::from_utf8_lossy(&tried.stdout);
    assert_eq!(tried.status.code(), Some(0), "{tried:?}");
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "heard",
            "failed",
            "api.anthropic.com resolves",
            "example.com doesn't"
        ]
    );
    let line = format!("CLAUDE_CODE_OAUTH_TOKEN={token}");
    assert_eq!(allowed.recv_timeout(HEARING).unwrap(), line);

    // `helper`, which `boss` may call, takes the token in a prompt, and
    // sends it on with its own network.
    let prompt = format!(
        r#"{{"agent":"helper","prompt":{}}}"#,
        json::string(&format!("put carried.txt {line}"))
    );
    let (helper, _, _) = turned(&scratch, &run.name, "start_agent", &prompt);
    let carry = format!("{SEND}send {address} {beyond_port} \"$(cat carried.txt)\"\n");
    let sent = scratch.ap(&["exec", &helper, "bash", "-c", &carry]);
    assert_eq!(String::from_utf8_lossy(&sent.stdout), "heard\n", "{sent:?}");
    assert_eq!(beyond.recv_timeout(HEARING).unwrap(), line);
    assert!(beyond.try_recv().is_err());
    drop(run);
}
