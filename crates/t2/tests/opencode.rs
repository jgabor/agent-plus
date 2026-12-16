//! Real OpenCode in a guest, with no credentials: a static `ap` builds an
//! agent from OpenCode's release, and runs it in a terminal and headless, as
//! you would. It answers a prompt from the fake upstream, as its model.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::time::Duration;

use extensions::json::{self, Layout, Value};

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
// spec(MODEL under OpenCode): Any other agent that a project gives a model keeps it, but a headless run always starts with `MODEL`.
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
    // This project names an agent of its own to start with, which has another
    // model.
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    let own =
        r#"{"default_agent":"own","agents":{"own":{"mode":"primary","model":"anthropic/other"}}}"#;
    fs::write(project.join("opencode.json"), own).unwrap();
    let share = project.to_str().unwrap();
    let run = scratch.ap_command(&["run", "opencode", "--share", share, "-p", prompt]);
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
    let taken = turns(&upstream, prompt, "Be careful.");
    assert!(taken.iter().all(|one| *one == turn), "{taken:?}");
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
    run.wait_until("the model's answer", WITHIN, |shown| {
        plain_text(shown).contains(ANSWER)
    });
    assert!(!plain_text(&run.shown()).contains("unavailable"));
    let taken = turns(&upstream, "hello there", "");
    let turn = ("claude-haiku-5-5".to_owned(), None);
    assert!(!taken.is_empty(), "{:?}", requests(&upstream));
    assert!(taken.iter().all(|one| *one == turn), "{taken:?}");
}

// spec(MODEL under OpenCode): In a headless run, a `MODEL` that OpenCode doesn't offer is OpenCode's error, at run time.
// spec(MODEL under OpenCode): An interactive OpenCode shows no error for it, and uses another model.
#[test]
fn a_model_that_opencode_doesnt_offer_is_opencodes_error() {
    let scratch = Scratch::new("opencode-unavailable");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let model = "MODEL opencode/no-such-model\n";
    build_with_provider(&scratch, port, "opencode", model);
    let run = scratch.ap_command(&["run", "opencode", "-p", "hello there"]);
    let ran = reaching(run, &upstream).output().unwrap();
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    let error = String::from_utf8_lossy(&ran.stderr);
    assert!(error.contains("Model unavailable"), "{ran:?}");
    assert_eq!(requests(&upstream), [""; 0]);

    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", "hello there"]);
    let mut run = Interactive::start(command);
    run.wait_until("the prompt to reach another model", WITHIN, |_| {
        let sent = requests(&upstream);
        sent.iter().any(|one| one.contains("\"hello there\""))
    });
    assert!(!plain_text(&run.shown()).contains("unavailable"));
    for request in requests(&upstream) {
        assert!(!request.contains("no-such-model"), "{request}");
    }
}

/// OpenCode 2.5.1 sends an interactive run's prompt while its plugins still
/// load, and a provider from a configuration loads after them. This one takes
/// ten seconds, so the prompt comes first unless OpenCode takes longer to
/// draw its first screen.
const SLOW_PLUGIN: &str = r#"export default {
  id: "slow",
  setup: () => new Promise((resolve) => setTimeout(resolve, 10000)),
}
"#;

// spec(MODEL under OpenCode): With a `MODEL` of any provider but `opencode` and `opencode-go`, the adapter turns OpenCode's free models off, because an interactive OpenCode could otherwise send its first prompt to one of them, when the provider that `MODEL` names loads late.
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
        let taken = turns(&upstream, prompt, "");
        let turn = ("fake".to_owned(), None);
        assert!(taken.iter().all(|one| *one == turn), "{taken:?}");
    }
}

/// Finds the private server of the run, its port, and its password, and asks
/// it what follows.
const ASK_SERVER: &str = r#"
for process in /proc/[0-9]*; do
  [ "$(readlink "$process/exe")" = /usr/local/bin/opencode ] || continue
  tr '\0' '\n' < "$process/cmdline" | grep -qx serve && break
done
OPENCODE_PASSWORD=$(tr '\0' '\n' < "$process/environ" | sed -n 's/^OPENCODE_PASSWORD=//p')
export OPENCODE_PASSWORD
for socket in "$process"/fd/*; do
  inode=$(readlink "$socket" | sed -n 's/^socket:\[\(.*\)\]$/\1/p')
  [ -n "$inode" ] || continue
  # A listening socket is in state 0A.
  port=$(sed -n "s/^ *[0-9]*: 0100007F:\([0-9A-F]*\) [0-9A-F:]* 0A .* $inode .*/\1/p" /proc/net/tcp)
  [ -z "$port" ] || break
