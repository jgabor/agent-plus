//! Real OpenCode in a guest, with no credentials: a static `ap` builds an
//! agent from OpenCode's release, and runs it in a terminal and headless, as
//! you would. It answers a prompt from the fake upstream, as its model.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::time::Duration;

mod common;
use common::{
    Interactive, Scratch, UPSTREAM_LINES, listed, pin, plain_text, reaching, requests,
    start_upstream,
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
/// `opencode.json` that makes the fake upstream on `port` its model. OpenCode
/// 2.5.1 lists its models while its plugins still load, and sends `--prompt`
/// to the first one. Its own free models load before this provider, so they
/// are turned off.
fn build_with_model(scratch: &Scratch, port: u16, lines: &str) {
    let dir = scratch.root.join("opencode");
    fs::create_dir_all(&dir).unwrap();
    let config = format!(
        r#"{{"model":"fake/fake","provider":{{"fake":{{"npm":"@ai-sdk/anthropic","models":{{"fake":{{}}}},"options":{{"baseURL":"https://host.ap.internal:{port}/v1","apiKey":"unused"}}}}}}}}"#
    );
    fs::write(dir.join("opencode.json"), config).unwrap();
    build(
        scratch,
        &format!(
            "ADD ./opencode.json ~/opencode.json\nENV OPENCODE_DISABLE_FREE_MODELS 1\n\
             {UPSTREAM_LINES}{lines}"
        ),
    );
}

/// Whether OpenCode sent its model a message that is `prompt` and no more.
fn asked(upstream: &Path, prompt: &str) -> bool {
    let text = format!("\"text\":{}", extensions::json::string(prompt));
    (requests(upstream).iter()).any(|request| request.contains(&text))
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
#[test]
fn a_headless_opencode_run_answers_its_prompt_and_ends() {
    let scratch = Scratch::new("opencode-headless");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_with_model(&scratch, port, "");
    // OpenCode reads an open input to its end before it sends its prompt, so
    // this run would never end with one. The prompt would read as an option.
    let prompt = "-x say \"hi\" here";
    let run = scratch.ap_command(&["run", "opencode", "-p", prompt]);
    let ran = reaching(run, &upstream).output().unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    let out = String::from_utf8_lossy(&ran.stdout);
    assert!(out.contains(ANSWER), "{ran:?}");
    assert!(asked(&upstream, prompt), "{:?}", requests(&upstream));
}

#[test]
fn an_interactive_opencode_run_takes_its_prompt_first() {
    let scratch = Scratch::new("opencode-prompt");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    build_with_model(&scratch, port, "PROMPT \"-x the built one\"\n");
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
            asked(&upstream, prompt)
        });
    }
}
