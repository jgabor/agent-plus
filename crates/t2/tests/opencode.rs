//! Real OpenCode in a guest, with no credentials: a static `ap` builds an
//! agent from OpenCode's release, and runs it in a terminal and headless, as
//! you would. It answers a prompt from the fake upstream, as its model.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use extensions::json::{self, Value};

mod common;
use common::{
    Interactive, Scratch, UPSTREAM_LINES, forget_requests, listed, pin, plain_text, reaching,
    requests, start_upstream,
};

/// How long OpenCode may take to start or answer in a guest.
const WITHIN: Duration = Duration::from_secs(600);

/// What OpenCode 2.5.1 shows in the empty prompt of its first screen.
const FIRST_SCREEN: &str = "Ask anything";

/// What the fake model answers once a tool has run.
const ANSWER: &str = "done";

/// Builds the agent `opencode` from the pin, with `lines` after its `OS`.
fn build(scratch: &Scratch, lines: &str) {
    let pin = pin("opencode");
    let agentfile = format!("AGENT opencode:{}\nOS minimal\n{lines}", pin.version);
    scratch.build("opencode", &agentfile, &pin.lock);
}

/// Builds the agent `opencode`, with `lines`, whose home has a project's
/// `opencode.json`. That gives `provider` the fake upstream on `port` and a
/// model, `fake`, and names another of its models, `other`, for the project,
/// and for OpenCode's own agent `build`.
fn build_with_provider(scratch: &Scratch, port: u16, provider: &str, lines: &str) {
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    let config = format!(
        r#"{{"model":"{provider}/other","agents":{{"build":{{"model":"{provider}/other"}}}},"provider":{{"{provider}":{{"npm":"@ai-sdk/anthropic","models":{{"fake":{{}},"other":{{}}}},"options":{{"baseURL":"https://host.ap.internal:{port}/v1","apiKey":"unused"}}}}}}}}"#
    );
    fs::write(dir.join("opencode.json"), config).unwrap();
    build(
        scratch,
        &format!("ADD ./opencode.json ~/opencode.json\n{UPSTREAM_LINES}{lines}"),
    );
}

/// The model and the effort of each request in which OpenCode gave its model
/// `prompt` as a message, and its tools, as it does for a turn but not for a
/// session's title. Each of them holds `system` too.
fn turns(upstream: &Path, prompt: &str, system: &str) -> Vec<(String, Option<String>)> {
    let text = format!("\"text\":{}", json::string(prompt));
    (requests(upstream).iter())
        .filter(|request| request.contains(&text))
        .filter_map(|request| {
            let body = json::parse(request.split_once("\r\n\r\n")?.1)?;
            let tools = body.get("tools")?.as_array()?;
            if tools.is_empty() {
                return None;
            }
            assert!(request.contains(system), "{request}");
            let effort = (body.get("output_config")).and_then(|config| config.get("effort"));
            Some((
                body.get("model")?.as_str()?.to_owned(),
                effort.and_then(Value::as_str).map(str::to_owned),
            ))
        })
        .collect()
}

// spec(Run under OpenCode): OpenCode asks to trust no directory, so the OpenCode adapter marks none.
// spec(Run under OpenCode): **Starting OpenCode.** An interactive run starts `opencode --standalone`, and a headless run starts `opencode run --standalone`, with its standard input closed, so each run has a private OpenCode server, which ends with the run.
// spec(Run under OpenCode): The adapter prepares no first-launch state for OpenCode (see [PERSIST across harnesses](#persist-across-harnesses)).
#[test]
fn an_interactive_opencode_run_opens_at_its_first_screen_with_no_question() {
    let scratch = Scratch::new("opencode-screen");
    build(&scratch, "NETWORK -\n");
    let mut run = Interactive::start(scratch.run("opencode"));
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    let shown = plain_text(&run.shown()).to_lowercase();
    for question in ["trust", "log in", "sign in", "welcome"] {
        assert!(!shown.contains(question), "{question}: {shown}");
    }
    // The one that the run started, and the server that only it talks to.
    let script = r#"for process in /proc/[0-9]*; do
  case $(readlink "$process/exe") in
    /usr/local/bin/opencode) tr '\0' ' ' < "$process/cmdline"; echo ;;
  esac