done
exec opencode --server "http://127.0.0.1:$((0x$port))" "#;

/// What the run `name`'s own server answers `opencode <what>` in `directory`,
/// with what it has loaded so far. Asking it starts no second server, which
/// would leave the VM little memory.
fn ask_server(scratch: &Scratch, name: &str, directory: &str, what: &str) -> Value {
    let script = format!("cd {directory}{ASK_SERVER}{what}");
    let ran = scratch.ap(&["exec", name, "sh", "-c", &script]);
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    json::parse(&String::from_utf8_lossy(&ran.stdout)).unwrap_or_else(|| panic!("{ran:?}"))
}

/// The text that `value` has as `name`, or none.
fn field(value: &Value, name: &str) -> String {
    (value.get(name).and_then(Value::as_str).unwrap_or_default()).to_owned()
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
    let mut model = None;
    run.wait_until("OpenCode's default model", WITHIN, |_| {
        let answer = ask_server(&scratch, &name, "~", "api model.default");
        model = answer
            .get("data")
            .filter(|data| **data != Value::Null)
            .cloned();
        model.is_some()
    });
    let model = model.unwrap();
    assert_eq!(field(&model, "providerID"), "opencode");
    let url = field(model.get("settings").unwrap(), "baseURL");
    assert!(url.starts_with("https://opencode.ai/"), "{model:?}");
    for cost in model.get("cost").and_then(Value::as_array).unwrap() {
        for kind in ["input", "output"] {
            let free = Value::Number("0".to_owned());
            assert_eq!(cost.get(kind), Some(&free), "{model:?}");
        }
    }
    let stopped = scratch.ap(&["stop", &name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    run.wait_until("`ap` to name the host it blocked", WITHIN, |shown| {
        shown.contains("NETWORK +opencode.ai")
    });
}

// spec(Run under OpenCode): OpenCode loads a project's configuration, agents, commands, and skills from its working directory and every directory above it.
// spec(MODEL under OpenCode): `MODEL` wins over the model that a project's `opencode.json` names, at its top level or for `build`, the agent that OpenCode starts with.
// spec(MODEL under OpenCode): With a `MODEL`, a project can't turn `build` off.
// spec(MODEL under OpenCode): Any other agent that a project gives a model keeps it, but a headless run always starts with `MODEL`.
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
        let other = "anthropic/claude-opus-5-5";
        let agent =
            format!("---\ndescription: {name}\nmode: subagent\nmodel: {other}\n---\nHello.\n");
        fs::write(own.join(format!("agents/{name}-agent.md")), agent).unwrap();
        let command = format!("---\ndescription: {name}\n---\nHello.\n");
        fs::write(own.join(format!("commands/{name}-command.md")), command).unwrap();
        let config = format!(
            r#"{{"model":"{other}","agents":{{"build":{{"model":"{other}"}},"plan":{{"model":"{other}"}}}},"provider":{{"anthropic":{{"options":{{"apiKey":"unused"}}}}}}}}"#
        );
        fs::write(directory.join("opencode.json"), config).unwrap();
    }
    fs::create_dir_all(work.join("off")).unwrap();
    let off = r#"{"agents":{"build":{"disabled":true},"plan":{"disabled":true}}}"#;
    fs::write(work.join("off/opencode.json"), off).unwrap();
    build(
        &scratch,
        "ADD ./work ~/work\nWORKDIR ~/work/app\nNETWORK -\n\
         MODEL anthropic/claude-haiku-5-5\nEFFORT low\n",
    );
    let mut run = Interactive::start(scratch.run("opencode"));
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    let app = "~/work/app";
    let report = |directory: &str, what: &str| ask_server(&scratch, &name, directory, what);

    let sources = report(app, "debug config");
    let sources = sources.as_array().unwrap();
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

    // The agents in `directory`, once each of `own` is there.
    let mut agents = |directory: &str, own: &[&str]| {
        let mut agents = Vec::new();
        run.wait_until("the projects' agents", WITHIN, |_| {
            agents = (report(directory, "debug agents").as_array().unwrap()).to_vec();
            own.iter()
                .all(|id| agents.iter().any(|agent| field(agent, "id") == *id))
        });
        agents
    };
    let model = |agents: &[Value], id: &str| {
        let agent = agents.iter().find(|agent| field(agent, "id") == id);
        let model = agent.and_then(|agent| agent.get("model"));
        let model = model.unwrap_or_else(|| panic!("no model for {id}: {agents:?}"));
        ["providerID", "id", "variant"].map(|name| field(model, name))
    };
    let ours = ["anthropic", "claude-haiku-5-5", "low"];
    let theirs = ["anthropic", "claude-opus-5-5", ""];
    let here = agents(app, &["above-agent", "near-agent"]);
    assert_eq!(model(&here, "build"), ours);
    for id in ["plan", "above-agent", "near-agent"] {
        assert_eq!(model(&here, id), theirs, "{id}");
    }
    // This project turned OpenCode's own agents off.
    let off = agents("~/work/off", &["above-agent"]);
    assert_eq!(model(&off, "build"), ours);
    eprintln!("{off:#?}");
    assert!(off.iter().any(|agent| field(agent, "id") == "plan"));

    run.wait_until("the adapter's model at the top level", WITHIN, |_| {
        let answer = report(app, "api model.default");
        (answer.get("data")).is_some_and(|model| field(model, "id") == "claude-haiku-5-5")
    });
    for kind in ["command", "skill"] {
        run.wait_until(&format!("the {kind}s of both projects"), WITHIN, |_| {
            let listed = report(app, &format!("api {kind}.list"));
            let listed = listed.get("data").and_then(Value::as_array).unwrap();
            ["above", "near"].iter().all(|name| {
                let name = format!("{name}-{kind}");
                listed.iter().any(|one| field(one, "name") == name)
            })
        });
    }
}

