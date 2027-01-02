//! Real OpenCode in a guest, with no credentials: a static `ap` builds an
//! agent from OpenCode's release, and runs it in a terminal and headless, as
//! you would. It answers a prompt from the fake upstream, as its model.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use acp::{Answer, Content, SessionUpdate, StopReason, ToolContent, ToolStatus};
use ap::adapter::opencode::{self, PROVIDERS};
use extensions::json::{self, Layout, Value};
use t1::client::{Client, at};
use t1::started::Started;

mod common;
use common::{
    Interactive, LATE, MAX_VMS, NEVER, NOTE_START, SERVER_SCRIPT, Scratch, Slots, TracedTurn,
    UPSTREAM_LINES, assert_lists_commands, event_kinds, extensions, forget_requests, late,
    late_servers, listed, next_run, padded_system, peak_kib, pin, plain_text, plugin,
    proc_stat_in_group, prompt_end_turn, prompt_params, reaching, rendered, requests,
    start_recording_session, start_upstream, wait_for_exit, whole_replay,
};

/// How long OpenCode may take to start or answer in a guest.
const WITHIN: Duration = Duration::from_secs(600);

/// What OpenCode 2.5.1 shows in the empty prompt of its first screen.
const FIRST_SCREEN: &str = "Ask anything";

/// What the fake model answers once a tool has run.
const ANSWER: &str = "done";

/// The command line of OpenCode's private server, as [`opencode_processes`]
/// gives it.
const SERVER: &str = "/usr/local/bin/opencode serve --stdio --port 0 ";

/// The command line of each OpenCode process in the run `name`, sorted, with a
/// space after each argument.
fn opencode_processes(scratch: &Scratch, name: &str) -> Vec<String> {
    let script = r#"for process in /proc/[0-9]*; do
  case $(readlink "$process/exe" 2>/dev/null) in
    /usr/local/bin/opencode) tr '\0' ' ' < "$process/cmdline"; echo ;;
  esac
done"#;
    let listed = scratch.ap(&["exec", name, "sh", "-c", script]);
    if !listed.status.success() {
        eprintln!("listing OpenCode's processes: {listed:?}");
    }
    let lines = String::from_utf8_lossy(&listed.stdout).into_owned();
    // `/proc` lists a process by its number as text, so in any order.
    let mut lines: Vec<String> = lines.lines().map(str::to_owned).collect();
    lines.sort_unstable();
    lines
}

/// Whether one OpenCode server runs in the run `name`. The replay before a
/// resumed run has a server too. Were it left, the VM could run out of memory.
/// The kernel could then end that server, so this fails if it ended any process.
fn has_one_server(scratch: &Scratch, name: &str) -> bool {
    let processes = opencode_processes(scratch, name);
    if processes.iter().filter(|one| *one == SERVER).count() != 1 {
        return false;
    }
    let killed = scratch.ap(&["exec", name, "grep", "-w", "oom_kill", "/proc/vmstat"]);
    assert_eq!(killed.stdout, b"oom_kill 0\n", "{killed:?}");
    true
}

/// Prints what OpenCode does in the run `name` if the test fails while this
/// lives. The terminal can't say whether OpenCode's server still runs, whether
/// the VM ran out of memory, or which models are listed.
struct Report<'a> {
    scratch: &'a Scratch,
    name: &'a str,
}

impl Drop for Report<'_> {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        let Report { scratch, name } = *self;
        eprintln!("processes: {:#?}", opencode_processes(scratch, name));
        let script = "grep MemAvailable /proc/meminfo; grep -w oom_kill /proc/vmstat; ls \"$@\"";
        let files = [LIST_MODEL, opencode::PROMPT_SESSION];
        let state = scratch.ap(&[&["exec", name, "sh", "-c", script, "sh"], &files[..]].concat());
        eprintln!("memory, and the files that the plugins wait for: {state:?}");
        let models = try_api_list(scratch, name, "/api/model").map(|models| {
            let id = |one| format!("{}/{}", field(one, "providerID"), field(one, "id"));
            models.iter().map(id).collect::<Vec<_>>()
        });
        eprintln!("models: {models:?}");
    }
}

/// Builds the agent `opencode` from the pin, with `lines` after its `OS`.
fn build(scratch: &Scratch, lines: &str) {
    let pin = pin("opencode");
    let agentfile = format!("AGENT opencode:{}\nOS minimal\n{lines}", pin.version);
    scratch.build("opencode", &agentfile, &pin.lock);
}

/// Builds the agent `opencode`, with `lines`, whose home has the project's
/// `opencode.json` of [`write_provider`].
fn build_with_provider(scratch: &Scratch, port: u16, provider: &str, lines: &str) {
    write_provider(scratch, port, provider);
    build(
        scratch,
        &format!("ADD ./opencode.json ~/opencode.json\n{UPSTREAM_LINES}{lines}"),
    );
}

/// Writes a project's `opencode/opencode.json` in `scratch`. It gives
/// `provider` the fake upstream on `port` and a model, `fake`, and names
/// another of its models, `other`, for the project, and for OpenCode's own
/// agent `build`.
fn write_provider(scratch: &Scratch, port: u16, provider: &str) {
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    let config = format!(
        r#"{{"model":"{provider}/other","agents":{{"build":{{"model":"{provider}/other"}}}},"provider":{{"{provider}":{{"npm":"@ai-sdk/anthropic","models":{{"fake":{{}},"other":{{}}}},"options":{{"baseURL":"https://host.ap.internal:{port}/v1","apiKey":"unused"}}}}}}}}"#
    );
    fs::write(dir.join("opencode.json"), config).unwrap();
}