done"#;
    let started = scratch.ap(&["exec", &name, "sh", "-c", script]);
    let lines = String::from_utf8_lossy(&started.stdout).into_owned();
    // `/proc` lists a process by its number as text, so in any order.
    let mut lines: Vec<&str> = lines.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "/usr/local/bin/opencode --standalone ",
            "/usr/local/bin/opencode serve --stdio --port 0 ",
        ],
        "{started:?}"
    );
}

// spec(Run under OpenCode): **Starting OpenCode.** An interactive run starts `opencode --standalone`, and a headless run starts `opencode run --standalone`, with its standard input closed, so each run has a private OpenCode server, which ends with the run.
// spec(EFFORT under OpenCode): Under OpenCode, `EFFORT` becomes the variant of the model that `MODEL` names, as `<provider>/<model>#<level>`.
// spec(MODEL under OpenCode): `MODEL` wins over the model that a project's `opencode.json` names, at its top level or for OpenCode's own agents `build` and `plan`.
// spec(SYSTEM across harnesses): | `opencode` | `~/.config/opencode/AGENTS.md` |
#[test]
fn an_opencode_run_gives_its_model_the_prompt_the_system_text_and_the_effort() {
    let scratch = Scratch::new("opencode-headless");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_with_provider(
        &scratch,
        port,
        "anthropic",
        "MODEL anthropic/claude-haiku-5-5\nEFFORT low\nSYSTEM \"Be careful.\"\n",
    );
    let turn = ("claude-haiku-5-5".to_owned(), Some("low".to_owned()));
    // OpenCode reads an open input to its end before it sends its prompt, so
    // this run would never end with one. The prompt would read as an option.
    let prompt = "-x say \"hi\" here";
    let run = scratch.ap_command(&["run", "opencode", "-p", prompt]);
    let ran = reaching(run, &upstream).output().unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    let out = String::from_utf8_lossy(&ran.stdout);
    assert!(out.contains(ANSWER), "{ran:?}");
    let taken = turns(&upstream, prompt, "Be careful.");
    assert!(!taken.is_empty(), "{:?}", requests(&upstream));
    assert!(taken.iter().all(|one| *one == turn), "{taken:?}");

    forget_requests(&upstream);
    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", prompt]);
    let mut run = Interactive::start(command);
    run.wait_until("the prompt to reach the model", WITHIN, |_| {
        !turns(&upstream, prompt, "Be careful.").is_empty()
    });
    assert_eq!(turns(&upstream, prompt, "Be careful.")[0], turn);
}

// spec(EFFORT under OpenCode): A variant that the model doesn't have is OpenCode's error, at run time.
// spec(EFFORT under OpenCode): An interactive OpenCode shows no error for it, and uses the model with no variant.
#[test]
fn a_variant_the_model_lacks_is_opencodes_error() {
    let scratch = Scratch::new("opencode-variant");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let model = "MODEL anthropic/claude-haiku-5-5#no-such-variant\n";
    build_with_provider(&scratch, port, "anthropic", model);
    let run = scratch.ap_command(&["run", "opencode", "-p", "hello there"]);
    let ran = reaching(run, &upstream).output().unwrap();
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    let error = String::from_utf8_lossy(&ran.stderr);
    assert!(error.contains("Variant unavailable"), "{ran:?}");
    assert!(error.contains("no-such-variant"), "{ran:?}");
    assert_eq!(requests(&upstream), [""; 0]);

    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", "hello there"]);
    let mut run = Interactive::start(command);
    run.wait_until("the prompt to reach the model", WITHIN, |_| {
        !turns(&upstream, "hello there", "").is_empty()
    });
    assert_eq!(
        turns(&upstream, "hello there", "")[0],
        ("claude-haiku-5-5".to_owned(), None)
    );
}