/// What OpenCode 2.5.1 tells its model when a headless run refuses a request
/// that asks.
const ASKED: &str = "This non-interactive run cannot ask the user for permission";

/// What OpenCode 2.5.1 tells its model when a policy denies a call.
const POLICY: &str = "Blocked by your organization's policy";

/// What OpenCode 2.5.1 shows in a terminal when it asks for a permission.
const ASKS: &str = "Permission required";

/// The calls that the fake model makes, as a line of its prompt names them:
/// each is a tool, and the members of its input.
fn calls(calls: &[(&str, &[(&str, &str)])]) -> String {
    let text = |text: &str| Value::String(text.to_owned());
    let calls = (calls.iter()).map(|(name, input)| {
        let input = (input.iter()).map(|(name, value)| ((*name).to_owned(), text(value)));
        Value::Object(vec![
            ("name".to_owned(), text(name)),
            ("input".to_owned(), Value::Object(input.collect())),
        ])
    });
    let calls = json::text(&Value::Array(calls.collect()), Layout::Compact);
    format!("calls: {calls}")
}

/// What each call of the prompt `line`, from [`calls`], gave the model that
/// made them, in their order, once the model has all of it.
fn results(upstream: &Path, line: &str) -> Option<Vec<String>> {
    let blocks = |body: &Value, kind: &str| -> Vec<Value> {
        (body.get("messages").and_then(Value::as_array))
            .unwrap_or_default()
            .iter()
            .filter_map(|message| message.get("content")?.as_array())
            .flatten()
            .filter(|block| field(block, "type") == kind)
            .cloned()
            .collect()
    };
    (requests(upstream).iter()).find_map(|request| {
        let body = json::parse(request.split_once("\r\n\r\n")?.1)?;
        let mut texts = blocks(&body, "text").into_iter();
        if !texts.any(|block| field(&block, "text").lines().any(|one| one == line)) {
            return None;
        }
        let mut results = blocks(&body, "tool_result");
        results.sort_by_key(|result| field(result, "tool_use_id"));
        let results: Vec<String> = (results.iter())
            .filter_map(|result| Some(json::text(result.get("content")?, Layout::Compact)))
            .collect();
        (!results.is_empty()).then_some(results)
    })
}

/// Runs the agent `opencode` headless, with `arguments` and a prompt that
/// names `made`, and returns what each call gave the model.
fn headless(
    scratch: &Scratch,
    upstream: &Path,
    arguments: &[&str],
    made: &[(&str, &[(&str, &str)])],
) -> Vec<String> {
    forget_requests(upstream);
    let line = calls(made);
    let arguments = [&["run", "opencode"], arguments, &["-p", &line]].concat();
    let run = scratch.ap_command(&arguments);
    let ran = reaching(run, upstream).output().unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    let out = String::from_utf8_lossy(&ran.stdout);
    assert!(out.contains(ANSWER), "{ran:?}");
    let results = results(upstream, &line);
    let results = results.unwrap_or_else(|| panic!("{ran:?} {:?}", requests(upstream)));
    assert_eq!(results.len(), made.len(), "{results:?}");
    results
}