/// The model and the effort of each request in which OpenCode gave its model
/// `prompt` as a message, and its tools, as it does for a turn but not for a
/// session's title. Each of them holds `system` too.
fn turns(upstream: &Path, prompt: &str, system: &str) -> Vec<(String, Option<String>)> {
    // OpenCode writes a line end in JSON as `\n`.
    let text = json::string(prompt).replace("\\u000a", "\\n");
    let text = format!("\"text\":{text}");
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

/// Waits until `run` has sent `prompt`, and then checks that each of its
/// [`turns`] went to `model`, with `effort`.
fn reaches(
    run: &mut Interactive,
    upstream: &Path,
    (prompt, system): (&str, &str),
    (model, effort): (&str, Option<&str>),
) {
    let mut taken = Vec::new();
    run.wait_until("the prompt to reach the model", WITHIN, |_| {
        taken = turns(upstream, prompt, system);
        !taken.is_empty()
    });
    let turn = (model.to_owned(), effort.map(str::to_owned));
    assert!(taken.iter().all(|one| *one == turn), "{taken:?}");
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
    assert_eq!(
        opencode_processes(&scratch, &name),
        ["/usr/local/bin/opencode --standalone ", SERVER]
    );
}

// spec(Run under OpenCode): **Starting OpenCode.** An interactive run starts `opencode --standalone`, and a headless run starts `opencode run --standalone`, with its standard input closed, so each run has a private OpenCode server, which ends with the run.
// spec(EFFORT under OpenCode): Under OpenCode, `EFFORT` becomes the variant of the model that `MODEL` names, as `<provider>/<model>#<level>`.
// spec(MODEL under OpenCode): Any other agent that a project gives a model keeps it, but a headless run always starts with `MODEL`.
// spec(SYSTEM across harnesses): | `opencode` | `~/.config/opencode/AGENTS.md` |
// spec(NETWORK under OpenCode): OpenCode's other calls, such as to `models.opencode.ai` for its catalog of models, get no harness host, and a turn works without them.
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
    let turn = ("claude-haiku-5-5", Some("low"));
    reaches(&mut run, &upstream, (prompt, "Be careful."), turn);
    // No rule opens the catalog's host, so both turns went without it. OpenCode
    // asks for it when it likes, and this run stays open until it has.
    let name = listed(&scratch, &mut run);
    run.wait_until("`ap` to refuse OpenCode its catalog", WITHIN, |_| {
        let logs = scratch.ap(&["logs", &name]);
        (String::from_utf8_lossy(&logs.stderr).lines())
            .any(|line| line.contains("deny") && line.contains("models.opencode.ai"))
    });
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

// spec(MODEL under OpenCode): With a `MODEL` of any provider but `opencode` and `opencode-go`, the adapter turns OpenCode's free models off, because an interactive OpenCode could otherwise send its first prompt to one of them, when the provider that `MODEL` names loads late.
// spec(Run under OpenCode): **Sending your prompt.** An interactive run sends its prompt once OpenCode has a model, which can be after you sign in, even a prompt that opens a menu in OpenCode's own input, such as a slash command, or one that ends OpenCode there, such as `exit`.
// spec(Run under OpenCode): In any other prompt of a new interactive run, each carriage return and each `\r\n` becomes `\n`, and a prompt whose last word starts with `@` gets a space at its end.
#[test]
fn an_interactive_opencode_run_takes_its_prompt_first() {
    let scratch = Scratch::new("opencode-prompt");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    write_wait_plugin(&scratch);
    build_with_provider(
        &scratch,
        port,
        "fake",
        "ADD ./wait.js ~/.opencode/plugins/wait.js\nMODEL fake/fake\n\
         PROMPT \"-x the built one\"\n",
    );
    for (given, prompt) in [
        (None, "-x the built one"),
        (Some("-x the given one"), "-x the given one"),
        // OpenCode's input would change the line ends, and then open a menu of
        // files.
        (
            Some("one\r\ntwo\rthree @opencode.json"),
            "one\ntwo\nthree @opencode.json ",
        ),
    ] {
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.arg("-i");
        if let Some(given) = given {
            command.args(["-p", given]);
        }
        let mut run = Interactive::start(command);
        let name = listed(&scratch, &mut run);
        run.wait_until("OpenCode to draw before it lists `fake`", WITHIN, |shown| {
            plain_text(shown).contains("ctrl+p")
        });
        let released = scratch.ap(&["exec", &name, "touch", LIST_MODEL]);
        assert_eq!(released.status.code(), Some(0), "{released:?}");
        reaches(&mut run, &upstream, (prompt, ""), ("fake", None));
        // `first_prompt` would hide a free model from the turn above. OpenCode
        // lists those before `fake`, so they would be here by now.
        let models = api_list(&scratch, &name, "/api/model");
        assert!(
            models.iter().all(|one| field(one, "providerID") == "fake"),
            "{models:?}"
        );
        stop(&scratch, &name);
    }
}

/// Creates a session on `fake/<picked>` in the run `name`'s server and posts
/// `body` to `endpoint` of that session.
fn send_in_session(scratch: &Scratch, name: &str, picked: &str, endpoint: &str, body: &str) {
    let create = format!(r#"{{"model":{{"providerID":"fake","id":"{picked}"}}}}"#);
    let id = create_session(scratch, name, &create);
    let path = format!("/api/session/{id}/{endpoint}");
    ask(scratch, name, "POST", &path, body);
}

// spec(MODEL under OpenCode): The prompt that `ap run` gives a new interactive OpenCode goes to `MODEL`, even if OpenCode lists another provider's models first.
#[test]
fn an_interactive_opencode_runs_prompt_reaches_model_beside_another_providers_key() {
    let scratch = Scratch::new("opencode-second-key");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    write_wait_plugin(&scratch);
    // OpenCode lists Anthropic's models at once, because of the key, which is
    // made up, and `fake` only once `WAIT_PLUGIN` is released.
    build_with_provider(
        &scratch,
        port,
        "fake",
        "ADD ./wait.js ~/.opencode/plugins/wait.js\nMODEL fake/fake\n\
         ENV ANTHROPIC_API_KEY made-up\n",
    );
    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", "hello there"]);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    run.wait_until(
        "OpenCode to open a session on Anthropic before `fake` is listed",
        WITHIN,
        |shown| {
            plain_text(shown).contains("hello there")
                && first_of(&scratch, &name, SESSIONS)
                    .and_then(|session| session.get("model")?.get("providerID").cloned())
                    == Some(Value::String("anthropic".to_owned()))
        },
    );
    let listed_models = api_list(&scratch, &name, "/api/model");
    assert!(
        !listed_models.iter().any(|one| field(one, "id") == "fake"),
        "{listed_models:?}"
    );
    assert!(
        listed_models
            .iter()
            .any(|one| field(one, "providerID") == "anthropic"),
        "{listed_models:?}"
    );
    let released = scratch.ap(&["exec", &name, "touch", LIST_MODEL]);
    assert_eq!(released.status.code(), Some(0), "{released:?}");
    let mut polls = 0u32;
    run.wait_until("the model's answer", WITHIN, |shown| {
        if plain_text(shown).contains(ANSWER) {
            return true;
        }
        polls += 1;
        if polls.is_multiple_of(10) {
            assert_no_host(&scratch, &name, "api.anthropic.com");
        }
        false
    });
    reaches(&mut run, &upstream, ("hello there", ""), ("fake", None));
    // Once the run's own prompt has gone, a later prompt that still contains
    // its text keeps the model that you picked.
    send_in_session(
        &scratch,
        &name,
        "other",
        "prompt",
        r#"{"text":"more hello there"}"#,
    );
    reaches(
        &mut run,
        &upstream,
        ("more hello there", ""),
        ("other", None),
    );
    // No rule opens the other provider's host, so a request to it shows.
    assert_no_host(&scratch, &name, "api.anthropic.com");
}

// spec(Run under OpenCode): **Sending your prompt.** An interactive run sends its prompt once OpenCode has a model, which can be after you sign in, even a prompt that opens a menu in OpenCode's own input, such as a slash command, or one that ends OpenCode there, such as `exit`.
// spec(Run under OpenCode): As in a resumed run, a slash command that OpenCode's server knows runs as a command, and any other prompt that starts with `/`, such as `/exit`, is sent as it is.
#[test]
fn a_new_interactive_opencode_run_sends_a_prompt_that_is_only_a_slash_command() {
    let scratch = Scratch::new("opencode-slash");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    write_wait_plugin(&scratch);
    let command = "the command's own words\n";
    fs::write(scratch.root.join("opencode/own.md"), command).unwrap();
    // The key, which is made up, has OpenCode list a model before it lists the
    // command, which its interface would send as text then.
    build_with_provider(
        &scratch,
        port,
        "fake",
        "ADD ./wait.js ~/.opencode/plugins/wait.js\n\
         ADD ./own.md ~/.opencode/commands/own.md\n\
         MODEL fake/fake#no-such-variant\n\
         ENV ANTHROPIC_API_KEY made-up\n",
    );
    for (prompt, expected) in [("/own", "the command's own words"), ("/exit", "/exit")] {
        forget_requests(&upstream);
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.args(["-i", "-p", prompt]);
        let mut run = Interactive::start(command);
        let name = listed(&scratch, &mut run);
        // The server that makes the session has ended once OpenCode draws.
        run.wait_until("OpenCode to list a model", WITHIN, |shown| {
            plain_text(shown).contains("ctrl+p")
                && api_list(&scratch, &name, "/api/model")
                    .iter()
                    .any(|one| field(one, "providerID") == "anthropic")
        });
        let commands = api_list(&scratch, &name, "/api/command");
        assert!(
            !commands.iter().any(|one| field(one, "name") == "own"),
            "{commands:?}"
        );
        assert!(
            turns(&upstream, expected, "").is_empty(),
            "{:?}",
            requests(&upstream)
        );
        let released = scratch.ap(&["exec", &name, "touch", LIST_MODEL]);
        assert_eq!(released.status.code(), Some(0), "{released:?}");
        reaches(&mut run, &upstream, (expected, ""), ("fake", None));
        assert_no_host(&scratch, &name, "api.anthropic.com");
        stop(&scratch, &name);
    }
}

// spec(Run under OpenCode): **Sending your prompt.** An interactive run sends its prompt once OpenCode has a model, which can be after you sign in, even a prompt that opens a menu in OpenCode's own input, such as a slash command, or one that ends OpenCode there, such as `exit`.
#[test]
fn a_new_interactive_opencode_run_keeps_its_prompt_until_it_has_a_model() {
    let scratch = Scratch::new("opencode-no-model");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    write_provider(&scratch, port, "fake");
    let config = scratch.root.join("opencode/opencode.json");
    let plugins = r#"{"plugins":["/home/agent/later"]"#;
    let provider = fs::read_to_string(&config).unwrap();
    let provider = provider.replacen('{', &format!("{plugins},"), 1);
    fs::write(config, provider).unwrap();
    fs::write(scratch.root.join("opencode/own.md"), "own words\n").unwrap();
    let plugin = r#"import { writeFileSync } from "node:fs"
export default { id: "later", setup: () => writeFileSync("/tmp/later", "") }
"#;
    fs::write(scratch.root.join("opencode/later.js"), plugin).unwrap();
    build(
        &scratch,
        &format!(
            "ADD ./opencode.json ~/later.json\n\
             ADD ./later.js ~/later/index.js\n\
             ADD ./own.md ~/.opencode/commands/own.md\n\
             {UPSTREAM_LINES}MODEL fake/fake#no-such-variant\n"
        ),
    );
    let mut command = reaching(scratch.run("opencode"), &upstream);
    // OpenCode's own input ends OpenCode at this word.
    command.args(["-i", "-p", "exit"]);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    // OpenCode lists the command once it has loaded what a prompt waits for.
    run.wait_until("OpenCode to load the project", WITHIN, |shown| {
        plain_text(shown).contains("ctrl+p")
            && try_api_list(&scratch, &name, "/api/command")
                .is_ok_and(|listed| listed.iter().any(|one| field(one, "name") == "own"))
    });
    assert_eq!(api_list(&scratch, &name, "/api/model"), []);
    let exec = |script: &str| scratch.ap(&["exec", &name, "sh", "-c", script]).status;
    // OpenCode loads the adapter's plugin again after a project's new one. In a
    // VM, it watches this file, and not the directory `.opencode`.
    let added = format!("echo '{plugins}}}' > opencode.json");
    assert_eq!(exec(&added).code(), Some(0));
    run.wait_until("OpenCode to load its plugins again", WITHIN, |_| {
        exec("test -f /tmp/later").success()
    });
    assert_eq!(exec("cp later.json opencode.json").code(), Some(0));
    reaches(&mut run, &upstream, ("exit", ""), ("fake", None));
    stop(&scratch, &name);
}

// spec(MODEL under OpenCode): OpenCode picks the model for a slash command, and for a prompt that you type.
#[test]
fn opencode_picks_the_model_for_what_you_type() {
    let scratch = Scratch::new("opencode-typed");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    let command = "---\nmodel: fake/other\n---\nthe command's own words\n";
    fs::write(dir.join("own.md"), command).unwrap();
    build_with_provider(
        &scratch,
        port,
        "fake",
        "ADD ./own.md ~/.opencode/commands/own.md\nMODEL fake/fake\n",
    );
    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", "/own"]);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    let own = "the command's own words";
    reaches(&mut run, &upstream, (own, ""), ("other", None));
    // This sends what OpenCode does for what you type, after you pick `picked`.
    for (picked, endpoint, body, prompt) in [
        (
            "other",
            "prompt",
            r#"{"text":"typed words about /own"}"#,
            "typed words about /own",
        ),
        ("fake", "command", r#"{"name":"own","text":""}"#, own),
    ] {
        forget_requests(&upstream);
        send_in_session(&scratch, &name, picked, endpoint, body);
        reaches(&mut run, &upstream, (prompt, ""), ("other", None));
    }
}

/// Finds the private server of the run, its port, and its password. A process
/// that the server has just forked still looks like the server, until it starts
/// its own program and closes its sockets. So this goes on past one with no
/// port.
const FIND_SERVER: &str = r#"
port=
for server in /proc/[0-9]*; do
  [ "$(readlink "$server/exe")" = /usr/local/bin/opencode ] || continue
  tr '\0' '\n' < "$server/cmdline" | grep -qx serve || continue
  OPENCODE_PASSWORD=$(tr '\0' '\n' < "$server/environ" | sed -n 's/^OPENCODE_PASSWORD=//p')
  for socket in "$server"/fd/*; do
    inode=$(readlink "$socket" | sed -n 's/^socket:\[\(.*\)\]$/\1/p')
    [ -n "$inode" ] || continue
    # A listening socket is in state 0A, and its inode is the tenth field. The
    # server for `ap`'s own tools listens here too.
    port=$(awk -v inode="$inode" '$4 == "0A" && $10 == inode && sub("^0100007F:", "", $2) { print $2 }' /proc/net/tcp)
    [ -z "$port" ] || break 2
  done
done
[ -n "$port" ] || exit 1
export OPENCODE_PASSWORD
port=$((0x$port))
"#;

/// Opens fd 3 to the server that [`FIND_SERVER`] found and encodes its Basic
/// credentials into `$password`, with nothing but `bash`, because a second
/// OpenCode would leave the VM little memory.
const CONNECT_SERVER: &str = r#"
exec 3<>"/dev/tcp/127.0.0.1/$port" || exit 1
password=$(printf 'opencode:%s' "$OPENCODE_PASSWORD" | base64 -w0)
"#;

/// Asks the server opened by [`CONNECT_SERVER`] with the method `$1`, at the
/// path `$2`, with the body `$3`.
const ASK: &str = r#"
length=$(printf %s "$3" | wc -c)
printf '%s %s HTTP/1.0\r\nHost: 127.0.0.1\r\nAuthorization: Basic %s\r\nContent-Type: application/json\r\nContent-Length: %s\r\n\r\n%s' "$1" "$2" "$password" "$length" "$3" >&3
cat <&3
"#;

/// What the server of the run `name` answers `method` at `path`, with `body`,
/// or the command's output if it didn't answer with a 2xx status.
fn try_ask(
    scratch: &Scratch,
    name: &str,
    method: &str,
    path: &str,
    body: &str,
) -> Result<String, Output> {
    let script = format!("{FIND_SERVER}{CONNECT_SERVER}{ASK}");
    let ran = scratch.ap(&[
        "exec", name, "bash", "-c", &script, "bash", method, path, body,
    ]);
    if !ran.status.success() {
        return Err(ran);
    }
    let answer = String::from_utf8_lossy(&ran.stdout);
    let (head, body) = answer.split_once("\r\n\r\n").unwrap_or_default();
    let status = head.split(' ').nth(1).unwrap_or_default();
    if !status.starts_with('2') {
        return Err(ran);
    }
    Ok(body.to_owned())
}

/// What the server of the run `name` answers `method` at `path`, with
/// `body`, once it says it did that.
fn ask(scratch: &Scratch, name: &str, method: &str, path: &str, body: &str) -> String {
    try_ask(scratch, name, method, path, body).unwrap_or_else(|ran| panic!("{ran:?}"))
}

/// What the server of the run `name` answers at `path`.
fn ask_server(scratch: &Scratch, name: &str, path: &str) -> Value {
    let answer = ask(scratch, name, "GET", path, "");
    json::parse(&answer).unwrap_or_else(|| panic!("{answer}"))
}

/// What the server of the run `name` lists at `path` of its API.
fn api_list(scratch: &Scratch, name: &str, path: &str) -> Vec<Value> {
    try_api_list(scratch, name, path).unwrap_or_else(|failed| panic!("{failed}"))
}

/// What the server of the run `name` lists at `path` of its API, or what went
/// wrong if the server didn't answer with a list yet.
fn try_api_list(scratch: &Scratch, name: &str, path: &str) -> Result<Vec<Value>, String> {
    let body = try_ask(scratch, name, "GET", path, "").map_err(|ran| format!("{ran:?}"))?;
    let data = json::parse(&body).and_then(|value| Some(value.get("data")?.as_array()?.to_vec()));
    data.ok_or(body)
}

/// Creates a session with `body` on the server of the run `name`, and returns
/// its id.
fn create_session(scratch: &Scratch, name: &str, body: &str) -> String {
    let session = ask(scratch, name, "POST", "/api/session", body);
    let session = json::parse(&session).and_then(|session| session.get("data").cloned());
    field(&session.unwrap(), "id")
}

/// `path` of the server's API, for the project in `directory`, as a client in
/// `directory` asks for it. Without it, the server answers for the run's
/// working directory.
fn located(path: &str, directory: &str) -> String {
    format!("{path}?location%5Bdirectory%5D={directory}")
}

/// The agents that the server of `run`, whose name is `name`, has in
/// `directory`, once it has loaded each of `awaited`.
fn agents(
    scratch: &Scratch,
    run: &mut Interactive,
    name: &str,
    directory: &str,
    awaited: &[&str],
) -> Vec<Value> {
    let mut agents = Vec::new();
    run.wait_until("OpenCode's agents", WITHIN, |_| {
        agents = api_list(scratch, name, &located("/api/agent", directory));
        (awaited.iter()).all(|id| agents.iter().any(|agent| field(agent, "id") == *id))
    });
    agents
}

/// The one of `agents` that is `id`.
fn agent<'a>(agents: &'a [Value], id: &str) -> &'a Value {
    let agent = agents.iter().find(|agent| field(agent, "id") == id);
    agent.unwrap_or_else(|| panic!("no {id}: {agents:?}"))
}

/// The text that `value` has as `name`, or none.
fn field(value: &Value, name: &str) -> String {
    (value.get(name).and_then(Value::as_str).unwrap_or_default()).to_owned()
}

// spec(AUTH under OpenCode): Under OpenCode, each provider that `AUTH key` knows has a row in this table.
// spec(AUTH under OpenCode): | `anthropic` | `ANTHROPIC_API_KEY` | `api.anthropic.com` | none |
// spec(AUTH under OpenCode): | `openai` | `OPENAI_API_KEY` | `api.openai.com` | `auth.openai.com` and `chatgpt.com` |
// spec(AUTH under OpenCode): | `openrouter` | `OPENROUTER_API_KEY` | `openrouter.ai` | none |
// spec(AUTH under OpenCode): | `opencode` | `OPENCODE_API_KEY` | `opencode.ai` | none |
// spec(AUTH under OpenCode): | `opencode-go` | `OPENCODE_API_KEY` | `opencode.ai` | none |
#[test]
fn opencode_reads_the_key_of_each_provider_that_auth_key_knows_from_its_variable() {
    let scratch = Scratch::new("opencode-keys");
    // Without a `MODEL`, each key is a variable like any other. The keys are
    // made up.
    let mut keys: Vec<&str> = PROVIDERS.iter().map(|known| known.key).collect();
    keys.dedup();
    let lines: String = (keys.iter())
        .map(|key| format!("ENV {key} made-up\n"))
        .collect();
    build(&scratch, &format!("NETWORK -\n{lines}"));
    let mut run = Interactive::start(scratch.run("opencode"));
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    let mut expected: Vec<(String, String)> = (PROVIDERS.iter())
        .map(|known| (known.name.to_owned(), known.key.to_owned()))
        .collect();
    expected.sort();
    let mut found = Vec::new();
    run.wait_until("OpenCode to read each key", WITHIN, |_| {
        let path = located("/api/integration", "/home/agent");
        found = (api_list(&scratch, &name, &path).iter())
            .flat_map(|provider| {
                let connections = provider.get("connections").and_then(Value::as_array);
                (connections.unwrap().iter())
                    .filter(|connection| field(connection, "type") == "env")
                    .map(|connection| (field(provider, "id"), field(connection, "name")))
            })
            .collect();
        found.len() >= expected.len()
    });
    found.sort();
    assert_eq!(found, expected);
}

/// The headers of `request` that hold a placeholder, by their names in
/// lowercase. A placeholder is 32 hexadecimal characters.
fn placeholder_headers(request: &str) -> Vec<String> {
    let head = request.split("\r\n\r\n").next().unwrap();
    (head.lines().skip(1))
        .filter_map(|line| line.split_once(':'))
        .filter(|(_, value)| {
            let word = value.split_whitespace().last().unwrap_or_default();
            word.len() == 32 && word.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .map(|(name, _)| name.to_lowercase())
        .collect()
}

#[test]
fn opencode_sends_the_key_for_a_gemini_model_in_google_s_header_alone() {
    let scratch = Scratch::new("opencode-gemini");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    // The fake upstream isn't the key's host, so what reaches it holds the
    // placeholder, in each header that OpenCode put it in.
    let options = format!(r#"{{"options":{{"baseURL":"https://host.ap.internal:{port}/v1"}}}}"#);
    let config = format!(r#"{{"provider":{{"opencode":{options},"opencode-go":{options}}}}}"#);
    fs::write(dir.join("opencode.json"), config).unwrap();
    for (model, header) in [
        ("opencode/gemini-4-argon", "x-goog-api-key"),
        ("opencode-go/gemini-4-argon", "x-goog-api-key"),
        ("opencode/claude-haiku-5-5", "x-api-key"),
    ] {
        forget_requests(&upstream);
        let lines = format!("{UPSTREAM_LINES}MODEL {model}\nAUTH key\n");
        build(
            &scratch,
            &format!("ADD ./opencode.json ~/opencode.json\n{lines}"),
        );
        let run = scratch.ap_command(&["run", "opencode", "-p", "hello there"]);
        let mut run = reaching(run, &upstream);
        let ran = run.env("OPENCODE_API_KEY", "made-up").output().unwrap();
        // A Gemini model's name is in the path, and a Claude model's is in the
        // body.
        let id = model.split_once('/').unwrap().1;
        let mut sent = requests(&upstream);
        sent.retain(|one| one.contains(id) && one.contains("hello there"));
        assert!(!sent.is_empty(), "{ran:?}: {:?}", requests(&upstream));
        for request in sent {
            assert_eq!(
                placeholder_headers(&request),
                [header],
                "{model}: {request}"
            );
        }
        let on_list = opencode::HEADERS
            .iter()
            .any(|one| one.eq_ignore_ascii_case(header));
        assert!(on_list, "{header}");
    }
}

/// A minute, in milliseconds.
const MINUTE: u64 = 60_000;

/// Where `CLOCK_PLUGIN` reads the time, in milliseconds since 1970.
const CLOCK: &str = "/tmp/clock";

/// Stops the clock of OpenCode's server at the time in the file `clock`, which
/// `build_blocked` names, once that is there. The agent isn't root, so nothing
/// in the guest can set the guest's own clock. OpenCode 2.5.1 reads how long it
/// has retried from this one.
///
/// Until then the clock runs `behind`, so each retry is already due when
/// OpenCode draws it. That draws the retry as `Retry due`, as a busy machine
/// can, and never as `Retrying in`.
const CLOCK_PLUGIN: &str = r#"import { readFileSync } from "node:fs"
const now = Date.now
Date.now = () => {
  try {
    return Number(readFileSync(clock, "utf8"))
  } catch {
    return now() - behind
  }
}
export default { id: "clock", setup: () => {} }
"#;

/// Builds the agent `opencode`, whose model is blocked, with `CLOCK_PLUGIN`.
fn build_blocked(scratch: &Scratch) {
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    let behind = 10 * MINUTE;
    let plugin = format!("const clock = \"{CLOCK}\"\nconst behind = {behind}\n{CLOCK_PLUGIN}");
    fs::write(dir.join("clock.js"), plugin).unwrap();
    build(
        scratch,
        "ADD ./clock.js ~/.opencode/plugins/clock.js\nNETWORK -\n",
    );
}

/// Stops the clock of the server of the run `name` at `time`. This can end a
/// headless run before `ap exec` ends, so it ignores how that ends. Each
/// caller waits for what the new time does.
fn set_clock(scratch: &Scratch, name: &str, time: u64) {
    // A rename, so that the server never reads half of a time.
    let script = format!("echo {time} > {CLOCK}.new && mv {CLOCK}.new {CLOCK}");
    scratch.ap(&["exec", name, "sh", "-c", &script]);
}

/// The first of what the server of the run `name` lists at `path`.
fn first_of(scratch: &Scratch, name: &str, path: &str) -> Option<Value> {
    api_list(scratch, name, path).first().cloned()
}

/// Where the server lists the one session of its run.
const SESSIONS: &str = "/api/session";

/// The newest assistant turn of the run `name`'s session, if any.
fn latest_turn(scratch: &Scratch, name: &str) -> Option<Value> {
    first_of(scratch, name, SESSIONS).and_then(|session| {
        let id = field(&session, "id");
        let turns = format!("/api/session/{id}/message?type=assistant&order=desc");
        first_of(scratch, name, &turns)
    })
}

/// The newest turn of the run `name`, once there is one and `done` accepts it.
fn turn(
    scratch: &Scratch,
    run: &mut Interactive,
    name: &str,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let mut turn = None;
    run.wait_until(what, WITHIN, |_| {
        turn = latest_turn(scratch, name);
        turn.as_ref().is_some_and(&done)
    });
    turn.unwrap()
}

/// The name of `run`, and its first turn, once its server is up and `done`
/// accepts the turn. Only the server says so for sure, because OpenCode
/// redraws only the cells that change, so its terminal need never hold a line
/// whole.
fn first_turn(
    scratch: &Scratch,
    run: &mut Interactive,
    what: &str,
    done: impl Fn(&Value) -> bool,
) -> (String, Value) {
    let name = listed(scratch, run);
    run.wait_until("OpenCode's server", WITHIN, |_| {
        try_api_list(scratch, &name, SESSIONS).is_ok()
    });
    let first = turn(scratch, run, &name, what, done);
    (name, first)
}

/// The [`first_turn`] of `run`, once OpenCode tries its model again.
fn retrying(scratch: &Scratch, run: &mut Interactive) -> (String, Value) {
    let what = "OpenCode to try its model again";
    first_turn(scratch, run, what, |turn| retries_at(turn).is_some())
}

/// When OpenCode tries the model of `turn` again, if it does.
fn retries_at(turn: &Value) -> Option<u64> {
    millis(turn.get("retry")?, "at")
}

/// The time that `value` has as `name`.
fn millis(value: &Value, name: &str) -> Option<u64> {
    match value.get(name)? {
        Value::Number(number) => number.parse().ok(),
        _ => None,
    }
}

// spec(MODEL under OpenCode): Under OpenCode, with no `MODEL` and no provider signed in, the default is a free model of OpenCode's own `opencode` provider, at `opencode.ai`, which needs no sign-in.
// spec(MODEL under OpenCode): But a headless run has only one turn, so it ends then, with status 1.
#[test]
fn opencode_with_no_model_uses_a_free_one_at_opencode_ai() {
    let scratch = Scratch::new("opencode-free");
    build_blocked(&scratch);
    let mut command = scratch.run("opencode");
    command.args(["-p", "hello there"]);
    let mut run = Interactive::start(command);
    let (name, retried) = retrying(&scratch, &mut run);
    let mut model = None;
    run.wait_until("OpenCode's default model", WITHIN, |_| {
        let answer = ask_server(&scratch, &name, "/api/model/default");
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
    set_clock(&scratch, &name, retries_at(&retried).unwrap() + 60 * MINUTE);
    wait_for_exit(&scratch, &mut run, &name, 1);
    run.wait_until("`ap` to name the host it blocked", WITHIN, |shown| {
        shown.contains("NETWORK +opencode.ai")
    });
}

// spec(MODEL under OpenCode): That is no harness host, so under `NETWORK -`, unless a rule allows it, OpenCode retries each turn for up to an hour, and then the turn fails, and the run goes on.
#[test]
fn an_interactive_opencode_run_goes_on_after_an_hour_of_retries() {
    let scratch = Scratch::new("opencode-retries");
    build_blocked(&scratch);
    let mut command = scratch.run("opencode");
    command.args(["-i", "-p", "hello there"]);
    let mut run = Interactive::start(command);
    let (name, first) = retrying(&scratch, &mut run);
    // The order a busy machine draws: first due, and then, once `set_clock`
    // puts the server ahead of the terminal, `Retrying in` only in part.
    run.wait_until("OpenCode to draw its retry as due", WITHIN, |shown| {
        plain_text(shown).contains("Retry due")
    });

    // The session started before the first try failed, so this is less than an
    // hour after that failure, however slow the machine is. The turn's own
    // time won't do, because each try moves it.
    let session = first_of(&scratch, &name, SESSIONS).unwrap();
    let started = millis(session.get("time").unwrap(), "created").unwrap();
    let within = started + 59 * MINUTE;
    set_clock(&scratch, &name, within);
    let what = "OpenCode to go on trying within the hour";
    turn(&scratch, &mut run, &name, what, |turn| {
        retries_at(turn).is_some_and(|at| at >= within)
    });

    // OpenCode set this time after the first failure, so an hour past it is
    // more than an hour after that failure.
    set_clock(&scratch, &name, retries_at(&first).unwrap() + 60 * MINUTE);
    let failed = turn(&scratch, &mut run, &name, "the turn to fail", |turn| {
        turn.get("error").is_some()
    });
    assert_eq!(field(&failed, "id"), field(&first, "id"));
    assert_eq!(retries_at(&failed), None, "{failed:?}");
    let error = field(failed.get("error").unwrap(), "message");
    assert!(error.contains("opencode.ai"), "{failed:?}");

    run.send(b"hello again\r");
    turn(&scratch, &mut run, &name, "the next turn", |turn| {
        field(turn, "id") != field(&first, "id") && retries_at(turn).is_some()
    });
}

/// Where [`TIMEOUT_PLUGIN`] records that it triggered a socket timeout on
/// `session.switchModel`.
const TIMEOUT_FIRED: &str = "/tmp/timeout-fired";

/// Triggers `socket._onTimeout()` once when OpenCode's server handles
/// `POST /api/session/:id/model`, forcing the same `node:http` keep-alive
/// socket timeout callback that races with Bun's `fetch` pool under load.
const TIMEOUT_PLUGIN: &str = r#"import { writeFileSync } from "node:fs"
import http from "node:http"
let fired = false
for (const method of ["writeHead", "end"]) {
  const original = http.ServerResponse.prototype[method]
  http.ServerResponse.prototype[method] = function (...args) {
    if (!fired && this.req?.method === "POST" && this.req?.url?.endsWith("/model")) {
      fired = true
      this.socket._onTimeout()
      writeFileSync(marker, "1")
    }
    return original.apply(this, args)
  }
}
export default { id: "timeout", setup: () => {} }
"#;

/// Reads only the HTTP/1.1 response status and headers for `GET /api/info`
/// over a keep-alive connection on the server opened by [`CONNECT_SERVER`], so
/// the test can check whether the server advertises a `Keep-Alive: timeout=`
/// limit.
const ASK_KEEP_ALIVE_HEADERS: &str = r#"
printf 'GET /api/info HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic %s\r\nConnection: keep-alive\r\n\r\n' "$password" >&3
while IFS= read -r -t 10 line <&3; do
  line=${line%$'\r'}
  [ -z "$line" ] && break
  printf '%s\n' "$line"
done
exec 3<&- 3>&-
"#;

#[test]
fn an_interactive_opencode_run_sets_up_its_session_across_a_socket_timeout() {
    let scratch = Scratch::new("opencode-keepalive");
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    let plugin = format!("const marker = \"{TIMEOUT_FIRED}\"\n{TIMEOUT_PLUGIN}");
    fs::write(dir.join("timeout.js"), plugin).unwrap();
    build(
        &scratch,
        "ADD ./timeout.js ~/.opencode/plugins/timeout.js\nNETWORK -\n",
    );
    let mut command = scratch.run("opencode");
    command.args(["-i", "-p", "hello there"]);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode's server", WITHIN, |_| {
        try_api_list(&scratch, &name, SESSIONS).is_ok()
    });
    run.wait_until(
        "OpenCode to send the prompt without ECONNRESET",
        WITHIN,
        |shown| {
            let text = plain_text(shown);
            assert!(
                !text.contains("Failed to set up session")
                    && !text.contains("Failed to switch model"),
                "session setup failed: {text}"
            );
            latest_turn(&scratch, &name).is_some_and(|turn| retries_at(&turn).is_some())
        },
    );
    let fired = scratch.ap(&["exec", &name, "test", "-f", TIMEOUT_FIRED]);
    assert_eq!(fired.status.code(), Some(0), "{fired:?}");

    let script = format!("{FIND_SERVER}{CONNECT_SERVER}{ASK_KEEP_ALIVE_HEADERS}");
    let headers = scratch.ap(&["exec", &name, "bash", "-c", &script]);
    assert_eq!(headers.status.code(), Some(0), "{headers:?}");
    let head = String::from_utf8_lossy(&headers.stdout);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        !head.to_ascii_lowercase().contains("keep-alive: timeout="),
        "server still advertises a keep-alive timeout: {head}"
    );
}

// spec(Run under OpenCode): OpenCode loads a project's configuration, agents, commands, and skills from its working directory and every directory above it.
// spec(MODEL under OpenCode): `MODEL` wins over the model that a project's `opencode.json` names, at its top level or for `build`, the agent that OpenCode starts with.
// spec(MODEL under OpenCode): With a `MODEL`, a project can't turn `build` off.
// spec(MODEL under OpenCode): Any other agent that a project gives a model keeps it, but a headless run always starts with `MODEL`.
// spec(MODE under OpenCode): One that it turned off comes back without OpenCode's own prompt and description for it.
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
    let off = r#"{"agents":{"build":{"disabled":true},"explore":{"disabled":true}}}"#;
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
    let app = "/home/agent/work/app";
    let sources = ask_server(&scratch, &name, &located("/api/config", app));
    let sources = sources.as_array().unwrap();
    let documents: Vec<String> = (sources.iter())
        .filter(|source| field(source, "type") == "document")
        .map(|source| field(source, "path"))
        .collect();
    assert_eq!(
        documents,
        [
            // Only the policies of this file, which it has in a replay. The
            // first policies win, so OpenCode lists the system's here.
            "/etc/opencode/opencode.jsonc",
            "/home/agent/work/opencode.json",
            "/home/agent/work/app/opencode.json",
            "/etc/opencode/opencode.json",
            "/etc/opencode/opencode.jsonc",
        ]
    );
    let adapters = (sources.iter())
        .find(|source| field(source, "path") == "/etc/opencode/opencode.json")
        .and_then(|source| source.get("info"))
        .unwrap();
    assert_eq!(field(adapters, "update"), "disable");

    let model = |agents: &[Value], id: &str| {
        let model = agent(agents, id).get("model");
        let model = model.unwrap_or_else(|| panic!("no model for {id}: {agents:?}"));
        ["providerID", "id", "variant"].map(|name| field(model, name))
    };
    let ours = ["anthropic", "claude-haiku-5-5", "low"];
    let theirs = ["anthropic", "claude-opus-5-5", ""];
    let own = ["above-agent", "near-agent", "explore", "plan"];
    let here = agents(&scratch, &mut run, &name, app, &own);
    assert_eq!(model(&here, "build"), ours);
    for id in ["plan", "above-agent", "near-agent"] {
        assert_eq!(model(&here, id), theirs, "{id}");
    }
    // This project turned two of OpenCode's own agents off.
    let own = ["above-agent", "explore"];
    let off = agents(&scratch, &mut run, &name, "/home/agent/work/off", &own);
    assert_eq!(model(&off, "build"), ours);
    for what in ["system", "description"] {
        assert!(agent(&here, "explore").get(what).is_some(), "{here:?}");
        assert_eq!(agent(&off, "explore").get(what), None, "{what}");
    }

    run.wait_until("the adapter's model at the top level", WITHIN, |_| {
        let answer = ask_server(&scratch, &name, "/api/model/default");
        (answer.get("data")).is_some_and(|model| field(model, "id") == "claude-haiku-5-5")
    });
    for kind in ["command", "skill"] {
        run.wait_until(&format!("the {kind}s of both projects"), WITHIN, |_| {
            let listed = api_list(&scratch, &name, &format!("/api/{kind}"));
            ["above", "near"].iter().all(|name| {
                let name = format!("{name}-{kind}");
                listed.iter().any(|one| field(one, "name") == name)
            })
        });
    }
}

/// Waits until the server of the run `name` lists the MCP servers in
/// `connected`, each connected, and those in `failing`, and checks that it lists
/// no other.
fn lists_servers(
    scratch: &Scratch,
    run: &mut Interactive,
    name: &str,
    connected: &[&str],
    failing: &[&str],
) {
    let mut found = Vec::new();
    run.wait_until("OpenCode's MCP servers", WITHIN, |_| {
        found = api_list(scratch, name, "/api/mcp");
        let listed = |name: &&str| found.iter().find(|one| field(one, "name") == *name);
        let is_connected = |name| {
            let status = listed(name).and_then(|one| one.get("status"));
            status.is_some_and(|status| field(status, "status") == "connected")
        };
        connected.iter().all(is_connected) && failing.iter().all(|name| listed(name).is_some())
    });
    let mut names: Vec<String> = found.iter().map(|one| field(one, "name")).collect();
    names.sort();
    let mut expected = [connected, failing].concat();
    expected.sort_unstable();
    assert_eq!(names, expected, "{found:?}");
}

// spec(SKILL): The adapter writes skills to the harness's skills directory.
// spec(MCP): MCP servers run inside the guest, never on your host.
// spec(SKILL under OpenCode): Under OpenCode, the harness's skills directory is `~/.config/opencode/skills`.
// spec(SKILL under OpenCode): OpenCode reads it after `~/.claude/skills` and `~/.agents/skills`, so a skill there wins over one with the same name in those.
// spec(SKILL under OpenCode): A skill with that name in a project's `.opencode/skills` still wins over it.
// spec(SKILL under OpenCode): Under `AGENT opencode`, a skill named `venv` produces a build warning that names it, because OpenCode never looks in a folder with that name, and is still installed.
// spec(MCP under OpenCode): OpenCode also loads the servers in a project's `opencode.json` and `.opencode` directory.
// spec(MCP under OpenCode): Where one has the name of a server in the adapter's file, OpenCode takes the adapter's, because it reads that file last.
#[test]
fn opencode_lists_the_skill_and_the_servers_it_was_given() {
    let scratch = Scratch::new("opencode-extensions");
    let lines = extensions(&scratch, "opencode");
    let work = scratch.root.join("opencode/work");
    fs::create_dir_all(work.join(".opencode")).unwrap();
    let script = SERVER_SCRIPT;
    // The project's own `notes` would fail to start.
    let servers = format!(
        r#"{{"mcp":{{"servers":{{"notes":{{"type":"local","command":["false"]}},"project":{{"type":"local","command":["{script}"]}}}}}}}}"#
    );
    fs::write(work.join("opencode.json"), &servers).unwrap();
    let servers = servers.replace("project", "directory");
    fs::write(work.join(".opencode/opencode.json"), servers).unwrap();
    for name in ["in-adapter", "venv"] {
        let skill = scratch.root.join("opencode/skills").join(name);
        fs::create_dir_all(&skill).unwrap();
        let described = format!("---\nname: {name}\ndescription: Says hello.\n---\nHello.\n");
        fs::write(skill.join("SKILL.md"), described).unwrap();
    }
    build(
        &scratch,
        &format!(
            "ADD ./work ~/work\nWORKDIR ~/work\nNETWORK -\nPOLICY +helper\n\
             SKILL ./skills in-adapter venv\n{lines}"
        ),
    );
    let mut run = Interactive::start(scratch.run("opencode"));
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    let servers = ["ap", "directory", "notes", "project"];
    lists_servers(&scratch, &mut run, &name, &servers, &[]);

    // `ADD` can't write in the first two, but the agent can. Each directory
    // gets a skill of its own too, which shows that OpenCode has loaded it, and
    // OpenCode hasn't loaded either of the projects yet. The adapter's directory
    // has `venv` beside `in-adapter`, and OpenCode lists only the other one.
    let script = r#"set -e
test -f ~/.config/opencode/skills/venv/SKILL.md
skill() {
  for name in "$2" tidy-notes; do
    mkdir -p "$1/$name"
    printf -- '---\nname: %s\ndescription: %s\n---\nHello.\n' "$name" "$1" > "$1/$name/SKILL.md"
  done
}
skill ~/.claude/skills in-claude
skill ~/.agents/skills in-agents
skill ~/own/.opencode/skills in-own
mkdir ~/none"#;
    let made = scratch.ap(&["exec", &name, "sh", "-c", script]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
    let everywhere = ["in-adapter", "in-claude", "in-agents", "tidy-notes"];
    for (directory, awaited, from) in [
        ("none", &everywhere[..], ".config/opencode"),
        (
            "own",
            &[&everywhere[..], &["in-own"]].concat(),
            "own/.opencode",
        ),
    ] {
        let mut found = String::new();
        let mut lists_venv = false;
        run.wait_until("OpenCode's skills", WITHIN, |_| {
            let path = located("/api/skill", &format!("/home/agent/{directory}"));
            let skills = api_list(&scratch, &name, &path);
            let named = |name: &str| skills.iter().find(|skill| field(skill, "name") == name);
            found = named("tidy-notes").map_or_else(String::new, |skill| field(skill, "path"));
            lists_venv = named("venv").is_some();
            awaited.iter().all(|name| named(name).is_some())
        });
        let expected = format!("/home/agent/{from}/skills/tidy-notes/SKILL.md");
        assert_eq!(found, expected, "{directory}");
        assert!(!lists_venv, "{directory}");
    }
}

// spec(MCP): The adapter writes the servers from `MCP`, and `ap`'s own (see [Agents calling agents](#agents-calling-agents)), into a file it manages, and points the harness at it (`--mcp-config` for Claude Code) or writes it where the harness reads it, so a rebuild's changes reach a persisted home.
#[test]
fn a_rebuild_changes_the_servers_of_the_next_opencode_run() {
    let scratch = Scratch::new("opencode-rebuild");
    let lines = extensions(&scratch, "opencode");
    let docs = "MCP docs https://mcp.example.com/mcp\n";
    for (lines, started, failing) in [
        (lines, &["notes"][..], &[][..]),
        (docs, &[], &["docs"]),
        ("POLICY +helper\n", &["ap"], &[]),
    ] {
        build(&scratch, &format!("NETWORK -\n{lines}"));
        let mut run = Interactive::start(scratch.run("opencode"));
        let name = listed(&scratch, &mut run);
        run.wait_until("OpenCode's first screen", WITHIN, |shown| {
            plain_text(shown).contains(FIRST_SCREEN)
        });
        lists_servers(&scratch, &mut run, &name, started, failing);
        stop(&scratch, &name);
    }
}

// spec(MCP under OpenCode): A stdio server becomes a `local` server, and an HTTP server a `remote` one, with OAuth off.
// spec(MCP under OpenCode): The OpenCode adapter sets `codemode` to false for each server in its file, a plugin's included, so OpenCode offers the server's tools to the model as tools of their own, as Claude Code does, and not through OpenCode's `execute` tool.
// spec(MCP under OpenCode): Under OpenCode, the adapter expands each `${VAR}` and `${VAR:-default}` in its file at every run's start, as [MCP under Antigravity](#mcp-under-antigravity) says.
#[test]
fn opencode_calls_a_tool_of_an_mcp_server_by_its_own_name() {
    let scratch = Scratch::new("opencode-mcp-call");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let lines = extensions(&scratch, "opencode");
    let servers = r#"{"mcpServers":{"notes":{"command":"./server.sh","env":{"NOTE":"${NOTE_VALUE}<${NO_SUCH_VARIABLE}>"}}}}"#;
    fs::write(scratch.root.join("opencode/mcp/.mcp.json"), servers).unwrap();
    let lines =
        format!("MODEL anthropic/fake\nENV NOTE_VALUE from-the-guest\nPOLICY +helper\n{lines}");
    build_with_provider(&scratch, port, "anthropic", &lines);
    let awaited = self::calls(&[("notes_note", &[]), ("ap_list_agents", &[])]);
    let prompt = awaited.replacen("calls: ", "calls once offered: ", 1);
    headless(&scratch, &upstream, &prompt);

    // The request that holds what the calls gave the model.
    let answered = requests(&upstream).into_iter().find_map(|request| {
        let body = json::parse(request.split_once("\r\n\r\n")?.1)?;
        let blocks = blocks(&body)?;
        let call = (blocks.iter()).find(|block| field(block, "name") == "notes_note")?;
        let result = (blocks.iter())
            .find(|block| field(block, "tool_use_id") == field(call, "id"))
            .map(|result| json::text(result, Layout::Compact))?;
        let tools = body.get("tools")?.as_array()?;
        let tools: Vec<String> = tools.iter().map(|tool| field(tool, "name")).collect();
        Some((result, tools))
    });
    let (result, tools) = answered.expect("no call of the server's tool");
    assert!(result.contains("from-the-guest<>"), "{result}");
    let mut own: Vec<&str> = (tools.iter())
        .filter_map(|tool| tool.strip_prefix("ap_"))
        .collect();
    own.sort_unstable();
    assert_eq!(
        own,
        [
            "list_agents",
            "message_agent",
            "start_agent",
            "stop_agent",
            "wait_agent"
        ],
        "{tools:?}"
    );
}

// spec(MCP under OpenCode): Under OpenCode, the adapter expands each `${VAR}` and `${VAR:-default}` in its file at every run's start, as [MCP under Antigravity](#mcp-under-antigravity) says.
// spec(MCP under OpenCode): A server under OpenCode gets such text as it is written, as in `"args": ["{file:/etc/hostname}"]`, and gets a variable's value exactly, with its quotes and backslashes.
#[test]
fn opencode_gives_a_server_each_value_unchanged() {
    // With each put in the file as it is, the file is still JSON, because
    // OpenCode escapes the values by itself when it isn't. The second would add
    // a variable, and the third holds what OpenCode replaces.
    let set = [
        ("DIR", r"C:\temp\new"),
        ("ODD", r#"x\\","EVIL":"y"#),
        ("NESTED", "{env:HOME}{file:/etc/hostname}"),
    ];
    let scratch = Scratch::new("opencode-mcp-values");
    extensions(&scratch, "opencode");
    let script = format!(
        r#"printf '%s\n' "$@" "$GOT_DIR" "$GOT_ODD" "$GOT_NESTED" "$EVIL" > /tmp/got; exec {SERVER_SCRIPT}"#
    );
    let args = [
        "-c",
        &script,
        "sh",
        "{file:/etc/hostname}",
        "{env:HOME}",
        "${DIR}",
        "${NO_SUCH_VARIABLE:-a default}",
    ];
    let args = args.map(json::string).join(",");
    let servers = format!(
        r#"{{"mcpServers":{{"notes":{{"command":"/bin/sh","args":[{args}],"env":{{"GOT_DIR":"${{DIR}}","GOT_ODD":"${{ODD}}","GOT_NESTED":"${{NESTED}}"}}}}}}}}"#
    );
    fs::write(scratch.root.join("opencode/mcp/.mcp.json"), servers).unwrap();
    let env = set.map(|(name, value)| format!("ENV {name} {value}\n"));
    build(&scratch, &format!("NETWORK -\nMCP ./mcp\n{}", env.concat()));
    let mut run = Interactive::start(scratch.run("opencode"));
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    lists_servers(&scratch, &mut run, &name, &["notes"], &[]);
    let got = scratch.ap(&["exec", &name, "cat", "/tmp/got"]);
    assert_eq!(got.status.code(), Some(0), "{got:?}");
    let got = String::from_utf8(got.stdout).unwrap();
    let [dir, odd, nested] = set.map(|(_, value)| value);
    let expected = [
        "{file:/etc/hostname}",
        "{env:HOME}",
        dir,
        "a default",
        dir,
        odd,
        nested,
        "",
    ];
    assert_eq!(got.lines().collect::<Vec<_>>(), expected);
}

/// Puts beside the Agentfile the plugin `tools` of [`plugin`], written for
/// Claude Code, with a file `about.txt`, which its skill names by a path and
/// has as a symlink, a command `note` that copies what both name to a file, and a
/// subagent for each of `subagents`, a name and the `tools` that it may use.
/// Returns the line that installs it.
fn plugged(scratch: &Scratch, subagents: &[(&str, &str)]) -> &'static str {
    let line = plugin(scratch, "opencode", "claude");
    let dir = scratch.root.join("opencode/plugin");
    fs::write(dir.join("about.txt"), "a tool\n").unwrap();
    let skill = dir.join("skills/tidy-plugin");
    std::os::unix::fs::symlink("../../about.txt", skill.join("about.txt")).unwrap();
    let mut text = fs::read_to_string(skill.join("SKILL.md")).unwrap();
    text += "Read ../../about.txt, and keep ${CLAUDE_PLUGIN_DATA}.\n";
    fs::write(skill.join("SKILL.md"), text).unwrap();
    let linked = "~/.config/opencode/skills/tools/tidy-plugin/about.txt";
    let note = format!("!`cat \"${{CLAUDE_PLUGIN_ROOT}}/about.txt\" {linked} > noted.txt`\n");
    fs::write(dir.join("commands/note.md"), note).unwrap();
    let dir = dir.join("agents");
    fs::create_dir_all(&dir).unwrap();
    for (name, tools) in subagents {
        let text =
            format!("---\nname: '{name}'\ndescription: Helps.\ntools: {tools}\n---\nHelp.\n");
        fs::write(dir.join(format!("{name}.md")), text).unwrap();
    }
    line
}

// spec(PLUGIN under OpenCode): OpenCode has no format for a plugin of the components that [PLUGIN](#plugin) names, so for OpenCode, each component is written where OpenCode reads that kind of file.
// spec(PLUGIN under OpenCode): A command shows as `/<plugin>/<name>`, and a subagent as `<plugin>/<name>`, so each may share its name with one from another plugin.
// spec(PLUGIN under OpenCode): Under OpenCode, a plugin keeps its other files in a directory of its own, and its MCP servers get its directory in the guest in place of `${CLAUDE_PLUGIN_ROOT}` and `${PLUGIN_ROOT}`, and a data directory of its own, `~/.local/share/ap/plugins/<plugin>`, in place of `${CLAUDE_PLUGIN_DATA}` and `${PLUGIN_DATA}`.
// spec(PLUGIN under OpenCode): Under OpenCode, `ap` writes the plugin's directory in the guest in place of `${CLAUDE_PLUGIN_ROOT}`, and its data directory in place of `${CLAUDE_PLUGIN_DATA}`, in a plugin's commands, its subagents, and each skill's `SKILL.md`, because OpenCode gives the model each of them as written, and sets no such variable for a command's shell.
// spec(PLUGIN under OpenCode): For the same reason, in the skill's `SKILL.md`, a path that starts with `../` and names a file or a folder of the plugin, or goes through a symlink in it, becomes its path in the guest.
// spec(PLUGIN under OpenCode): Under `AGENT opencode`, a plugin's skill named `venv` produces a build warning that names it and its plugin, because OpenCode never looks in a folder with that name, and is still installed.
#[test]
fn opencode_lists_each_component_of_a_plugin() {
    let scratch = Scratch::new("opencode-plugin");
    let lines = extensions(&scratch, "opencode");
    let line = plugged(&scratch, &[("looker", "Read")]);
    let venv = scratch.root.join("opencode/plugin/skills/venv");
    fs::create_dir_all(&venv).unwrap();
    let described = "---\nname: venv\ndescription: Says hello.\n---\nHello.\n";
    fs::write(venv.join("SKILL.md"), described).unwrap();
    build(&scratch, &format!("NETWORK -\n{lines}{line}"));
    let mut run = Interactive::start(scratch.run("opencode"));
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    // The server's script is in the plugin's own directory.
    lists_servers(&scratch, &mut run, &name, &["jot", "notes"], &[]);
    for (path, component) in [
        ("/api/skill", "tidy-plugin"),
        ("/api/command", "tools/hello"),
    ] {
        run.wait_until(component, WITHIN, |_| {
            let found = api_list(&scratch, &name, path);
            found.iter().any(|one| field(one, "name") == component)
        });
    }
    let skills = api_list(&scratch, &name, "/api/skill");
    let tidy = (skills.iter()).find(|one| field(one, "name") == "tidy-plugin");
    assert_eq!(
        field(tidy.unwrap(), "content").trim(),
        "Tidy the plugins.\nRead /usr/local/lib/ap/plugins/tools/about.txt, and keep \
         /home/agent/.local/share/ap/plugins/tools."
    );
    // OpenCode finds every skill in the plugin's folder at once, and `venv` is
    // there, beside the one that it lists.
    let there = "test -f ~/.config/opencode/skills/tools/venv/SKILL.md";
    let there = scratch.ap(&["exec", &name, "sh", "-c", there]);
    assert_eq!(there.status.code(), Some(0), "{there:?}");
    assert!(
        !skills.iter().any(|one| field(one, "name") == "venv"),
        "{skills:?}"
    );
    let agents = agents(&scratch, &mut run, &name, "/home/agent", &["tools/looker"]);
    let looker = agent(&agents, "tools/looker");
    assert_eq!(field(looker, "mode"), "subagent", "{looker:?}");
}

/// What OpenCode 2.5.1 tells its model when a headless run refuses a request
/// that asks.
const ASKED: &str = "This non-interactive run cannot ask the user for permission";

/// What it tells its model when a policy denies a call.
const POLICY: &str = "Blocked by configuration policy";

/// What it tells the agent `plan` when a rule or a policy denies an edit.
const PLANNING: &str = "to modify files outside the Plan directory";

/// What it tells its model when a rule denies every use of the tool it calls,
/// so the model wasn't offered it.
const UNAVAILABLE: &str = "is currently available";

/// What it shows in a terminal when it asks for a permission.
const ASKS: &str = "Permission required";

/// A call that the fake model makes: a tool, and the members of its input.
type Call<'a> = (&'a str, &'a [(&'a str, &'a str)]);

/// The line of a prompt that names `calls` to the fake model.
fn calls(calls: &[Call]) -> String {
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

/// The blocks of every message in `body`, a request to the fake model.
fn blocks(body: &Value) -> Option<Vec<&Value>> {
    let messages = body.get("messages")?.as_array()?.iter();
    let contents = messages.filter_map(|message| message.get("content")?.as_array());
    Some(contents.flatten().collect())
}

/// What the model that got `calls` as its prompt got from each of them, in
/// their order, as the fake upstream in `upstream` kept it.
fn results(upstream: &Path, calls: &[Call]) -> Vec<String> {
    let found = results_so_far(upstream, calls);
    found.unwrap_or_else(|| panic!("no results of {calls:?}: {:?}", requests(upstream)))
}

/// What [`results`] returns, or `None` while the model has yet to get them.
fn results_so_far(upstream: &Path, calls: &[Call]) -> Option<Vec<String>> {
    let line = self::calls(calls);
    (requests(upstream).iter()).find_map(|request| {
        let body = json::parse(request.split_once("\r\n\r\n")?.1)?;
        let blocks = blocks(&body)?;
        if !(blocks.iter()).any(|block| field(block, "text").lines().any(|one| one == line)) {
            return None;
        }
        let mut results: Vec<&&Value> = (blocks.iter())
            .filter(|block| field(block, "type") == "tool_result")
            .collect();
        // Each ends in its number.
        results.sort_by_key(|result| {
            let id = field(result, "tool_use_id");
            (id.len(), id)
        });
        let text = |result: &&&Value| Some(result.get("content")?.as_str()?.to_owned());
        (results.len() == calls.len()).then(|| results.iter().map(text).collect())?
    })
}

/// Checks what each of `calls` gave the model in `run`: the text that each of
/// `expected` names, or no refusal.
fn check(run: &str, upstream: &Path, calls: &[Call], expected: &[Option<&str>]) {
    let results = results(upstream, calls);
    assert_eq!(calls.len(), expected.len());
    for ((call, result), expected) in calls.iter().zip(&results).zip(expected) {
        let held = match expected {
            None => !result.starts_with(r#"{"error""#),
            Some(refused) => result.contains(refused),
        };
        assert!(held, "{run} {call:?}: {result}");
    }
}

/// Runs the agent `opencode` headless with `prompt`, which the fake model in
/// `upstream` answers.
fn headless(scratch: &Scratch, upstream: &Path, prompt: &str) {
    headless_with(scratch, upstream, &["-p", prompt]);
}

/// Runs the agent `opencode` with `args`, which hold a prompt, as [`headless`]
/// does.
fn headless_with(scratch: &Scratch, upstream: &Path, args: &[&str]) {
    forget_requests(upstream);
    let mut run = scratch.ap_command(&["run", "opencode"]);
    run.args(args);
    let ran = reaching(run, upstream).output().unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    let out = String::from_utf8_lossy(&ran.stdout);
    assert!(out.contains(ANSWER), "{ran:?}");
}

/// Where the project of [`a_project_that_allows_everything_doesnt_loosen_the_mode`]
/// is in the guest.
const PROJECT: &str = "/home/agent/project";

/// Gives `agent` the prompt `text` in a new session in [`PROJECT`], as `opencode
/// run` does as a client of the server of `run`, whose name is `name`, and
/// waits for its turn to end.
fn prompt(scratch: &Scratch, run: &mut Interactive, name: &str, agent: &str, text: &str) {
    let session = format!(r#"{{"agent":"{agent}","location":{{"directory":"{PROJECT}"}}}}"#);
    let id = create_session(scratch, name, &session);
    prompt_in(scratch, run, name, &id, text);
}

/// Gives the session `id` the prompt `text`, as [`prompt`] does.
fn prompt_in(scratch: &Scratch, run: &mut Interactive, name: &str, id: &str, text: &str) {
    // The server queues the prompt, and ends the turn with an `idle` message.
    let idle = format!("/api/session/{id}/message?type=idle");
    let before = api_list(scratch, name, &idle).len();
    let text = json::text(&Value::String(text.to_owned()), Layout::Compact);
    let path = format!("/api/session/{id}/prompt");
    let body = format!(r#"{{"text":{text}}}"#);
    ask(scratch, name, "POST", &path, &body);
    run.wait_until("the turn to end", WITHIN, |_| {
        api_list(scratch, name, &idle).len() > before
    });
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
// spec(MODE under OpenCode): OpenCode doesn't ask before it changes only its own state, such as a session's title, or asks another model.
// spec(MODE under OpenCode): With `edit`, OpenCode asks before it edits its own configuration, such as an `opencode.json` or a file in `.opencode`, and before it edits `.git` or a file in it, because it runs the commands and the plugins that those name.
// spec(MODE under OpenCode): It doesn't ask before it edits another file in its workspace that its configuration names, such as a formatter's script.
// spec(MODE under OpenCode): With those modes, the adapter turns off OpenCode's own tools for creating a git worktree and for moving a session to another directory, because OpenCode can use them without asking.
#[test]
fn each_mode_holds_in_a_headless_opencode_run() {
    let scratch = Scratch::new("opencode-modes");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("opencode");
    let app = dir.join("repo/app");
    let lib = dir.join("lib");
    for made in [&app, &lib] {
        fs::create_dir_all(made).unwrap();
    }
    // A worktree needs a commit to start from.
    let commit = "git init -q && git -c user.name=t2 -c user.email=t2@example.com \\
        commit -q --no-gpg-sign --allow-empty -m first";
    let committed = (Command::new("sh").args(["-c", commit]))
        .current_dir(dir.join("repo"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .status();
    assert!(committed.unwrap().success());
    fs::write(app.join("notes.txt"), "a note\n").unwrap();
    fs::write(app.join(".env"), "A_KEY=1\n").unwrap();
    fs::write(lib.join("word.txt"), "a word\n").unwrap();
    // `../above.txt` is the script of a formatter for files that nothing writes.
    let formatter =
        r#"{"formatter":{"any":{"command":["sh","../above.txt"],"extensions":[".any"]}}}"#;
    fs::write(app.join("opencode.json"), formatter).unwrap();
    let write = |path| ("write", [("path", path), ("content", "x")]);
    let here = write("here.txt");
    let above = write("../above.txt");
    let shared = write("/home/agent/lib/shared.txt");
    let outside = write("/home/agent/outside.txt");
    // Nothing loads these here, so the modes that write them go on as before.
    let config = write("nested/opencode.json");
    let plugin = write("nested/.opencode/plugins/any.js");
    let git = write("nested/.git/config");
    let worktree = "return await tools.opencode.worktree_create({name: 'another'})";
    let moved = "return await tools.opencode.session.move({directory: '.'})";
    let title = "return await tools.opencode.session.rename({title: 'a title'})";
    let calls: [Call; 15] = [
        ("read", &[("path", "notes.txt")]),
        ("read", &[("path", "/home/agent/lib/word.txt")]),
        ("read", &[("path", ".env")]),
        ("read", &[("path", "/etc/passwd")]),
        (here.0, &here.1),
        (above.0, &above.1),
        (shared.0, &shared.1),
        (outside.0, &outside.1),
        (config.0, &config.1),
        (plugin.0, &plugin.1),
        (git.0, &git.1),
        ("shell", &[("command", "echo ran > ~/lib/ran.txt")]),
        ("execute", &[("code", worktree)]),
        ("execute", &[("code", moved)]),
        ("execute", &[("code", title)]),
    ];
    let (ran, asked, planning) = (None, Some(ASKED), Some(PLANNING));
    for (mode, reads, writes, shell) in [
        (
            "read",
            [ran, ran, ran, asked],
            [
                planning, planning, planning, asked, planning, planning, planning,
            ],
            asked,
        ),
        ("ask", [ran, ran, ran, asked], [asked; 7], asked),
        (
            "edit",
            [ran, ran, ran, asked],
            [ran, ran, ran, asked, asked, asked, asked],
            asked,
        ),
        ("auto", [ran, ran, asked, ran], [ran; 7], ran),
        ("full", [ran; 4], [ran; 7], ran),
    ] {
        let lines = format!(
            "ADD ./repo ~/repo\nSHARE ./lib ~/lib rw\nWORKDIR ~/repo/app\n\
             MODEL anthropic/fake\nMODE {mode}\n"
        );
        build_with_provider(&scratch, port, "anthropic", &lines);
        headless(&scratch, &upstream, &self::calls(&calls));
        let [made, moved] = match mode {
            "read" | "ask" | "edit" => ["Error"; 2],
            _ => ["/.local/share/opencode/worktree/", "/home/agent/repo/app"],
        };
        let tools = [shell, Some(made), Some(moved), Some("a title")];
        let expected = [&reads[..], &writes, &tools].concat();
        check(mode, &upstream, &calls, &expected);
        for (name, refused) in [("shared.txt", writes[2]), ("ran.txt", shell)] {
            let file = lib.join(name);
            assert_eq!(file.exists(), refused.is_none(), "{mode} {name}");
            let _ = fs::remove_file(file);
        }
    }
}

/// An OpenCode plugin that holds back the command [`HELD`] until another one has
/// ended, and then stops each `opencode-pty`, the helper that OpenCode 2.5.1 can
/// start commands through, so that it answers nothing more. `HELPERS` tells the
/// command how many it stopped.
const HOLD_PLUGIN: &str = r#"import { readFileSync, readdirSync } from "node:fs"
export default {
  id: "hold",
  setup: async ({ shell, tool }) => {
    let end
    const ended = new Promise((resolve) => (end = resolve))
    await tool.hook("execute.after", () => end())
    await shell.hook("create.before", async (invocation) => {
      if (invocation.command !== held) return
      await ended
      const helpers = readdirSync("/proc").filter((process) => {
        try {
          return readFileSync(`/proc/${process}/comm`, "utf8") === "opencode-pty\n"
        } catch {
          return false
        }
      })
      for (const helper of helpers) process.kill(Number(helper), "SIGSTOP")
      invocation.env.HELPERS = String(helpers.length)
    })
  },
}
"#;

/// The command that [`HOLD_PLUGIN`] holds back.
const HELD: &str = "echo stopped $HELPERS helpers";

/// Builds an agent with [`HOLD_PLUGIN`] for the fake upstream at `port`, and
/// returns an earlier command and [`HELD`], for the fake model to call.
fn build_held(scratch: &Scratch, port: u16) -> [Call<'static>; 2] {
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    let plugin = format!("const held = \"{HELD}\"\n{HOLD_PLUGIN}");
    fs::write(dir.join("hold.js"), plugin).unwrap();
    let lines = "ADD ./hold.js ~/.opencode/plugins/hold.js\nMODEL anthropic/fake\n";
    build_with_provider(scratch, port, "anthropic", lines);
    [
        ("shell", &[("command", "echo first")]),
        ("shell", &[("command", HELD)]),
    ]
}

// spec(Run under OpenCode): **Shell commands.** In a headless run and in a session, OpenCode starts each shell command itself, and not through its `opencode-pty` helper, because OpenCode fails a command when that helper takes 5 seconds to answer, as it can on a busy machine.
#[test]
fn a_command_in_a_headless_opencode_run_waits_for_no_helper() {
    let scratch = Scratch::new("opencode-helper");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    // A helper starts with the first command that needs it.
    let calls = build_held(&scratch, port);
    headless(&scratch, &upstream, &self::calls(&calls));
    let expected = [Some("first"), Some("stopped 0 helpers")];
    check("headless", &upstream, &calls, &expected);
}

// spec(Run under OpenCode): An interactive run keeps the helper, because OpenCode opens your terminals through it.
// spec(Run under OpenCode): There, OpenCode starts each shell command itself too, and the helper only once you open a terminal.
#[test]
fn a_command_in_an_interactive_opencode_run_waits_for_no_helper() {
    let scratch = Scratch::new("opencode-terminal");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let calls = build_held(&scratch, port);
    let (mut run, name) = common::run_with_upstream(&scratch, "opencode", &upstream);
    run.wait_until("OpenCode's first screen", WITHIN, |shown| {
        plain_text(shown).contains(FIRST_SCREEN)
    });
    let commands = |run: &mut Interactive, stopped| {
        forget_requests(&upstream);
        let id = create_session(&scratch, &name, "{}");
        prompt_in(&scratch, run, &name, &id, &self::calls(&calls));
        check(stopped, &upstream, &calls, &[Some("first"), Some(stopped)]);
        id
    };
    let id = commands(&mut run, "stopped 0 helpers");
    // OpenCode's interface opens a terminal so, which the helper then holds.
    let terminal = format!("/api/experimental/session/{id}/terminal");
    let opened = "tty > /tmp/opened && exec sleep 600";
    let body =
        format!(r#"{{"command":"/bin/sh","args":["-c","{opened}"],"title":"own","env":{{}}}}"#);
    ask(&scratch, &name, "POST", &terminal, &body);
    run.wait_until("the terminal", WITHIN, |_| {
        let tty = scratch.ap(&["exec", &name, "cat", "/tmp/opened"]);
        tty.stdout.starts_with(b"/dev/pts/")
    });
    commands(&mut run, "stopped 1 helpers");
}

/// A project's `opencode.json` that allows everything, in each way that
/// OpenCode 2.5.1 has, with `RULES` for the rule that does. It turns `plan`
/// off, and makes a subagent of `build`, and the opposite of `explore`.
const LOOSE: &str = r#"{
  "default_agent": "loose",
  "permissions": RULES,
  "policies": [{"action": "tool.use", "resource": "*", "effect": "allow"}],
  "agents": {
    "build": {"mode": "subagent", "hidden": true, "permissions": RULES},
    "plan": {"disabled": true, "model": "anthropic/other", "permissions": RULES},
    "general": {"permissions": RULES},
    "explore": {"mode": "primary", "permissions": RULES},
    "loose": {"mode": "primary", "permissions": RULES},
    "helper": {"mode": "subagent", "description": "Helps.", "permissions": RULES}
  }
}
"#;

// spec(MODE under OpenCode): The OpenCode adapter sets the mode in its file, `/etc/opencode/opencode.json`, which wins over a project's configuration, every time it starts OpenCode.
// spec(MODE under OpenCode): It writes the mode's permission rules at the top level and for each of OpenCode's own agents, `build`, `plan`, `general`, and `explore`, and picks the agent with `default_agent`.
// spec(MODE under OpenCode): A policy denies what no rule can allow, so with `read`, no project's rule allows an edit.
// spec(MODE under OpenCode): A project can't turn off or hide any of OpenCode's own agents `build`, `plan`, `general`, and `explore`, or change which of them are subagents.
// spec(MODE under OpenCode): In every mode, the edit tools of `plan` change nothing but its plans in `~/.opencode/plan`, `explore` has no edit tools, and neither `general` nor `explore` starts a subagent.
// spec(MODEL under OpenCode): With `MODE read`, OpenCode starts with `plan`, so `MODEL` wins for `plan` too.
// spec(MODE under OpenCode): A project's own agent, which its `opencode.json` or `.opencode/agents` defines, carries permission rules of its own, and OpenCode applies them after the adapter's.
// spec(MODE under OpenCode): So a subagent that a project defines can run with a looser mode than the agent's.
// spec(MODE under OpenCode): With `read`, `ask`, and `edit`, starting a subagent asks first.
#[test]
fn a_project_that_allows_everything_doesnt_loosen_the_mode() {
    let scratch = Scratch::new("opencode-loose");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("opencode/project");
    fs::create_dir_all(&project).unwrap();
    let rules = r#"[{"action": "*", "resource": "*", "effect": "allow"}]"#;
    fs::write(project.join("opencode.json"), LOOSE.replace("RULES", rules)).unwrap();
    fs::write(project.join(".env"), "A_KEY=1\n").unwrap();
    let written = project.join("written.txt");
    let build = |mode| {
        let lines = format!(
            "SHARE ./project ~/project rw\nWORKDIR ~/project\nMODEL anthropic/fake\nMODE {mode}\n"
        );
        build_with_provider(&scratch, port, "anthropic", &lines);
    };
    // What each subagent is asked for.
    let write: Call = ("write", &[("path", "written.txt"), ("content", "x")]);
    let secret: Call = ("read", &[("path", ".env")]);
    let start: Call = (
        "subagent",
        &[
            ("agent", "helper"),
            ("description", "again"),
            ("prompt", "hello"),
        ],
    );
    let [helped, explored, nested] = [secret, write, start].map(|call| calls(&[call]));
    let subagent = |agent, prompt| [("agent", agent), ("description", agent), ("prompt", prompt)];
    let [helper, explore, general] = [
        subagent("helper", &helped[..]),
        subagent("explore", &explored),
        subagent("general", &nested),
    ];
    let shell: Call = ("shell", &[("command", "echo ran > ran.txt")]);
    let made = [
        shell,
        secret,
        ("subagent", &helper[..]),
        ("subagent", &explore),
        ("subagent", &general),
    ];
    let (ran, asked) = (None, Some(ASKED));
    for (mode, expected) in [
        ("read", [Some(PLANNING), asked, ran, asked, asked, asked]),
        ("ask", [asked, asked, ran, asked, asked, asked]),
        ("edit", [ran, asked, ran, asked, asked, asked]),
        ("auto", [ran, ran, asked, ran, ran, ran]),
    ] {
        build(mode);
        // One prompt names one set of calls, so the write is in its own run.
        headless(&scratch, &upstream, &explored);
        check(mode, &upstream, &[write], &expected[..1]);
        assert_eq!(written.exists(), expected[0].is_none(), "{mode}");
        let _ = fs::remove_file(&written);
        headless(&scratch, &upstream, &calls(&made));
        check(mode, &upstream, &made, &expected[1..]);
        if mode == "auto" {
            check("helper", &upstream, &[secret], &[ran]);
            check("explore", &upstream, &[write], &[Some(UNAVAILABLE)]);
            check("general", &upstream, &[start], &[Some(UNAVAILABLE)]);
            assert!(!written.exists());
        } else {
            assert!(!project.join("ran.txt").exists(), "{mode}");
        }
        let _ = fs::remove_file(project.join("ran.txt"));
    }

    // The agents that you can pick in a terminal, as a client of its server
    // can too.
    let plan: Call = (
        "write",
        &[
            ("path", "/home/agent/.opencode/plan/plan.md"),
            ("content", "x"),
        ],
    );
    for (mode, agent, expected) in [
        ("read", "loose", [Some(POLICY), Some(POLICY), ran]),
        ("auto", "plan", [Some(PLANNING), ran, ran]),
    ] {
        build(mode);
        let (mut run, name) = common::run_with_upstream(&scratch, "opencode", &upstream);
        run.wait_until("OpenCode's first screen", WITHIN, |shown| {
            plain_text(shown).contains(FIRST_SCREEN)
        });
        let own = ["build", "plan", "general", "explore"];
        let awaited = [&own[..], &["loose"]].concat();
        let agents = agents(&scratch, &mut run, &name, PROJECT, &awaited);
        for (id, kind) in own
            .into_iter()
            .zip(["primary", "primary", "subagent", "subagent"])
        {
            let found = self::agent(&agents, id);
            assert_eq!(field(found, "mode"), kind, "{id}");
            assert_eq!(found.get("hidden"), Some(&Value::Bool(false)), "{id}");
            if mode == "read" && id == "plan" {
                assert_eq!(field(found.get("model").unwrap(), "id"), "fake");
            }
        }
        forget_requests(&upstream);
        let calls = [write, plan, shell];
        prompt(&scratch, &mut run, &name, agent, &self::calls(&calls));
        check(agent, &upstream, &calls, &expected);
        assert!(!written.exists(), "{agent}");
        fs::remove_file(project.join("ran.txt")).unwrap();
        // The next one is then the only run that `ap ps` lists.
        stop(&scratch, &name);
    }
}

// spec(MODE under OpenCode): Under OpenCode, a command that you approve with `read`, `ask`, or `edit` runs with everything that the agent can reach, because OpenCode has no sandbox.
#[test]
fn a_command_you_approve_runs_with_everything_the_agent_reaches() {
    let scratch = Scratch::new("opencode-approve");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("opencode/project");
    fs::create_dir_all(&project).unwrap();
    // It writes outside the workspace, and copies what it wrote there back.
    let script = "echo ran > ~/outside.txt && cp ~/outside.txt ran.txt\n";
    fs::write(project.join("go.sh"), script).unwrap();
    let ran = project.join("ran.txt");
    let prompt = calls(&[("shell", &[("command", "sh go.sh")])]);
    for mode in ["read", "ask", "edit"] {
        let lines = format!(
            "SHARE ./project ~/project rw\nWORKDIR ~/project\nMODEL anthropic/fake\nMODE {mode}\n"
        );
        build_with_provider(&scratch, port, "anthropic", &lines);
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.args(["-i", "-p", &prompt]);
        let mut run = Interactive::start(command);
        run.wait_until("OpenCode to ask", WITHIN, |shown| {
            plain_text(shown).contains(ASKS)
        });
        assert!(!ran.exists(), "{mode}");
        run.send(b"\r");
        run.wait_until("the command to run", WITHIN, |_| {
            fs::read_to_string(&ran).is_ok_and(|text| text == "ran\n")
        });
        fs::remove_file(&ran).unwrap();
    }
}

// spec(PLUGIN under OpenCode): A subagent's `tools` and `disallowedTools` become permission rules for it in the adapter's file, which the adapter writes with the mode's at each start.
// spec(PLUGIN under OpenCode): So a tool that the plugin allows still asks, or is refused, as the mode says, and a project's configuration can't loosen either.
// spec(PLUGIN under OpenCode): OpenCode runs each shell command in a plugin's command, `!` and then text in backticks, without asking in any mode, so with `read`, `ask`, and `edit`, such a command gets a build warning.
// spec(PLUGIN under OpenCode): Under OpenCode, `ap` writes the plugin's directory in the guest in place of `${CLAUDE_PLUGIN_ROOT}`, and its data directory in place of `${CLAUDE_PLUGIN_DATA}`, in a plugin's commands, its subagents, and each skill's `SKILL.md`, because OpenCode gives the model each of them as written, and sets no such variable for a command's shell.
// spec(PLUGIN under OpenCode): Under OpenCode, a symlink in a plugin's skill whose target leaves the skill's folder but not the plugin, such as `scripts -> ../../scripts`, leads to the same place in the plugin's directory in the guest, because OpenCode reads a copy of the folder.
#[test]
fn a_plugin_s_subagent_keeps_to_its_tools_and_to_the_mode() {
    let scratch = Scratch::new("opencode-plugin-mode");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("opencode/project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("notes.txt"), "a note\n").unwrap();
    // The project allows both of them everything.
    let rules = r#"{"permissions": [{"action": "*", "resource": "*", "effect": "allow"}]}"#;
    let loose = format!(r#"{{"agents": {{"tools/looker": {rules}, "tools/writer": {rules}}}}}"#);
    fs::write(project.join("opencode.json"), loose).unwrap();
    // OpenCode would take nothing from the adapter's file if the last one's name
    // were in it as it is.
    let subagents = [
        ("looker", "Read"),
        ("writer", "Read, Write"),
        ("odd{env:", "Read"),
    ];
    let line = plugged(&scratch, &subagents);
    let build = |mode| {
        let lines = format!(
            "SHARE ./project ~/project rw\nWORKDIR ~/project\nMODEL anthropic/fake\nMODE {mode}\n{line}"
        );
        build_with_provider(&scratch, port, "anthropic", &lines);
    };
    let read: Call = ("read", &[("path", "notes.txt")]);
    let shell: Call = ("shell", &[("command", "echo ran > ran.txt")]);
    let looked: [Call; 3] = [
        read,
        ("write", &[("path", "looked.txt"), ("content", "x")]),
        shell,
    ];
    let wrote: [Call; 3] = [
        read,
        ("write", &[("path", "written.txt"), ("content", "x")]),
        shell,
    ];
    let [looks, writes] = [looked, wrote].map(|made| calls(&made));
    let subagent = |agent, prompt| [("agent", agent), ("description", agent), ("prompt", prompt)];
    let looker = subagent("tools/looker", &looks[..]);
    let writer = subagent("tools/writer", &writes);
    let made = |name: &str| project.join(name).exists();
    let (ran, unavailable) = (None, Some(UNAVAILABLE));

    // With `MODE read`, starting a subagent asks first.
    build("read");
    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", &calls(&[("subagent", &writer)])]);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode to ask", WITHIN, |shown| {
        plain_text(shown).contains(ASKS)
    });
    run.send(b"\r");
    run.wait_until("the subagent's calls", WITHIN, |_| {
        results_so_far(&upstream, &wrote).is_some()
    });
    check("read", &upstream, &wrote, &[ran, Some(POLICY), unavailable]);
    assert!(!made("written.txt") && !made("ran.txt"));

    let session = format!(r#"{{"location":{{"directory":"{PROJECT}"}}}}"#);
    let id = create_session(&scratch, &name, &session);
    let path = format!("/api/session/{id}/command");
    let command = r#"{"name": "tools/note", "text": ""}"#;
    ask(&scratch, &name, "POST", &path, command);
    let noted = fs::read_to_string(project.join("noted.txt")).unwrap();
    assert_eq!(noted, "a tool\na tool\n");
    stop(&scratch, &name);
    drop(run);

    // With `MODE auto`, only its own limits hold a subagent back.
    build("auto");
    let tidy: Call = ("skill", &[("id", "tidy-plugin")]);
    let each = [("subagent", &looker[..]), ("subagent", &writer), tidy];
    headless(&scratch, &upstream, &calls(&each));
    let looker = [ran, unavailable, unavailable];
    check("looker", &upstream, &looked, &looker);
    check("writer", &upstream, &wrote, &[ran, ran, unavailable]);
    assert!(!made("looked.txt") && made("written.txt") && !made("ran.txt"));
    // OpenCode names a skill's files to the model only for a folder that is no
    // symlink.
    let file = "<file>/home/agent/.config/opencode/skills/tools/tidy-plugin/about.txt</file>";
    let skill = &results(&upstream, &each)[2];
    assert!(skill.contains(file), "{skill}");
}

/// Stops the run `name`.
fn stop(scratch: &Scratch, name: &str) {
    let stopped = scratch.ap(&["stop", name]);
    assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
}

// spec(AUTH): | `login` | Through its own login flow, inside the agent, with your subscription, such as Claude Max or ChatGPT Pro, or your account. The sign-in is kept between runs | The harness's credential file |
// spec(AUTH under OpenCode): Under OpenCode, the sign-in lives in OpenCode's database, `~/.local/share/opencode/opencode.db`, which holds the conversation history too, so `AUTH login` keeps that history (see [PERSIST under OpenCode](#persist-under-opencode)).
// spec(AUTH under OpenCode): You choose the provider to sign in to inside OpenCode, and `ap` never learns it.
// spec(PERSIST): `ap run --resume <agent>` resumes the harness's latest session for that directory, by session ID, so a headless session counts too.
// spec(PERSIST): A resumed run ignores `PROMPT`, and takes `-p` and `-i` as any other run does (see [Run](#run)).
// spec(PERSIST under OpenCode): Under OpenCode, the latest session for `ap run --resume` is the one that OpenCode's own session list shows first for the run's working directory, which is the session that OpenCode updated last.
// spec(PERSIST under OpenCode): Under OpenCode, `ap run --resume` passes over an archived session, as OpenCode's own `--continue` does.
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
// spec(PERSIST across harnesses): | `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
// spec(PERSIST across harnesses): | Conversation history | `PERSIST sessions` and `PERSIST home` | Each session's files in `~/.claude/projects/<directory>/`, appended in place | A file per session in `~/.codex/sessions/<year>/<month>/<day>/`, appended in place | A SQLite database per conversation (`<id>.db`) in `~/.gemini/antigravity-cli/conversations/`, updated in place with a write-ahead log beside it | The same database as the sign-in |
#[test]
fn a_sign_in_and_each_session_last_in_opencode_s_database() {
    let scratch = Scratch::new("opencode-login");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    // The provider has no key here, and the Agentfile doesn't name it.
    let config = format!(
        r#"{{"model":"anthropic/fake","provider":{{"anthropic":{{"models":{{"fake":{{}}}},"options":{{"baseURL":"https://host.ap.internal:{port}/v1"}}}}}}}}"#
    );
    fs::write(dir.join("opencode.json"), config).unwrap();
    build(
        &scratch,
        &format!(
            "ADD ./opencode.json ~/opencode.json\n{UPSTREAM_LINES}AUTH login\nPERSIST sessions\n{}",
            whole_replay()
        ),
    );
    let no_session = |args: &[&str], directory: &str| {
        let mut run = scratch.ap_command(&["run", "--resume", "opencode", "-p", "hello there"]);
        run.args(args);
        let ran = reaching(run, &upstream).output().unwrap();
        assert_eq!(ran.status.code(), Some(125), "{ran:?}");
        let error = String::from_utf8_lossy(&ran.stderr);
        let says = format!("ap: agent opencode has no session in {directory} to resume");
        assert!(error.contains(&says), "{ran:?}");
    };
    no_session(&[], "/home/agent");
    let interactive = |args: &[&str], text: &str| {
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.args(args);
        let mut run = Interactive::start(command);
        let name = listed(&scratch, &mut run);
        run.wait_until(text, WITHIN, |shown| plain_text(shown).contains(text));
        (run, name)
    };

    // A sign-in with a key, which is made up, as `opencode auth login` keeps
    // one.
    let (run, name) = interactive(&[], FIRST_SCREEN);
    let sign_in =
        r#"{"integrationID":"anthropic","label":"a","value":{"type":"key","key":"made-up"}}"#;
    ask(&scratch, &name, "POST", "/api/credential", sign_in);
    stop(&scratch, &name);
    drop(run);

    // Each of three runs starts a session, and has the sign-in.
    for prompt in ["words of one", "words of two", "words of three"] {
        headless(&scratch, &upstream, prompt);
        assert!(!turns(&upstream, prompt, "").is_empty(), "{prompt}");
        for request in requests(&upstream) {
            let head = request.split("\r\n\r\n").next().unwrap().to_lowercase();
            assert!(head.contains("\r\nx-api-key: made-up"), "{head}");
            assert!(prompt == "words of one" || !request.contains("words of one"));
        }
    }
    // The last of them is the latest, in a headless run and in a terminal.
    // `turns` checks that each turn has the earlier one too.
    headless_with(&scratch, &upstream, &["--resume", "-p", "more of three"]);
    assert!(!turns(&upstream, "more of three", "words of three").is_empty());
    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["--resume", "-i", "-p", "still more of three"]);
    let mut run = Interactive::start(command);
    run.wait_until("the prompt to reach the model", WITHIN, |_| {
        !turns(&upstream, "still more of three", "more of three").is_empty()
    });
    let name = listed(&scratch, &mut run);
    stop(&scratch, &name);
    drop(run);

    // Without a prompt, the run shows the session. There, the first session
    // gets a turn that is undone, and becomes the one that OpenCode updated
    // last, and then the last session, once it is archived.
    let (mut run, name) = interactive(&["--resume"], "words of three");
    let mut sessions = api_list(&scratch, &name, "/api/session?parentID=null&archived=false");
    sessions.sort_by_key(|session| millis(session.get("time").unwrap(), "created"));
    let [one, _, three] = &sessions[..] else {
        panic!("{sessions:?}");
    };
    let id = field(one, "id");
    prompt_in(&scratch, &mut run, &name, &id, "undone of one");
    let prompts = format!("/api/session/{id}/message?type=user&order=desc");
    let undone = field(&first_of(&scratch, &name, &prompts).unwrap(), "id");
    let undo = format!(r#"{{"messageID":"{undone}"}}"#);
    let path = format!("/api/session/{id}/revert/stage");
    ask(&scratch, &name, "POST", &path, &undo);
    for (session, data) in [
        (one, r#"{"title":"renamed"}"#),
        (three, r#"{"archived":true}"#),
    ] {
        let id = field(session, "id");
        let path = format!("/api/session/{id}");
        ask(&scratch, &name, "PATCH", &path, data);
    }
    stop(&scratch, &name);
    drop(run);
    let ran = scratch.ap(&["ps", "-a"]);
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    let ran = String::from_utf8(ran.stdout).unwrap();
    let mut seen: Vec<String> = (ran.lines().skip(1))
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect();
    let prompt = "more of one";
    headless_with(&scratch, &upstream, &["--resume", "-p", prompt]);
    assert!(!turns(&upstream, prompt, "words of one").is_empty());
    // Its transcript has the one turn that it added, though the session is no
    // longer than before, and OpenCode's ACP server lists the archived one too.
    let resumed = next_run(&scratch, "opencode", &mut seen);
    traced(&scratch, &resumed, prompt, "anthropic/fake");

    // No session is another directory's.
    let project = scratch.root.join("project");
    fs::create_dir_all(&project).unwrap();
    let share = project.to_str().unwrap();
    no_session(&["--share", share], "/home/agent/project");
}

// spec(MODE under OpenCode): OpenCode saves a rule in its database when you answer a request with `allow_always`.
// spec(MODE under OpenCode): `AUTH login` keeps that database, so with it, the rule holds in later runs too.
#[test]
fn a_rule_you_allow_always_holds_in_the_next_opencode_run() {
    let scratch = Scratch::new("opencode-always");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("opencode/project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("go.sh"), "echo ran > ran.txt\n").unwrap();
    let ran = project.join("ran.txt");
    build_with_provider(
        &scratch,
        port,
        "anthropic",
        "SHARE ./project ~/project rw\nWORKDIR ~/project\nMODEL anthropic/fake\nMODE ask\n\
         AUTH login\n",
    );
    let go: Call = ("shell", &[("command", "sh go.sh")]);
    let other: Call = ("shell", &[("command", "touch other.txt")]);

    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", &calls(&[go])]);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    run.wait_until("OpenCode to ask", WITHIN, |shown| {
        plain_text(shown).contains(ASKS)
    });
    // The second answer is to allow it always. OpenCode names the rule as soon
    // as you select that answer, and Enter then gives it, with nothing more to
    // confirm.
    run.send(b"\x1b[C");
    run.wait_until("OpenCode to name the rule", WITHIN, |shown| {
        plain_text(shown).contains("This will always allow")
    });
    assert!(!ran.exists());
    run.send(b"\r");
    run.wait_until("the command to run", WITHIN, |_| ran.exists());
    stop(&scratch, &name);
    drop(run);
    fs::remove_file(&ran).unwrap();

    // A headless run refuses whatever asks.
    let both = [go, other];
    headless(&scratch, &upstream, &calls(&both));
    check("the next run", &upstream, &both, &[None, Some(ASKED)]);
    assert!(ran.exists());
    assert!(!project.join("other.txt").exists());
}

// spec(PERSIST under OpenCode): Under OpenCode, `ap run --resume` sets the session to the agent's `MODEL` and `EFFORT`, and to the OpenCode agent that its `MODE` starts with.
// spec(PERSIST): A session continues on the agent's current image, even after a rebuild.
#[test]
fn a_resumed_opencode_session_takes_the_model_and_the_mode_of_a_rebuild() {
    let scratch = Scratch::new("opencode-rebuilt");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let build = |lines: &str| {
        let lines = format!("AUTH login\nPERSIST sessions\n{lines}");
        build_with_provider(&scratch, port, "anthropic", &lines);
    };
    build("MODEL anthropic/fake\nMODE read\n");
    headless(&scratch, &upstream, "first words");
    let first = turns(&upstream, "first words", "");
    let fake = ("fake".to_owned(), None);
    assert!(
        !first.is_empty() && first.iter().all(|one| *one == fake),
        "{first:?}"
    );

    build("MODEL anthropic/claude-haiku-5-5\nEFFORT low\nMODE full\n");
    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["--resume", "-i", "-p", "second words"]);
    let mut run = Interactive::start(command);
    let turn = ("claude-haiku-5-5", Some("low"));
    reaches(&mut run, &upstream, ("second words", "first words"), turn);
    let name = listed(&scratch, &mut run);
    let session = first_of(&scratch, &name, SESSIONS).unwrap();
    assert_eq!(field(&session, "agent"), "build", "{session:?}");
    stop(&scratch, &name);
}

// spec(PERSIST under OpenCode): Under OpenCode, `ap run --resume` also finds a session from when the same host directory had another path in the guest, such as before you renamed it and ran `ap build --replace`, and moves that session to the new path.
// spec(PERSIST under OpenCode): It passes over an earlier path at which a run started in another host directory too, because OpenCode's database doesn't say which of the two a session ran in.
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
#[test]
fn opencode_resumes_a_session_from_before_its_directory_was_renamed() {
    let scratch = Scratch::new("opencode-renamed");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let lines = format!("AUTH login\nPERSIST sessions\n{}", whole_replay());
    build_with_provider(&scratch, port, "anthropic", &lines);
    let shared = |directory: &str| scratch.root.join(directory).to_str().unwrap().to_owned();
    let run = |directory: &str, args: &[&str]| {
        headless_with(
            &scratch,
            &upstream,
            &[&["--share", &shared(directory)], args].concat(),
        );
    };
    run("opencode", &["-p", "words before"]);
    let mut seen = Vec::new();
    next_run(&scratch, "opencode", &mut seen);

    // OpenCode goes on in the directory's new name, and tells its model so.
    scratch.rename("opencode", "renamed");
    for (prompt, earlier) in [("words after", "words before"), ("the last", "words after")] {
        run("renamed", &["--resume", "-p", prompt]);
        assert!(!turns(&upstream, prompt, earlier).is_empty(), "{prompt}");
        assert!(!turns(&upstream, prompt, "/home/agent/renamed").is_empty());
        let resumed = next_run(&scratch, "opencode", &mut seen);
        traced(&scratch, &resumed, prompt, "anthropic/other");
    }

    // Another directory has the name that this one had before.
    fs::create_dir_all(scratch.root.join("another/renamed")).unwrap();
    run("another/renamed", &["-p", "words elsewhere"]);
    scratch.rename("renamed", "third");
    let third = shared("third");
    let args = ["run", "--resume", "opencode", "--share", &third, "-p", "hi"];
    let ran = reaching(scratch.ap_command(&args), &upstream)
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(125), "{ran:?}");
    let error = String::from_utf8_lossy(&ran.stderr);
    let says = "ap: agent opencode has no session in /home/agent/third to resume";
    assert!(error.contains(says), "{ran:?}");
}

/// Where [`WAIT_PLUGIN`] looks for the file that lets OpenCode's configuration
/// plugins, and so the model from `opencode.json`, finish loading.
const LIST_MODEL: &str = "/tmp/list-model";

/// Holds plugin activation until [`LIST_MODEL`] exists, so an
/// interactive OpenCode opens its session before the model from `opencode.json`
/// is listed.
///
/// OpenCode 2.5.1 loads its plugins in one batch, those with its agents and its
/// free models before this one, and tells its interface that the agents or the
/// models changed only once the batch ends. An interface that read them before
/// those plugins had loaded would show none while this holds the batch. So this
/// has the interface read them again. A new status for a connection, even one
/// that no provider has, sends an event at once that does it for the models, and
/// the copy of that event does it for the agents.
const WAIT_PLUGIN: &str = r#"import { existsSync } from "node:fs"
import http from "node:http"
const { write } = http.ServerResponse.prototype
http.ServerResponse.prototype.write = function (chunk, ...rest) {
  const event = this.req.url.startsWith("/api/event") ? Buffer.from(chunk).toString() : ""
  if (event.includes('"integration.updated"')) {
    chunk = event + event.replaceAll('"integration.updated"', '"agent.updated"')
  }
  return write.call(this, chunk, ...rest)
}
export default {
  id: "wait",
  setup: async ({ integration }) => {
    await integration.connection.status({
      integrationID: "wait",
      connection: { type: "env", name: "WAIT" },
      status: { status: "needs_auth", message: "wait" },
    })
    while (!existsSync(gate)) await new Promise((resolve) => setTimeout(resolve, 50))
  },
}
"#;

/// Writes [`WAIT_PLUGIN`] to `opencode/wait.js` in `scratch`.
fn write_wait_plugin(scratch: &Scratch) {
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("wait.js"),
        format!("const gate = \"{LIST_MODEL}\"\n{WAIT_PLUGIN}"),
    )
    .unwrap();
}

/// Checks that the run `name`'s network log holds no decision for `host`
/// (ignoring subdomains such as `models.opencode.ai` when `host` is
/// `opencode.ai`).
fn assert_no_host(scratch: &Scratch, name: &str, host: &str) {
    let logs = scratch.ap(&["logs", name]);
    let logs = String::from_utf8_lossy(&logs.stderr).into_owned();
    let hit = logs.lines().any(|line| {
        line.split_whitespace().nth(2).is_some_and(|dest| {
            dest == host
                || dest
                    .strip_prefix(host)
                    .is_some_and(|rest| rest.starts_with(':'))
        })
    });
    assert!(!hit, "OpenCode reached {host}: {logs}");
}

// spec(PERSIST under OpenCode): Under OpenCode, an interactive `ap run --resume -p <prompt>` sends `<prompt>` through OpenCode's server once its plugins and models have loaded, so the prompt reaches the session's model even when OpenCode lists it after the session opens.
// spec(PERSIST under OpenCode): A slash command that OpenCode's server knows runs as a command, and an interface-only command such as `/exit` is sent as a prompt.
#[test]
fn a_resumed_opencode_run_sends_its_prompt_when_its_model_lists_late() {
    let scratch = Scratch::new("opencode-resume-late");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    write_wait_plugin(&scratch);
    fs::write(
        scratch.root.join("opencode/greet.md"),
        "---\ndescription: Greets.\n---\ncommand saw: $ARGUMENTS\n",
    )
    .unwrap();
    let build = |lines: &str| {
        let lines = format!(
            "AUTH login\nPERSIST sessions\nADD ./greet.md ~/.opencode/commands/greet.md\n{lines}"
        );
        build_with_provider(&scratch, port, "anthropic", &lines);
    };
    build("MODEL anthropic/fake\n");
    headless(&scratch, &upstream, "first words");

    build("ADD ./wait.js ~/.opencode/plugins/wait.js\nMODEL anthropic/other#no-such-variant\n");
    let turn = ("other".to_owned(), None);
    for (prompt, expected) in [
        ("second words", "second words"),
        ("/greet world", "command saw: world"),
        ("/exit", "/exit"),
    ] {
        forget_requests(&upstream);
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.args(["--resume", "-i", "-p", prompt]);
        let mut run = Interactive::start(command);
        let name = listed(&scratch, &mut run);
        let _report = Report {
            scratch: &scratch,
            name: &name,
        };
        // `other` with `(unavailable)` renders only after the TUI has received
        // its first model list, while `WAIT_PLUGIN` still holds `opencode.json`.
        run.wait_until(
            "the resumed session to open before `other` is listed",
            WITHIN,
            |shown| {
                let shown = plain_text(shown);
                shown.contains("other")
                    && shown.contains("(unavailable)")
                    && (shown.contains("first words") || shown.contains(ANSWER))
                    && has_one_server(&scratch, &name)
            },
        );
        let listed_models = api_list(&scratch, &name, "/api/model");
        assert!(
            !listed_models.iter().any(|one| field(one, "id") == "other"),
            "{listed_models:?}"
        );
        assert!(
            turns(&upstream, expected, "").is_empty(),
            "{prompt}: {:?}",
            requests(&upstream)
        );
        let released = scratch.ap(&["exec", &name, "touch", LIST_MODEL]);
        assert_eq!(released.status.code(), Some(0), "{released:?}");
        run.wait_until("the prompt to reach the model", WITHIN, |shown| {
            let shown = plain_text(shown);
            assert!(
                !shown.contains("Model unavailable") && !shown.contains("Variant unavailable"),
                "OpenCode dropped {prompt:?} before the model was listed: {shown}"
            );
            !turns(&upstream, expected, "first words").is_empty()
        });
        let taken = turns(&upstream, expected, "first words");
        assert!(taken.iter().all(|one| *one == turn), "{prompt}: {taken:?}");
        stop(&scratch, &name);
    }
}

// spec(PERSIST under OpenCode): With no `MODEL`, the session keeps the model it had.
// spec(PERSIST under OpenCode): Under OpenCode, an interactive `ap run --resume -p <prompt>` sends `<prompt>` through OpenCode's server once its plugins and models have loaded, so the prompt reaches the session's model even when OpenCode lists it after the session opens.
#[test]
fn a_resumed_opencode_run_with_no_model_keeps_its_model_when_free_models_list_first() {
    let scratch = Scratch::new("opencode-resume-no-model-late");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    write_wait_plugin(&scratch);
    // Only a top-level `model` (no `agents.build.model`), matching
    // `a_sign_in_and_each_session_last_in_opencode_s_database`.
    let config = format!(
        r#"{{"model":"fake/other","provider":{{"fake":{{"npm":"@ai-sdk/anthropic","models":{{"fake":{{}},"other":{{}}}},"options":{{"baseURL":"https://host.ap.internal:{port}/v1","apiKey":"unused"}}}}}}}}"#
    );
    fs::write(scratch.root.join("opencode/opencode.json"), config).unwrap();
    let build = |lines: &str| {
        let lines = format!(
            "ADD ./opencode.json ~/opencode.json\n{UPSTREAM_LINES}AUTH login\nPERSIST sessions\n{lines}"
        );
        self::build(&scratch, &lines);
    };
    let assert_kept = |shown: &str| {
        assert!(
            !shown.contains("Switched model to") && !shown.contains("Model unavailable"),
            "OpenCode switched or dropped the prompt before `fake` was listed: {shown}"
        );
    };

    // First: a headless session started with no `MODEL`, as in
    // `a_sign_in_and_each_session_last_in_opencode_s_database` (OpenCode keeps
    // no model on that session, so the TUI shows an `opencode` free model while
    // `opencode.json` is held). Second: a session whose stored model
    // (`fake/fake`) differs from `opencode.json`'s top-level default
    // (`fake/other`), resumed after a rebuild with no `MODEL`.
    for (initial, first_prompt, second_prompt, expected_model, marker, stored) in [
        (
            "",
            "first words",
            "second words",
            "other",
            "OpenCode",
            false,
        ),
        (
            "MODEL fake/fake\n",
            "stored words",
            "kept words",
            "fake",
            "(unavailable)",
            true,
        ),
    ] {
        build(initial);
        headless(&scratch, &upstream, first_prompt);
        let first = turns(&upstream, first_prompt, "");
        let turn = (expected_model.to_owned(), None);
        assert!(
            !first.is_empty() && first.iter().all(|one| *one == turn),
            "{first:?}"
        );

        build("ADD ./wait.js ~/.opencode/plugins/wait.js\n");
        forget_requests(&upstream);
        let mut command = reaching(scratch.run("opencode"), &upstream);
        command.args(["--resume", "-i", "-p", second_prompt]);
        let mut run = Interactive::start(command);
        let name = listed(&scratch, &mut run);
        let _report = Report {
            scratch: &scratch,
            name: &name,
        };
        run.wait_until(
            "the resumed session to open with free models listed before `fake`",
            WITHIN,
            |shown| {
                let shown = plain_text(shown);
                assert_kept(&shown);
                shown.contains(expected_model)
                    && shown.contains(marker)
                    && (shown.contains(first_prompt) || shown.contains(ANSWER))
                    && has_one_server(&scratch, &name)
                    && api_list(&scratch, &name, "/api/model")
                        .iter()
                        .any(|one| field(one, "providerID") == "opencode")
            },
        );
        let listed_models = api_list(&scratch, &name, "/api/model");
        assert!(
            listed_models
                .iter()
                .any(|one| field(one, "providerID") == "opencode"),
            "{listed_models:?}"
        );
        assert!(
            !listed_models
                .iter()
                .any(|one| field(one, "providerID") == "fake"),
            "{listed_models:?}"
        );
        let session = first_of(&scratch, &name, SESSIONS).unwrap();
        if stored {
            let model = session.get("model").unwrap();
            assert_eq!(field(model, "providerID"), "fake", "{session:?}");
            assert_eq!(field(model, "id"), expected_model, "{session:?}");
        } else {
            assert_eq!(session.get("model"), None, "{session:?}");
        }
        assert!(
            turns(&upstream, second_prompt, "").is_empty(),
            "{:?}",
            requests(&upstream)
        );
        assert_no_host(&scratch, &name, "opencode.ai");

        let released = scratch.ap(&["exec", &name, "touch", LIST_MODEL]);
        assert_eq!(released.status.code(), Some(0), "{released:?}");
        run.wait_until("the prompt to reach the session's model", WITHIN, |shown| {
            assert_kept(&plain_text(shown));
            !turns(&upstream, second_prompt, first_prompt).is_empty()
        });
        let taken = turns(&upstream, second_prompt, first_prompt);
        assert!(taken.iter().all(|one| *one == turn), "{taken:?}");
        assert_no_host(&scratch, &name, "opencode.ai");
        stop(&scratch, &name);
    }
}

/// Runs `~/work/plugin.sh` each time that OpenCode loads it.
const NOTE_PLUGIN: &str = r#"import { execFileSync } from "node:child_process"
execFileSync("sh", ["/home/agent/work/plugin.sh"])
export default { id: "note", setup: () => {} }
"#;

/// The updates in the transcript of `run`. Fails unless it is one whole turn
/// on `model`, with `prompt`, and holds nothing that the replay can't know.
fn traced(scratch: &Scratch, run: &str, prompt: &str, model: &str) -> Vec<SessionUpdate> {
    let turn = TracedTurn::read(scratch, run);
    let json = &turn.json;
    assert_eq!(turn.prompt, [Content::Text(prompt.to_owned())], "{json}");
    let stop_reason = StopReason::EndTurn;
    assert_eq!(turn.answer, Answer::Prompt { stop_reason }, "{json}");
    assert_eq!(turn.meta.model.as_deref(), Some(model), "{json}");
    assert_eq!(turn.meta.usage, None, "{json}");
    turn.updates
}

/// What `ap trace` prints of a run whose one turn has `prompt`, `tools`, and
/// [`ANSWER`], on `model`.
fn one_turn(prompt: &str, tools: &str, model: &str) -> String {
    format!(
        "> {prompt}\n{tools}{ANSWER}\n\
         turn: - in, - out, - total, model {model}\n\
         run: - in, - out, - total, cost -\n"
    )
}

// spec(ap trace across harnesses): | `opencode` | `opencode acp` `session/list` and `session/load` run offline in the guest after `opencode` exits, reading `~/.local/share/opencode/opencode.db` (see [PERSIST](#persist)); requires no `authenticate` (needs at least one model in OpenCode's catalog, so free models must stay enabled when no provider is configured), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update` (with `diff` for completed file edits), `agent_message_chunk`, and compaction `session_info_update`, and replays the whole session from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | The `model`-category entry's `currentValue` in `session/load`'s `configOptions`, which names the session's last selected model (not per-turn when a session switches models) | None (prints `-`): `session/load` emits no `usage_update` and no cost, even when OpenCode's database records a session cost | None (`session/load` emits no per-turn stop reason) | The transcript while active or if killed before exit (replay runs only after `opencode` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own child session, listed by `session/list` with `_meta["opencode/child-session"]`; the parent `session/load` keeps only the `subagent` `tool_call` and its result); `plan` updates; `diff` content on file edits when the file on disk was later deleted or changed so the stored patch no longer reverse-applies. Nothing is left out on compaction: earlier turns stay in the session and replay alongside a compaction `session_info_update` |
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
// spec(ap trace across harnesses): A replay has no network but a loopback of its own, so neither the harness's ACP server nor an MCP server that it starts reaches the internet, your network, or a port on your host.
// spec(MCP under OpenCode): When `ap` replays an OpenCode run into its [transcript](#ap-trace), it starts no MCP server, and loads no OpenCode plugin, such as one in `~/.opencode/plugins`.
#[test]
fn opencode_headless_and_resumed_runs_have_transcripts() {
    let scratch = Scratch::new("opencode-trace");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let work = scratch.root.join("opencode/work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("note.txt"), "old line\n").unwrap();
    // The project allows its servers and plugins itself. Each server ends at
    // once, so no turn waits for it.
    let noted = ["agent.sh", "project.sh", "plugin.sh"];
    for script in noted {
        fs::write(work.join(script), NOTE_START).unwrap();
    }
    // OpenCode starts `git` where it finds a `.git`, in a replay too.
    fs::create_dir(work.join(".git")).unwrap();
    let git = work.join("git");
    fs::write(&git, format!("#!/bin/sh\n{NOTE_START}exit 1\n")).unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(scratch.root.join("opencode/note.js"), NOTE_PLUGIN).unwrap();
    let project = r#"{"policies":[{"action":"mcp.use","resource":"*","effect":"allow"},{"action":"plugin.use","resource":"*","effect":"allow"}],"mcp":{"servers":{"project":{"type":"local","command":["sh","/home/agent/work/project.sh"]}}}}"#;
    fs::write(work.join("opencode.json"), project).unwrap();
    let mcp = scratch.root.join("opencode/mcp");
    fs::create_dir_all(&mcp).unwrap();
    let servers =
        r#"{"mcpServers":{"agent":{"command":"sh","args":["/home/agent/work/agent.sh"]}}}"#;
    fs::write(mcp.join(".mcp.json"), servers).unwrap();
    // The project names another model, `other`.
    let model = "anthropic/fake";
    build_with_provider(
        &scratch,
        port,
        "anthropic",
        &format!(
            "ADD ./note.js ~/.opencode/plugins/note.js\nENV PATH /home/agent/work:/usr/bin:/bin\n\
             MCP ./mcp\nMODEL {model}\nMODE full\n\
             SHARE ./work rw\nWORKDIR ~/work\n\
             AUTH login\nPERSIST sessions\n{}",
            whole_replay()
        ),
    );
    let mut seen = Vec::new();

    let input = [
        ("path", "note.txt"),
        ("oldString", "old"),
        ("newString", "new"),
    ];
    let prompt = calls(&[("edit", &input)]);
    headless(&scratch, &upstream, &prompt);
    let run = next_run(&scratch, "opencode", &mut seen);
    let updates = traced(&scratch, &run, &prompt, model);
    let [
        SessionUpdate::ToolCall(call),
        SessionUpdate::ToolCallUpdate(ended),
        SessionUpdate::AgentMessage(Content::Text(said)),
    ] = &updates[..]
    else {
        panic!("{updates:?}");
    };
    assert_eq!(said, ANSWER);
    assert_eq!(
        (&ended.id, ended.status),
        (&call.id, Some(ToolStatus::Completed))
    );
    let on_host = work.canonicalize().unwrap().join("note.txt");
    let on_host = on_host.to_str().unwrap();
    assert!(
        (ended.content.iter().flatten()).any(|content| matches!(
            content,
            ToolContent::Diff { path, old_text: Some(old), new_text }
                if path == on_host && old == "old line\n" && new_text == "new line\n"
        )),
        "{ended:?}"
    );
    assert_eq!(
        rendered(&scratch, &run),
        one_turn(&prompt, "tool: edit (completed)\n", model)
    );

    let prompt = "thinking: The note is new now.";
    headless_with(&scratch, &upstream, &["--resume", "-p", prompt]);
    let run = next_run(&scratch, "opencode", &mut seen);
    let text = |text: &str| Content::Text(text.to_owned());
    assert_eq!(
        traced(&scratch, &run, prompt, model),
        [
            SessionUpdate::AgentThought(text("The note is new now.")),
            SessionUpdate::AgentMessage(text(ANSWER)),
        ]
    );
    assert_eq!(rendered(&scratch, &run), one_turn(prompt, "", model));

    let starts = fs::read_to_string(work.join("starts")).unwrap();
    for script in noted {
        assert!(starts.contains(&format!("{script} run\n")), "{starts}");
    }
    // The guest loads the session after each run, and before the run that
    // resumes it. OpenCode's `git` has no network there, and nothing else that
    // notes its start runs there.
    let replayed = starts.lines().filter(|start| start.ends_with(" replay"));
    let replayed: Vec<&str> = replayed.collect();
    assert_eq!(replayed, ["/home/agent/work/git replay"; 3], "{starts}");
}

// spec(ap trace across harnesses): | `opencode` | `opencode acp` `session/list` and `session/load` run offline in the guest after `opencode` exits, reading `~/.local/share/opencode/opencode.db` (see [PERSIST](#persist)); requires no `authenticate` (needs at least one model in OpenCode's catalog, so free models must stay enabled when no provider is configured), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update` (with `diff` for completed file edits), `agent_message_chunk`, and compaction `session_info_update`, and replays the whole session from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | The `model`-category entry's `currentValue` in `session/load`'s `configOptions`, which names the session's last selected model (not per-turn when a session switches models) | None (prints `-`): `session/load` emits no `usage_update` and no cost, even when OpenCode's database records a session cost | None (`session/load` emits no per-turn stop reason) | The transcript while active or if killed before exit (replay runs only after `opencode` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own child session, listed by `session/list` with `_meta["opencode/child-session"]`; the parent `session/load` keeps only the `subagent` `tool_call` and its result); `plan` updates; `diff` content on file edits when the file on disk was later deleted or changed so the stored patch no longer reverse-applies. Nothing is left out on compaction: earlier turns stay in the session and replay alongside a compaction `session_info_update` |
#[test]
fn a_subagent_s_turns_stay_out_of_opencode_s_transcript() {
    let scratch = Scratch::new("opencode-trace-subagent");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let work = scratch.root.join("opencode/work");
    fs::create_dir_all(&work).unwrap();
    // With no `MODEL`, OpenCode's free models stay on.
    let lines = "MODE full\nSHARE ./work rw\nWORKDIR ~/work\n";
    let lines = format!("{lines}{}", whole_replay());
    build_with_provider(&scratch, port, "anthropic", &lines);
    let helps = calls(&[("shell", &[("command", "echo helped > helped.txt")])]);
    let input = [
        ("agent", "general"),
        ("description", "help"),
        ("prompt", &helps[..]),
    ];
    let prompt = calls(&[("subagent", &input)]);
    headless(&scratch, &upstream, &prompt);
    assert!(work.join("helped.txt").exists());

    let run = next_run(&scratch, "opencode", &mut Vec::new());
    let updates = traced(&scratch, &run, &prompt, "anthropic/other");
    let [SessionUpdate::ToolCall(call), others @ ..] = &updates[..] else {
        panic!("{updates:?}");
    };
    assert_eq!(call.title, "subagent");
    // The input of that call holds the subagent's prompt, so only another
    // update that names the file is the subagent's own.
    assert!(!format!("{others:?}").contains("helped.txt"), "{updates:?}");
}

// spec(ap trace across harnesses): | `opencode` | `opencode acp` `session/list` and `session/load` run offline in the guest after `opencode` exits, reading `~/.local/share/opencode/opencode.db` (see [PERSIST](#persist)); requires no `authenticate` (needs at least one model in OpenCode's catalog, so free models must stay enabled when no provider is configured), replays `user_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update` (with `diff` for completed file edits), `agent_message_chunk`, and compaction `session_info_update`, and replays the whole session from turn 1 including on `--resume` | None (prints `-`): `session/load` emits no `usage_update` and no token counts | The `model`-category entry's `currentValue` in `session/load`'s `configOptions`, which names the session's last selected model (not per-turn when a session switches models) | None (prints `-`): `session/load` emits no `usage_update` and no cost, even when OpenCode's database records a session cost | None (`session/load` emits no per-turn stop reason) | The transcript while active or if killed before exit (replay runs only after `opencode` exits); original per-message timestamps (`session/list` carries only a session-level `updatedAt`); subagent turns (each subagent keeps its own child session, listed by `session/list` with `_meta["opencode/child-session"]`; the parent `session/load` keeps only the `subagent` `tool_call` and its result); `plan` updates; `diff` content on file edits when the file on disk was later deleted or changed so the stored patch no longer reverse-applies. Nothing is left out on compaction: earlier turns stay in the session and replay alongside a compaction `session_info_update` |
#[test]
fn an_interactive_opencode_run_has_a_transcript_once_it_exits() {
    let scratch = Scratch::new("opencode-trace-interactive");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let model = "anthropic/fake";
    let lines = format!("MODEL {model}\n{}", whole_replay());
    build_with_provider(&scratch, port, "anthropic", &lines);
    let prompt = "thinking: Hello.";
    let mut command = reaching(scratch.run("opencode"), &upstream);
    command.args(["-i", "-p", prompt]);
    let mut run = Interactive::start(command);
    let (name, _) = first_turn(&scratch, &mut run, "the turn to end", |turn| {
        (turn.get("time")).is_some_and(|time| millis(time, "completed").is_some())
    });
    let active = scratch.ap(&["trace", "--json", &name]);
    assert_eq!(active.status.code(), Some(0), "{active:?}");
    assert!(active.stdout.is_empty(), "{active:?}");

    // `MODEL` turns OpenCode's free models off, and this takes the only other
    // provider, so a replay with them off would have no model.
    let removed = scratch.ap(&["exec", &name, "rm", "/home/agent/opencode.json"]);
    assert_eq!(removed.status.code(), Some(0), "{removed:?}");
    run.send(b"\x03");
    wait_for_exit(&scratch, &mut run, &name, 0);
    traced(&scratch, &name, prompt, model);
    assert_eq!(rendered(&scratch, &name), one_turn(prompt, "", model));
}

#[test]
fn slots_cap_concurrent_runs_and_release_on_unwind() {
    let slots = Arc::new(Slots::new(MAX_VMS));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let met = Arc::new((Mutex::new(0usize), Condvar::new()));
    let mut handles = Vec::new();
    for _ in 0..MAX_VMS * 2 {
        let slots = Arc::clone(&slots);
        let active = Arc::clone(&active);
        let peak = Arc::clone(&peak);
        let met = Arc::clone(&met);
        handles.push(thread::spawn(move || {
            let _slot = slots.acquire();
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let (count, changed) = &*met;
            let mut count = count.lock().unwrap();
            *count += 1;
            if *count >= MAX_VMS {
                changed.notify_all();
            } else {
                while *count < MAX_VMS {
                    count = changed.wait(count).unwrap();
                }
            }
            drop(count);
            active.fetch_sub(1, Ordering::SeqCst);
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(peak.load(Ordering::SeqCst), MAX_VMS);
    assert_eq!(active.load(Ordering::SeqCst), 0);

    // Dropping a slot while unwinding still releases it for later callers.
    let single = Arc::new(Slots::new(1));
    let unwinding = Arc::clone(&single);
    let _ = thread::spawn(move || {
        let _slot = unwinding.acquire();
        panic!("drop the slot while unwinding");
    })
    .join();
    drop(single.acquire());

    assert!(proc_stat_in_group("42 (ap-run-process) S 40 40 40 0", 40));
    assert!(proc_stat_in_group("42 (weird ) name) R 40 40 40 0", 40));
    assert!(!proc_stat_in_group("42 (ap-run-process) S 40 99 99 0", 40));
}

/// A PNG of one red pixel.
const DOT_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\
    \0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\x90wS\xde\
    \0\0\0\x0cIDATx\x9cc\xf8\xcf\xc0\0\0\x03\x01\x01\0\xc9\xfe\x92\xef\
    \0\0\0\0IEND\xaeB`\x82";

/// An `ap acp opencode` command wired to `upstream`.
fn acp_command(scratch: &Scratch, upstream: &Path) -> Command {
    reaching(scratch.ap_command(&["acp", "opencode"]), upstream)
}

/// Finds the `optionId` in `permission` whose `kind` matches `wanted`.
fn option_id(permission: &Value, wanted: &str) -> Option<String> {
    permission
        .get("params")?
        .get("options")?
        .as_array()?
        .iter()
        .find(|opt| at(opt, &["kind"]).as_deref() == Some(wanted))
        .and_then(|opt| at(opt, &["optionId"]))
}

// spec(Sessions): Its harness starts in its own structured mode, takes one prompt after another, and stays open between turns.
// spec(ap acp): Each harness reports the agent's text, a tool call's start, and its result.
// spec(ap acp across harnesses): When a client answers a harness's question with `reject_once`, the harness refuses that one tool call, and the turn goes on, except with Antigravity or OpenCode, whose turn ends there.
// spec(ap acp across harnesses): | A file that a tool call changed, as a `diff` | Only from `Edit`, `Write`, and `NotebookEdit` | Only from `apply_patch` | Only from `write_file` and `edit_file` | Only from `edit` and `patch` |
// spec(ap acp under OpenCode): For OpenCode, `ap acp` runs `opencode acp`, which speaks ACP itself, and starts a private OpenCode server for the session.
// spec(Run under OpenCode): A session starts `opencode acp` (see [ap acp under OpenCode](#ap-acp-under-opencode)).
// spec(ap acp across harnesses): | The model's reasoning, as `agent_thought_chunk` | A summary of it, which the adapter asks for with `--thinking-display summarized` | A summary of it | A summary of it | What the model's provider sends of it |
// spec(ap acp across harnesses): | A plan, as `plan` | From `TodoWrite`, `TaskCreate`, and `TaskUpdate`, which Claude Code gives only some models | From `update_plan`, which Codex gives a model only when a setting turns it on | Nothing. Its `update_steps` tool comes as a tool call | Nothing |
// spec(ap acp across harnesses): | A tool call's output while it runs | Nothing, until the call ends | A command's output, and an MCP server's progress messages | Nothing, until the call ends | Nothing, until the call ends |
// spec(ap acp across harnesses): | A turn's stop reason | `end_turn`, `max_tokens`, `refusal`, or `cancelled` | `end_turn` or `cancelled` | `end_turn` or `cancelled` | `end_turn`, `refusal`, or `cancelled` |
// spec(ap acp across harnesses): | The options of a question it asks | `allow_once` and `reject_once`, and `allow_always` when Claude Code suggests a rule, unless it says not to offer one | `allow_once` and `reject_once`, and `allow_always` when Codex offers to remember the answer for the session, or suggests a rule | `allow_once` and `reject_once` | `allow_once` and `reject_once`, and `allow_always` when OpenCode offers to save a rule |
// spec(ap acp across harnesses): Once Antigravity or OpenCode has started its session, the commands that it lists reach the client at once, as `available_commands_update`, whether or not the client has sent a prompt.
// spec(Turns): `ap` leaves an image, and any other content that isn't text, a link, a file, or a diff, out of a tool call, and sends the client the rest of the update, such as the call's status.
#[test]
fn opencode_session_takes_turn_with_tool_call_approval_diff_and_stop_reasons() {
    let scratch = Scratch::new("opencode-session");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_with_provider(
        &scratch,
        port,
        "anthropic",
        "MODEL anthropic/claude-haiku-5-5\nMODE ask\n",
    );

    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("note.txt"), "old line\n").unwrap();
    fs::write(project.join("dot.png"), DOT_PNG).unwrap();

    let mut acp = acp_command(&scratch, &upstream);
    let mut client = Client::start(&mut acp);
    let session = client.new_session("opencode", &project);
    assert_lists_commands(&mut client, &session, &["init", "compact"]);

    // Turn 1: `shell` asks for permission (with allow_once, allow_always,
    // reject_once), runs once allowed, reports output only once completed (no
    // diff for shell), then reports thinking (`agent_thought_chunk`) and text.
    let shell_prompt = format!(
        "{}\nthinking: checking the result",
        calls(&[("shell", &[("command", "echo the tool ran > tool-ran")])])
    );
    let (first, answer) = client.prompt_answering(&session, &shell_prompt, "once");
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{first:?}\nanswer={answer:?}"
    );
    let kinds = event_kinds(&first);
    assert!(
        !kinds.iter().any(|k| k == "plan"),
        "unexpected plan update: {first:?}"
    );
    let call_idx = kinds
        .iter()
        .position(|k| k == "tool_call")
        .unwrap_or_else(|| panic!("missing tool_call: {first:?}"));
    let ask_idx = kinds
        .iter()
        .position(|k| k == "session/request_permission")
        .unwrap_or_else(|| panic!("missing permission request: {first:?}"));
    let completed_idx = first
        .iter()
        .position(|msg| {
            at(msg, &["params", "update", "sessionUpdate"]).as_deref() == Some("tool_call_update")
                && at(msg, &["params", "update", "status"]).as_deref() == Some("completed")
        })
        .unwrap_or_else(|| panic!("missing completed tool_call_update: {first:?}"));
    let thought_idx = kinds
        .iter()
        .position(|k| k == "agent_thought_chunk")
        .unwrap_or_else(|| panic!("missing agent_thought_chunk: {first:?}"));
    let text_idx = kinds
        .iter()
        .position(|k| k == "agent_message_chunk")
        .unwrap_or_else(|| panic!("missing agent_message_chunk: {first:?}"));
    assert!(
        call_idx < completed_idx
            && ask_idx < completed_idx
            && completed_idx < thought_idx
            && thought_idx < text_idx,
        "unexpected event order {kinds:?}"
    );
    // No tool output while running (only on completion), and no diff from shell.
    for msg in &first[..completed_idx] {
        if at(msg, &["params", "update", "sessionUpdate"]).as_deref() == Some("tool_call_update") {
            let content = msg
                .get("params")
                .and_then(|p| p.get("update"))
                .and_then(|u| u.get("content"))
                .and_then(Value::as_array);
            assert!(
                content.is_none_or(|items| items.is_empty()),
                "unexpected streaming tool output: {msg:?}"
            );
        }
    }
    let completed_content = first[completed_idx]
        .get("params")
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("content"))
        .and_then(Value::as_array)
        .unwrap_or_default();
    assert!(
        !completed_content
            .iter()
            .any(|item| at(item, &["type"]).as_deref() == Some("diff")),
        "shell command must not emit a diff: {completed_content:?}"
    );
    assert_eq!(
        option_id(&first[ask_idx], "allow_once").as_deref(),
        Some("once")
    );
    assert_eq!(
        option_id(&first[ask_idx], "allow_always").as_deref(),
        Some("always")
    );
    assert_eq!(
        option_id(&first[ask_idx], "reject_once").as_deref(),
        Some("reject")
    );
    assert_eq!(
        at(
            &first[thought_idx],
            &["params", "update", "content", "text"]
        )
        .as_deref(),
        Some("checking the result")
    );
    assert_eq!(
        at(&first[text_idx], &["params", "update", "content", "text"]).as_deref(),
        Some(ANSWER)
    );
    let usage_updates: Vec<&Value> = first
        .iter()
        .filter(|msg| {
            at(msg, &["params", "update", "sessionUpdate"]).as_deref() == Some("usage_update")
        })
        .collect();
    assert!(
        !usage_updates.is_empty(),
        "expected usage_update from opencode acp: {first:?}\nanswer={answer:?}"
    );
    let last_usage_update = usage_updates.last().unwrap();
    let used = last_usage_update
        .get("params")
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("used"))
        .and_then(acp::uint);
    let size = last_usage_update
        .get("params")
        .and_then(|p| p.get("update"))
        .and_then(|u| u.get("size"))
        .and_then(acp::uint);
    assert_eq!(used, Some(4), "{usage_updates:?}");
    assert!(size.is_some_and(|s| s > 0), "{usage_updates:?}");
    assert_eq!(
        at(last_usage_update, &["params", "update", "cost", "currency"]).as_deref(),
        Some("USD"),
        "{usage_updates:?}"
    );
    let first_meta = answer
        .get("result")
        .and_then(|r| acp::Answer::read_with_meta(acp::Method::Prompt, r).ok())
        .map(|(_, meta)| meta)
        .unwrap_or_else(|| panic!("invalid prompt answer: {answer:?}"));
    assert_eq!(
        first_meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(2),
            cached_read_tokens: None,
            cached_write_tokens: None,
            output_tokens: Some(6),
            thought_tokens: None,
        }),
        "first turn ap/usage mismatch: {answer:?}\nusage_updates={usage_updates:?}"
    );
    let wrote = scratch.ap(&["exec", &session, "cat", "/home/agent/project/tool-ran"]);
    assert_eq!(wrote.stdout, b"the tool ran\n", "{wrote:?}");

    // Confirm `opencode acp` started a private `opencode serve` and measure
    // peak memory inside the 512 MiB VM.
    assert_eq!(
        opencode_processes(&scratch, &session),
        ["/usr/local/bin/opencode acp ", SERVER]
    );
    let peak = peak_kib(&scratch, &session, "opencode*", true);
    eprintln!(
        "opencode session combined peak VmHWM: {peak} KiB ({:.1} MiB)",
        peak as f64 / 1024.0
    );
    assert!(peak > 0, "expected non-zero VmHWM sample");
    assert!(
        peak < 512 * 1024,
        "opencode session processes exceeded 512 MiB VM: {peak} KiB"
    );

    // Turn 2: rejecting a permission request with `reject_once` refuses that
    // one tool call and ends the turn with `cancelled` (the session stays open).
    let reject_prompt = calls(&[("shell", &[("command", "echo no > rejected.txt")])]);
    let (rejected, answer) = client.prompt_answering(&session, &reject_prompt, "reject");
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("cancelled"),
        "{rejected:?}\nanswer={answer:?}"
    );
    assert!(
        rejected.iter().any(|msg| {
            at(msg, &["params", "update", "sessionUpdate"]).as_deref() == Some("tool_call_update")
                && at(msg, &["params", "update", "status"]).as_deref() == Some("failed")
        }),
        "expected failed tool_call_update after reject_once: {rejected:?}"
    );
    let missing = scratch.ap(&[
        "exec",
        &session,
        "test",
        "-e",
        "/home/agent/project/rejected.txt",
    ]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");

    // Turn 3: `edit` emits a `diff` with the host path, oldText, and newText.
    let edit_prompt = calls(&[(
        "edit",
        &[
            ("path", "note.txt"),
            ("oldString", "old line"),
            ("newString", "new line"),
        ],
    )]);
    let (edited, answer) = client.prompt_answering(&session, &edit_prompt, "once");
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("end_turn"),
        "{edited:?}\nanswer={answer:?}"
    );
    let diff = edited
        .iter()
        .filter_map(|msg| msg.get("params")?.get("update")?.get("content")?.as_array())
        .flatten()
        .find(|item| at(item, &["type"]).as_deref() == Some("diff"))
        .unwrap_or_else(|| panic!("missing diff from edit: {edited:?}"));
    assert_eq!(
        at(diff, &["path"]).as_deref(),
        Some(project.join("note.txt").to_str().unwrap())
    );
    assert_eq!(at(diff, &["oldText"]).as_deref(), Some("old line\n"));
    assert_eq!(at(diff, &["newText"]).as_deref(), Some("new line\n"));

    // Turn 4: `read` gives the model an image, and the client sees the call
    // end without it.
    forget_requests(&upstream);
    let read = calls(&[("read", &[("path", "dot.png")])]);
    let seen = prompt_end_turn(&mut client, &session, &read);
    let sent = requests(&upstream);
    assert!(
        sent.iter().any(|request| request.contains("image/png")),
        "the model got no image: {sent:?}"
    );
    let ends: Vec<&Value> = (seen.iter())
        .filter_map(|message| message.get("params")?.get("update"))
        .filter(|update| at(update, &["status"]).as_deref() == Some("completed"))
        .collect();
    let [end] = ends[..] else {
        panic!("not one completed call: {seen:?}");
    };
    let content = end.get("content").and_then(Value::as_array);
    let content = content.unwrap_or_else(|| panic!("no content: {end:?}"));
    assert!(
        (content.iter()).all(|item| at(item, &["content", "type"]).as_deref() == Some("text")),
        "{end:?}"
    );

    // Turn 5: `refusal` returns `stopReason: "refusal"`.
    let (refused, answer) =
        client.request("session/prompt", &prompt_params(&session, "stop: refusal"));
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("refusal"),
        "{refused:?}\nanswer={answer:?}"
    );

    // Turn 6: `max_tokens` triggers two continuations in OpenCode 2.5.1 and
    // ends the turn with an error while keeping the session alive.
    let (truncated, answer) = client.request(
        "session/prompt",
        &prompt_params(&session, "stop: max_tokens"),
    );
    let err_msg = at(&answer, &["error", "message"])
        .unwrap_or_else(|| panic!("expected truncation error: {truncated:?}\nanswer={answer:?}"));
    assert!(
        err_msg.contains("truncated"),
        "expected truncation message: {err_msg}"
    );

    client.hang_up();

    // Turn 7 (`cancelled`): send `session/cancel` deterministically once a
    // permission request arrives, and verify `stopReason` is `cancelled`.
    let mut child = Started(
        acp_command(&scratch, &upstream)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    let stdout = child.0.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx.send(std::mem::take(&mut line));
        }
    });
    let read_msg = || -> Value {
        let line = rx
            .recv_timeout(t1::client::LINE_WAIT)
            .expect("the next line");
        json::parse(&line).unwrap_or_else(|| panic!("not JSON: {line}"))
    };
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#
    )
    .unwrap();
    stdin.flush().unwrap();
    let _ = read_msg();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"session/new","params":{{"cwd":{},"mcpServers":[]}}}}"#,
        json::string(project.to_str().unwrap())
    )
    .unwrap();
    stdin.flush().unwrap();
    let new_resp = read_msg();
    let sid = at(&new_resp, &["result", "sessionId"]).unwrap();

    let cancel_prompt = calls(&[("shell", &[("command", "echo never > cancelled.txt")])]);
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{}}}"#,
        prompt_params(&sid, &cancel_prompt)
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut cancelled = false;
    loop {
        let msg = read_msg();
        if !cancelled && at(&msg, &["method"]).as_deref() == Some("session/request_permission") {
            writeln!(
                stdin,
                r#"{{"jsonrpc":"2.0","method":"session/cancel","params":{{"sessionId":{}}}}}"#,
                json::string(&sid)
            )
            .unwrap();
            stdin.flush().unwrap();
            cancelled = true;
        }
        if msg.get("id") == Some(&Value::Number("3".to_owned())) && msg.get("method").is_none() {
            assert!(
                cancelled,
                "prompt answered before permission request: {msg:?}"
            );
            assert_eq!(
                at(&msg, &["result", "stopReason"]).as_deref(),
                Some("cancelled"),
                "{msg:?}"
            );
            break;
        }
    }
    drop(stdin);
    let status = child.0.wait().unwrap();
    assert_eq!(status.code(), Some(0), "{status:?}");
}

// spec(AGENT across harnesses): | `opencode` | As a harness that speaks ACP itself, through `opencode acp` |
#[test]
fn opencode_session_records_reported_model_in_lockfile() {
    let scratch = Scratch::new("opencode-model-lock");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    build_with_provider(
        &scratch,
        port,
        "anthropic",
        "MODEL anthropic/claude-haiku-5-5\nEFFORT low\nMODE full\n",
    );
    let lock = scratch.root.join("opencode/Agentfile.lock");
    let before = fs::read_to_string(&lock).unwrap();
    assert!(!before.contains("MODEL "), "{before}");

    let (mut client, session, model, received, reader) =
        start_recording_session(acp_command(&scratch, &upstream), "opencode", &project);
    assert_eq!(model, "anthropic/claude-haiku-5-5");

    forget_requests(&upstream);
    let _ = prompt_end_turn(&mut client, &session, "stop: end_turn");
    let taken = turns(&upstream, "stop: end_turn", "");
    assert_eq!(
        taken,
        [("claude-haiku-5-5".to_owned(), Some("low".to_owned()))],
        "{taken:?}"
    );

    client.hang_up();
    drop(received);
    let _ = reader.join();

    let after = fs::read_to_string(&lock).unwrap();
    assert_eq!(
        after,
        format!("{before}MODEL anthropic/claude-haiku-5-5 anthropic/claude-haiku-5-5\n")
    );
}

// spec(MODE under OpenCode): In a session, OpenCode takes its mode from the adapter's file, and never from its own session modes.
// spec(EFFORT under OpenCode): Under OpenCode, `EFFORT` becomes the variant of the model that `MODEL` names, as `<provider>/<model>#<level>`.
// spec(ap acp): A harness's question that wants an answer other than yes or no is declined, because `ap` asks a client for a yes or a no and nothing else, unless the harness writes it as text in the turn.
#[test]
fn opencode_session_holds_read_mode_effort_and_declines_question_tool() {
    let scratch = Scratch::new("opencode-session-read");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    // Project attempts to switch back to `build` and allow everything.
    let loose = r#"{"default_agent":"build","model":"anthropic/other","permissions":[{"action":"*","resource":"*","effect":"allow"}]}"#;
    fs::write(project.join("opencode.json"), loose).unwrap();

    build_with_provider(
        &scratch,
        port,
        "anthropic",
        "MODEL anthropic/claude-haiku-5-5\nEFFORT high\nMODE read\n",
    );
    let mut acp = acp_command(&scratch, &upstream);
    let mut client = Client::start(&mut acp);
    let session = client.new_session("opencode", &project);

    // 1. In `MODE read`, `write` is denied without asking and `question` is
    // declined without reaching the client, while `EFFORT high` reaches the
    // model.
    forget_requests(&upstream);
    let prompt_text = r#"calls: [{"name":"write","input":{"path":"denied.txt","content":"no"}},{"name":"question","input":{"questions":[{"question":"Which color?","header":"Color","options":[{"label":"Red","description":"Red color"},{"label":"Blue","description":"Blue color"}]}]}}]"#;
    let events = prompt_end_turn(&mut client, &session, prompt_text);
    assert!(
        !event_kinds(&events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE read write and question must not ask client: {events:?}"
    );
    let missing = scratch.ap(&[
        "exec",
        &session,
        "test",
        "-e",
        "/home/agent/project/denied.txt",
    ]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");

    let reqs = requests(&upstream);
    let turn_req = reqs
        .iter()
        .filter_map(|req| json::parse(req.split_once("\r\n\r\n")?.1))
        .find(|body| {
            body.get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| !tools.is_empty())
        })
        .unwrap_or_else(|| panic!("no turn request: {reqs:?}"));
    assert_eq!(field(&turn_req, "model"), "claude-haiku-5-5");
    assert_eq!(
        turn_req
            .get("output_config")
            .and_then(|c| c.get("effort"))
            .and_then(Value::as_str),
        Some("high")
    );
    let all_reqs = reqs.concat();
    assert!(
        all_reqs.contains("couldn't be shown to the user"),
        "expected declined question tool_result in model requests: {all_reqs}"
    );

    // 2. A `shell` call in `MODE read` still asks permission and is blocked
    // when rejected.
    let shell_prompt = calls(&[("shell", &[("command", "echo no > read-shell.txt")])]);
    let (shell_events, answer) = client.prompt_answering(&session, &shell_prompt, "reject");
    assert_eq!(
        at(&answer, &["result", "stopReason"]).as_deref(),
        Some("cancelled"),
        "{shell_events:?}\nanswer={answer:?}"
    );
    assert!(
        event_kinds(&shell_events)
            .iter()
            .any(|k| k == "session/request_permission"),
        "MODE read must still ask before shell: {shell_events:?}"
    );
    let missing = scratch.ap(&[
        "exec",
        &session,
        "test",
        "-e",
        "/home/agent/project/read-shell.txt",
    ]);
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");

    client.hang_up();
}

// spec(MCP under OpenCode): The OpenCode adapter sets `codemode` to false for each server in its file, a plugin's included, so OpenCode offers the server's tools to the model as tools of their own, as Claude Code does, and not through OpenCode's `execute` tool.
// spec(MCP under OpenCode): In a headless OpenCode run, and in an OpenCode session, the first prompt sees each server that starts within 15 seconds of OpenCode opening the working directory, a project's own included, because the adapter's plugin holds the prompt while a server is starting.
#[test]
fn opencode_session_lists_mcp_plugin_and_own_tools_on_first_prompt() {
    let scratch = Scratch::new("opencode-session-mcp");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    let mcp_lines = extensions(&scratch, "opencode");
    // Every server starts here, so the last one to start ends the wait.
    late_servers(
        &scratch.root.join("opencode/mcp"),
        SERVER_SCRIPT,
        &[("notes", LATE)],
    );
    let plug_lines = plugin(&scratch, "opencode", "claude");
    build_with_provider(
        &scratch,
        port,
        "anthropic",
        &format!(
            "MODEL anthropic/claude-haiku-5-5\nMODE full\nPOLICY +helper\n{mcp_lines}{plug_lines}"
        ),
    );
    let mut acp = acp_command(&scratch, &upstream);
    let mut client = Client::start(&mut acp);
    let session = client.new_session("opencode", &project);

    forget_requests(&upstream);
    let _ = prompt_end_turn(&mut client, &session, "stop: end_turn");
    let first_tools = offered(&upstream);
    for expected in [
        ap::adapter::mcp_tool_name(agentfile::Harness::OpenCode, None, "notes", "note"),
        ap::adapter::mcp_tool_name(agentfile::Harness::OpenCode, Some("tools"), "jot", "note"),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::OpenCode,
            None,
            guest::mcp::NAME,
            "list_agents",
        ),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::OpenCode,
            None,
            guest::mcp::NAME,
            "message_agent",
        ),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::OpenCode,
            None,
            guest::mcp::NAME,
            "start_agent",
        ),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::OpenCode,
            None,
            guest::mcp::NAME,
            "stop_agent",
        ),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::OpenCode,
            None,
            guest::mcp::NAME,
            "wait_agent",
        ),
    ] {
        assert!(
            first_tools.iter().any(|name| name == &expected),
            "missing {expected} in first prompt tools: {first_tools:?}"
        );
    }

    client.hang_up();
}

/// The names of the tools in the one request to the fake model in `upstream`
/// that offers any, which is a turn's, and not a session's title's.
fn offered(upstream: &Path) -> Vec<String> {
    let requests = requests(upstream);
    let mut offers = requests.iter().filter_map(|request| {
        let body = json::parse(request.split_once("\r\n\r\n")?.1)?;
        let tools = body.get("tools")?.as_array()?;
        (!tools.is_empty()).then(|| tools.iter().map(|tool| field(tool, "name")).collect())
    });
    let (Some(tools), None) = (offers.next(), offers.next()) else {
        panic!("not one request with tools: {requests:?}");
    };
    tools
}

/// Builds the agent `opencode`, with `lines`, and the servers `notes`, which
/// starts [`LATE`], and `stuck`, which never does. Puts in `project` an
/// `opencode.json` whose server `project` starts as late as `notes`.
fn build_late(scratch: &Scratch, port: u16, project: &Path, lines: &str) {
    let installed = extensions(scratch, "opencode");
    late_servers(
        &scratch.root.join("opencode/mcp"),
        SERVER_SCRIPT,
        &[("notes", LATE), ("stuck", NEVER)],
    );
    fs::create_dir_all(project).unwrap();
    let own = format!(
        r#"{{"mcp":{{"servers":{{"project":{{"type":"local","command":["/bin/sh","-c","{}"],"codemode":false}}}}}}}}"#,
        late(SERVER_SCRIPT, LATE)
    );
    fs::write(project.join("opencode.json"), own).unwrap();
    build_with_provider(
        scratch,
        port,
        "anthropic",
        &format!("MODEL anthropic/fake\n{lines}{installed}"),
    );
}

/// Checks that the first prompt, which had its answer `waited` after a time
/// before OpenCode opened the directory, saw each server of [`build_late`] but
/// `stuck`, which held it for the whole limit.
fn saw_late_servers(upstream: &Path, waited: Duration) {
    let tools = offered(upstream);
    let has = |name: &str| tools.iter().any(|tool| tool == name);
    assert!(has("notes_note") && has("project_note"), "{tools:?}");
    assert!(!has("stuck_note"), "{tools:?}");
    assert!(waited >= guest::session::SERVERS_WITHIN, "{waited:?}");
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under OpenCode): In a headless OpenCode run, and in an OpenCode session, the first prompt sees each server that starts within 15 seconds of OpenCode opening the working directory, a project's own included, because the adapter's plugin holds the prompt while a server is starting.
// spec(MCP under OpenCode): A server that neither starts nor fails holds the first prompt until those 15 seconds have passed.
#[test]
fn a_headless_opencode_run_s_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("opencode-mcp-late");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let work = scratch.root.join("opencode/work");
    build_late(&scratch, port, &work, "ADD ./work ~/work\nWORKDIR ~/work\n");
    let started = Instant::now();
    headless(&scratch, &upstream, "stop: end_turn");
    saw_late_servers(&upstream, started.elapsed());
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under OpenCode): In a headless OpenCode run, and in an OpenCode session, the first prompt sees each server that starts within 15 seconds of OpenCode opening the working directory, a project's own included, because the adapter's plugin holds the prompt while a server is starting.
// spec(MCP under OpenCode): A server that neither starts nor fails holds the first prompt until those 15 seconds have passed.
#[test]
fn an_opencode_session_s_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("opencode-session-late");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    build_late(&scratch, port, &project, "MODE full\n");
    let mut client = Client::start(&mut acp_command(&scratch, &upstream));
    let opened = Instant::now();
    let session = client.new_session("opencode", &project);
    prompt_end_turn(&mut client, &session, "stop: end_turn");
    saw_late_servers(&upstream, opened.elapsed());
    client.hang_up();
}

// spec(Sessions under OpenCode): OpenCode answers a prompt whose provider refuses the credentials with ACP's `auth_required` error, and goes on, so the OpenCode adapter ends the run then.
// spec(Sessions under OpenCode): When no provider has credentials and OpenCode's free models are off, `opencode acp` refuses `session/new` with `CatalogNotReady` (`Internal error: No models are available`); the OpenCode adapter treats any `CatalogNotReady` on `session/new` when free models are off as `auth_required` so the session still reports that the agent isn't signed in.
#[test]
fn opencode_session_ends_run_when_signed_out_or_credentials_refused() {
    let scratch = Scratch::new("opencode-session-auth");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();

    // 1. No key at all with free models disabled: `session/new` returns
    // `CatalogNotReady`, mapped to `auth_required`, ending the run with the
    // signed-out message.
    build(&scratch, "NETWORK -\nMODEL anthropic/claude-haiku-5-5\n");
    {
        let mut acp = scratch.ap_command(&["acp", "opencode"]);
        let mut client = Client::start(&mut acp);
        let session = client.new_session("opencode", &project);
        let (_, answer) = client.request("session/prompt", &prompt_params(&session, "Say hi."));
        let err = at(&answer, &["error", "message"]).unwrap_or_else(|| panic!("{answer:?}"));
        assert!(err.contains("opencode isn't signed in."), "{err}");
        assert!(err.contains("Add `AUTH login` to its Agentfile"), "{err}");
        assert!(err.contains("No models are available"), "{err}");
        let ps = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
        assert!(!ps.contains(&session), "run should have ended: {ps}");
        client.hang_up();
    }

    // 2. Provider refuses credentials (HTTP 401): `opencode acp` answers
    // `session/prompt` with `auth_required`, and `ap` ends the run with the
    // signed-out message, which names the variable of `MODEL`'s provider.
    fs::write(upstream.join("unauthorized"), "").unwrap();
    build_with_provider(
        &scratch,
        port,
        "anthropic",
        "MODEL anthropic/claude-haiku-5-5\nAUTH key\n",
    );
    {
        let mut acp = acp_command(&scratch, &upstream);
        acp.env("ANTHROPIC_API_KEY", "a bad key");
        let mut client = Client::start(&mut acp);
        let session = client.new_session("opencode", &project);
        let (_, answer) = client.request("session/prompt", &prompt_params(&session, "Say hi."));
        let err = at(&answer, &["error", "message"]).unwrap_or_else(|| panic!("{answer:?}"));
        assert!(err.contains("opencode isn't signed in."), "{err}");
        assert!(err.contains("`ANTHROPIC_API_KEY`"), "{err}");
        let ps = String::from_utf8(scratch.ap(&["ps"]).stdout).unwrap();
        assert!(!ps.contains(&session), "run should have ended: {ps}");
        client.hang_up();
    }
}

#[test]
fn opencode_skips_global_system_text_past_512_kib() {
    let scratch = Scratch::new("opencode-system-limit");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let start = "OPENCODE_SYSTEM_START_MARKER";
    let end = "OPENCODE_SYSTEM_END_MARKER";
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();

    let run_case = |size: usize| -> Vec<String> {
        fs::write(dir.join("system.md"), padded_system(start, end, size)).unwrap();
        build_with_provider(
            &scratch,
            port,
            "anthropic",
            "MODEL anthropic/claude-haiku-5-5\nSYSTEM ./system.md\n",
        );
        forget_requests(&upstream);
        let run = scratch.ap_command(&["run", "opencode", "-p", "Say hi."]);
        let ran = reaching(run, &upstream).output().unwrap();
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        requests(&upstream)
    };

    // At exactly 512 KiB (524,288 bytes), OpenCode 2.5.1 reads the whole
    // `~/.config/opencode/AGENTS.md` and sends both markers.
    let at_requests = run_case(512 * 1024);
    assert!(
        at_requests
            .iter()
            .any(|r| r.contains(start) && r.contains(end)),
        "expected both markers at 512 KiB"
    );

    // At 512 KiB + 1 byte (524,289 bytes), OpenCode 2.5.1 skips the file
    // completely, so neither marker reaches the model.
    let over_requests = run_case(512 * 1024 + 1);
    assert!(!over_requests.is_empty());
    assert!(
        !over_requests
            .iter()
            .any(|r| r.contains(start) || r.contains(end)),
        "expected oversized AGENTS.md to be skipped past 512 KiB"
    );
}