/// OpenCode 2.5.1 sends an interactive run's prompt while its plugins still
/// load, and a provider from a configuration loads after them. This one takes
/// ten seconds, so the prompt always comes first.
const SLOW_PLUGIN: &str = r#"export default {
  id: "slow",
  setup: () => new Promise((resolve) => setTimeout(resolve, 10000)),
}
"#;

// spec(MODEL under OpenCode): With a `MODEL` of any provider but `opencode` and `opencode-go`, the adapter turns OpenCode's free models off.
// spec(MODEL under OpenCode): An interactive OpenCode could otherwise send its first prompt to one of them, when the provider that `MODEL` names loads late.
#[test]
fn an_interactive_opencode_run_takes_its_prompt_first() {
    let scratch = Scratch::new("opencode-prompt");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("slow.js"), SLOW_PLUGIN).unwrap();
    build_with_provider(
        &scratch,
        port,
        "fake",
        "ADD ./slow.js ~/.opencode/plugins/slow.js\nMODEL fake/fake\n\
         PROMPT \"-x the built one\"\n",
    );
    for (given, prompt) in [
        (None, "-x the built one"),
        (Some("-x the given one"), "-x the given one"),
    ] {
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.arg("-i");
        if let Some(given) = given {
            command.args(["-p", given]);
        }
        let mut run = Interactive::start(command);
        run.wait_until("the prompt to reach the model", WITHIN, |_| {
            !turns(&upstream, prompt, "").is_empty()
        });
        assert_eq!(turns(&upstream, prompt, "")[0], ("fake".to_owned(), None));
    }
}

// spec(MODEL under OpenCode): Under OpenCode, with no `MODEL` and no provider signed in, the default is a free model of OpenCode's own `opencode` provider, at `opencode.ai`, which needs no sign-in.
#[test]
fn opencode_with_no_model_uses_a_free_one_at_opencode_ai() {
    let scratch = Scratch::new("opencode-free");
    build(&scratch, "NETWORK -\n");
    let mut command = scratch.run("opencode");
    command.args(["-p", "hello there"]);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode to try its model again", WITHIN, |shown| {
        shown.contains("retrying")
    });
    // It has no model but its own free ones, and none with those off.
    let models = |free: &str| {
        let off = format!("OPENCODE_DISABLE_FREE_MODELS={free}");
        let ran = scratch.ap(&[
            "exec",
            &name,
            "env",
            &off,
            "opencode",
            "models",
            "--standalone",
        ]);
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        String::from_utf8(ran.stdout).unwrap()
    };
    let listed = models("0");
    assert!(!listed.is_empty());
    for model in listed.lines() {
        assert!(model.starts_with("opencode/"), "{listed}");
    }
    assert_eq!(models("1"), "");
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.wait_until("`ap` to name the host it blocked", WITHIN, |shown| {
        shown.contains("NETWORK +opencode.ai")
    });
}

/// Sends `request` to the ACP agent that reads `input`, and returns the first
/// line that it writes to `output` and that holds `expected`.
fn ask(input: &mut impl Write, output: &mut impl BufRead, request: &str, expected: &str) -> String {
    writeln!(input, "{request}").unwrap();
    let mut line = String::new();
    while !line.contains(expected) {
        line.clear();
        assert_ne!(output.read_line(&mut line).unwrap(), 0, "no {expected}");
    }
    line
}