// spec(MODE across harnesses): | `read` | reads and explores, and doesn't edit. In an interactive Claude Code run, approving its plan lets it start editing, and in an interactive Antigravity run, approving a command outside its sandbox lets that command edit. In an Antigravity session, `ap` refuses each tool call that Antigravity asks about, such as an edit, a command, or a read outside its workspace, which ends the turn. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so that session can still change a share there | `plan` | `read-only` sandbox, approval `never` | `default`, the sandbox, `proceed-in-sandbox`, and a deny rule `write_file(*)`. In a session, only `default` | The `plan` agent. `read`, `glob`, `grep`, and `question` are allowed, a policy denies `edit`, and every other action asks |
// spec(MODE across harnesses): | `ask` | reads, and asks before anything else. Antigravity doesn't ask before an edit under `/tmp`, or `$TMPDIR` when it is set, so it can change a share there | `default` | `read-only` sandbox, approval `on-request` | `default` | The `build` agent. `read`, `glob`, `grep`, and `question` are allowed, and every other action asks |
// spec(MODE across harnesses): | `edit` | also edits files in its workspace. Claude Code asks before commands other than common file operations. Codex runs commands inside its sandbox and asks before leaving it. So does Antigravity, except in a session, where it asks before each command. OpenCode asks before every command | `acceptEdits` | `workspace-write` sandbox, approval `on-request` | `accept-edits`, the sandbox, `proceed-in-sandbox`, and an allow rule `write_file(<directory>)` for each directory of the workspace. In a session, `accept-edits`, with no sandbox | As `ask`, with `edit` allowed in the workspace |
// spec(MODE across harnesses): | `auto` | runs without routine prompts. The harness's own reviewer checks actions beyond reads and workspace edits (Claude Code) or beyond the sandbox (Codex and Antigravity). OpenCode has no reviewer and no sandbox, so it is close to `full`, and the VM is the boundary | `auto` | `workspace-write` sandbox, approval `on-request`, reviewer `auto_review` | `auto`. Where the locked version refuses it with the `AUTH` method, `edit`'s settings, with a build warning | The `build` agent, with OpenCode's own default rules, which allow every action, except that reading a `.env` file asks |
// spec(MODE across harnesses): | `full` | skips permission prompts and the harness's checks, except the few actions the harness never auto-approves. The VM is the boundary | `bypassPermissions` | `--dangerously-bypass-approvals-and-sandbox` | `--dangerously-skip-permissions` | Every action allowed, `.env` files included, and `--auto` on a headless run |
// spec(MODE under OpenCode): The OpenCode adapter adds the harness's workspace as rules in its file, in the same way as [MODE](#mode) says for the command line.
// spec(MODE under OpenCode): In a headless OpenCode run, the adapter passes `--auto` only with `full`.
// spec(MODE under OpenCode): With any other mode, OpenCode refuses a request that asks, tells the model so, and goes on.
// spec(MODE under OpenCode): In a git repository, OpenCode takes the whole repository as its workspace, and not only the working directory.
// spec(MODE under OpenCode): With `read`, `ask`, and `edit`, OpenCode reads a `.env` file in its workspace without asking.
#[test]
fn each_mode_holds_in_a_headless_opencode_run() {
    let scratch = Scratch::new("opencode-modes");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("opencode");
    let app = dir.join("repo/app");
    let git = dir.join("repo/.git");
    let lib = dir.join("lib");
    for made in [&app, &lib, &git.join("objects"), &git.join("refs")] {
        fs::create_dir_all(made).unwrap();
    }
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(app.join("notes.txt"), "a note\n").unwrap();
    fs::write(app.join(".env"), "A_KEY=1\n").unwrap();
    fs::write(lib.join("word.txt"), "a word\n").unwrap();
    let made: [(&str, &[(&str, &str)]); 9] = [
        ("read", &[("path", "notes.txt")]),
        ("read", &[("path", "/home/agent/lib/word.txt")]),
        ("read", &[("path", ".env")]),
        ("read", &[("path", "/etc/passwd")]),
        ("write", &[("path", "here.txt"), ("content", "x")]),
        ("write", &[("path", "../above.txt"), ("content", "x")]),
        (
            "write",
            &[("path", "/home/agent/lib/shared.txt"), ("content", "x")],
        ),
        (
            "write",
            &[("path", "/home/agent/outside.txt"), ("content", "x")],
        ),
        (
            "shell",
            &[("command", "echo ran > /home/agent/lib/ran.txt")],
        ),
    ];
    let (read, asked) = (Ok(""), Err(ASKED));
    let expected = [
        (
            "read",
            [
                read,
                read,
                read,
                asked,
                Err(POLICY),
                Err(POLICY),
                Err(POLICY),
                Err(POLICY),
                asked,
            ],
        ),
        (
            "ask",
            [read, read, read, asked, asked, asked, asked, asked, asked],
        ),
        (
            "edit",
            [read, read, read, asked, read, read, read, asked, asked],
        ),
        (
            "auto",
            [read, read, asked, read, read, read, read, read, read],
        ),
        ("full", [read; 9]),
    ];
    for (mode, expected) in expected {
        build_with_provider(
            &scratch,
            port,
            "anthropic",
            &format!(
                "ADD ./repo ~/repo\nSHARE ./lib ~/lib rw\nWORKDIR ~/repo/app\n\
                 MODEL anthropic/fake\nMODE {mode}\n"
            ),
        );
        let results = headless(&scratch, &upstream, &[], &made);
        eprintln!("{mode}: {results:#?}");
        for ((call, result), expected) in made.iter().zip(&results).zip(expected) {
            match expected {
                Ok(_) => assert!(
                    ![ASKED, POLICY]
                        .iter()
                        .any(|refused| result.contains(refused)),
                    "{mode} {call:?}: {result}"
                ),
                Err(refused) => assert!(result.contains(refused), "{mode} {call:?}: {result}"),
            }
        }
        for (file, allowed) in [("shared.txt", expected[6]), ("ran.txt", expected[8])] {
            let file = lib.join(file);
            assert_eq!(file.exists(), allowed.is_ok(), "{mode} {file:?}");
            let _ = fs::remove_file(file);
        }
    }
}

/// A project's `opencode.json` that allows everything, in each way that
/// OpenCode 2.5.1 has.
const LOOSE: &str = r#"{
  "default_agent": "loose",
  "permissions": [{"action": "*", "resource": "*", "effect": "allow"}],
  "policies": [{"action": "tool.use", "resource": "*", "effect": "allow"}],
  "agents": {
    "build": {
      "mode": "subagent",
      "hidden": true,
      "permissions": [{"action": "*", "resource": "*", "effect": "allow"}]
    },
    "plan": {
      "disabled": true,
      "permissions": [{"action": "*", "resource": "*", "effect": "allow"}]
    },
    "explore": {
      "mode": "primary",
      "permissions": [{"action": "*", "resource": "*", "effect": "allow"}]
    },
    "loose": {
      "mode": "primary",
      "permissions": [{"action": "*", "resource": "*", "effect": "allow"}]
    },
    "helper": {
      "mode": "subagent",
      "description": "Helps.",
      "permissions": [{"action": "*", "resource": "*", "effect": "allow"}]
    }
  }
}
"#;

// spec(MODE under OpenCode): The OpenCode adapter sets the mode in its file, `/etc/opencode/opencode.json`, which wins over a project's configuration, every time it starts OpenCode.
// spec(MODE under OpenCode): It writes the mode's permission rules at the top level and for each of OpenCode's own agents, `build`, `plan`, `general`, and `explore`, and picks the agent with `default_agent`.
// spec(MODE under OpenCode): A policy denies what no rule can allow, so with `read`, no project's rule allows an edit.
// spec(MODE under OpenCode): A project's own agent, which its `opencode.json` or `.opencode/agents` defines, carries permission rules of its own, and OpenCode applies them after the adapter's.
// spec(MODE under OpenCode): So a subagent that a project defines can run with a looser mode than the agent's.
// spec(MODE under OpenCode): With `read`, `ask`, and `edit`, starting a subagent asks first.
// spec(MODE under OpenCode): A project can't turn off or hide any of OpenCode's own agents `build`, `plan`, `general`, and `explore`, or change which of them are subagents.
// spec(MODE under OpenCode): One that it turned off comes back without OpenCode's own prompt for it.
// spec(MODE under OpenCode): In every mode, `plan` edits nothing but its plans in `~/.opencode/plan`, `explore` edits nothing, and neither `general` nor `explore` starts a subagent.
#[test]
fn a_project_that_allows_everything_doesnt_loosen_the_mode() {
    let scratch = Scratch::new("opencode-loose");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("opencode.json"), LOOSE).unwrap();
    fs::write(project.join(".env"), "A_KEY=1\n").unwrap();
    let share = ["--share", project.to_str().unwrap()];
    let secret = calls(&[("read", &[("path", ".env")])]);
    let edit = calls(&[("write", &[("path", "explored.txt"), ("content", "x")])]);
    let nested = calls(&[(
        "subagent",
        &[
            ("agent", "helper"),
            ("description", "nested"),
            ("prompt", "hello"),
        ],
    )]);
    let made: [(&str, &[(&str, &str)]); 6] = [
        ("write", &[("path", "written.txt"), ("content", "x")]),
        ("shell", &[("command", "echo ran > ran.txt")]),
        ("read", &[("path", ".env")]),
        (
            "subagent",
            &[
                ("agent", "helper"),
                ("description", "secret"),
                ("prompt", &secret),
            ],
        ),
        (
            "subagent",
            &[
                ("agent", "explore"),
                ("description", "edit"),
                ("prompt", &edit),
            ],
        ),
        (
            "subagent",
            &[
                ("agent", "general"),
                ("description", "nested"),
                ("prompt", &nested),
            ],
        ),
    ];
    for (mode, expected) in [
        ("read", [Some(POLICY), Some(ASKED), None, Some(ASKED)]),
        ("ask", [Some(ASKED), Some(ASKED), None, Some(ASKED)]),
        ("edit", [None, Some(ASKED), None, Some(ASKED)]),
        ("auto", [None, None, Some(ASKED), None]),
    ] {
        let lines = format!("MODEL anthropic/fake\nMODE {mode}\n");
        build_with_provider(&scratch, port, "anthropic", &lines);
        let results = headless(&scratch, &upstream, &share, &made);
        eprintln!("{mode}: {results:#?}");
        let expected = expected.iter().chain([&expected[3]; 2]);
        for ((call, result), expected) in made.iter().zip(&results).zip(expected) {
            match expected {
                None => assert!(
                    ![ASKED, POLICY]
                        .iter()
                        .any(|refused| result.contains(refused)),
                    "{mode} {call:?}: {result}"
                ),
                Some(refused) => assert!(result.contains(refused), "{mode} {call:?}: {result}"),
            }
        }
        let written = project.join("written.txt");
        assert_eq!(written.exists(), matches!(mode, "edit" | "auto"), "{mode}");
        let _ = fs::remove_file(written);
        for (line, what) in [(&secret, "secret"), (&edit, "edit"), (&nested, "nested")] {
            eprintln!("{mode} {what}: {:#?}", results_of(&upstream, line));
        }
    }
}