// spec(Run under OpenCode): OpenCode loads a project's configuration, agents, commands, and skills from its working directory and every directory above it.
// spec(MODEL under OpenCode): `MODEL` wins over the model that a project's `opencode.json` names, at its top level or for OpenCode's own agents `build` and `plan`.
// spec(Guest environment): | `~/.claude`, `~/.codex`, `~/.gemini`, `~/.config/opencode`, `/etc/opencode`, `~/.agents/skills` | Harness configuration generated by the adapter |
#[test]
fn opencode_loads_each_project_above_it_and_then_the_adapters_file() {
    let scratch = Scratch::new("opencode-reports");
    let work = scratch.root.join("opencode/work");
    for (directory, name) in [(work.clone(), "above"), (work.join("app"), "near")] {
        let own = directory.join(".opencode");
        let skill = own.join(format!("skills/{name}-skill"));
        for made in [&own.join("agents"), &own.join("commands"), &skill] {
            fs::create_dir_all(made).unwrap();
        }
        let described = format!("---\nname: {name}-skill\ndescription: {name}\n---\nHello.\n");
        fs::write(skill.join("SKILL.md"), described).unwrap();
        let agent = format!("---\ndescription: {name}\nmode: subagent\n---\nHello.\n");
        fs::write(own.join(format!("agents/{name}-agent.md")), agent).unwrap();
        let command = format!("---\ndescription: {name}\n---\nHello.\n");
        fs::write(own.join(format!("commands/{name}-command.md")), command).unwrap();
        let other = "anthropic/claude-opus-5-5";
        let config = format!(
            r#"{{"model":"{other}","agents":{{"build":{{"model":"{other}"}},"plan":{{"model":"{other}"}}}}}}"#
        );
        fs::write(directory.join("opencode.json"), config).unwrap();
    }
    build(
        &scratch,
        "ADD ./work ~/work\nWORKDIR ~/work/app\nNETWORK -\n\
         MODEL anthropic/claude-haiku-5-5\nEFFORT low\n",
    );
    let mut run = Interactive::start(scratch.run("opencode"));
    let name = listed(&scratch, &mut run);
    // The VM hasn't the memory for two that start at once.
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    let report = |what: &str| {
        let opencode = format!("cd ~/work/app && exec opencode debug {what} --standalone");
        let ran = scratch.ap(&["exec", &name, "sh", "-c", &opencode]);
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        let Some(Value::Array(reported)) = json::parse(&String::from_utf8_lossy(&ran.stdout))
        else {
            panic!("{ran:?}");
        };
        reported
    };
    let field = |value: &Value, name: &str| {
        (value.get(name).and_then(Value::as_str).unwrap_or_default()).to_owned()
    };

    let sources = report("config");
    let documents: Vec<String> = (sources.iter())
        .filter(|source| field(source, "type") == "document")
        .map(|source| field(source, "path"))
        .collect();
    assert_eq!(
        documents,
        [
            "/home/agent/work/opencode.json",
            "/home/agent/work/app/opencode.json",
            "/etc/opencode/opencode.json",
        ]
    );
    let adapters = (sources.iter())
        .find(|source| field(source, "path") == "/etc/opencode/opencode.json")
        .and_then(|source| source.get("info"))
        .unwrap();
    assert_eq!(field(adapters, "update"), "disable");

    let agents = report("agents");
    let agent = |id: &str| {
        (agents.iter().find(|agent| field(agent, "id") == id))
            .unwrap_or_else(|| panic!("no {id}: {agents:?}"))
    };
    agent("above-agent");
    agent("near-agent");
    for id in ["build", "plan"] {
        let model = agent(id).get("model").unwrap();
        for (name, value) in [
            ("providerID", "anthropic"),
            ("id", "claude-haiku-5-5"),
            ("variant", "low"),
        ] {
            assert_eq!(field(model, name), value, "{id}: {model:?}");
        }
    }

    // A session lists its commands and its skills together.
    let mut session = scratch
        .ap_command(&["exec", &name, "opencode", "acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = session.stdin.take().unwrap();
    let mut output = BufReader::new(session.stdout.take().unwrap());
    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}"#;
    ask(&mut input, &mut output, initialize, r#""id":1"#);
    let new = r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"/home/agent/work/app","mcpServers":[]}}"#;
    let available = ask(&mut input, &mut output, new, "available_commands_update");
    drop(input);
    session.wait().unwrap();
    for name in ["above-command", "near-command", "above-skill", "near-skill"] {
        assert!(
            available.contains(&format!("\"name\":\"{name}\"")),
            "{name}: {available}"
        );
    }
}