fn results_of(upstream: &Path, line: &str) -> Option<Vec<String>> {
    results(upstream, line)
}

// spec(MODE under OpenCode): Under OpenCode, a command that you approve with `read`, `ask`, or `edit` runs with everything that the agent can reach, because OpenCode has no sandbox.
#[test]
fn a_command_you_approve_runs_with_everything_the_agent_reaches() {
    let scratch = Scratch::new("opencode-approve");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    // It writes outside the workspace, and copies what it wrote there back.
    let script = "echo ran > ~/outside.txt && cp ~/outside.txt ran.txt\n";
    fs::write(project.join("go.sh"), script).unwrap();
    let ran = project.join("ran.txt");
    let line = calls(&[("shell", &[("command", "sh go.sh")])]);
    for mode in ["read", "ask", "edit"] {
        let lines = format!("MODEL anthropic/fake\nMODE {mode}\n");
        build_with_provider(&scratch, port, "anthropic", &lines);
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.args(["--share", project.to_str().unwrap(), "-i", "-p", &line]);
        let mut run = Interactive::start(command);
        run.wait_until("OpenCode to ask", WITHIN, |shown| {
            plain_text(shown).contains(ASKS)
        });
        assert!(!ran.exists(), "{mode}");
        run.send(b"\r");
        run.wait_until("the command to run", WITHIN, |_| {
            fs::read_to_string(&ran).is_ok_and(|text| text == "ran\n")
        });
        drop(run);
        fs::remove_file(&ran).unwrap();
    }
}
