//! Real Codex in a guest, with no credentials: a static `ap` builds an agent
//! from OpenAI's release, and Codex runs a tool when the fake upstream, as
//! its model, asks it to.

#![cfg(target_os = "linux")]

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{ChildStdin, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use acp::{
    Answer, Content, Id, Message, Method, Notification, OptionKind, Outcome, Request,
    SessionUpdate, StopReason, ToolStatus,
};
use agentfile::{Effort, Mode};
use ap::adapter::Taking;
use extensions::json;
use guest::protocol::Driver;
use guest::session::{Drive, Out};
use t1::client::{Client, at};
use t1::remote::Remote;
use t1::started::Started;

mod common;
use common::{
    Interactive, LATE, MCP_SERVER, NATIVE_AFTER_HOOKED, NATIVE_AFTER_SUBAGENT_HOOKED,
    NATIVE_HOOKED, NATIVE_SUBAGENT_HOOKED, NEVER, SERVER_SCRIPT, Scratch, TracedTurn,
    UPSTREAM_LINES, extensions, late_servers, listed, native_hook, native_tool_call, next_run,
    padded_system, pin, plugin, prompt_end_turn, rendered, requests, run_with_upstream,
    start_proxy_upstream, start_upstream,
};

// spec(AGENT under Codex): A Codex release that publishes a code-mode host, which Codex runs its tools through, has it installed beside Codex, and the lockfile records its digest.
#[test]
fn codex_runs_a_tool_in_the_guest() {
    runs_the_tool("codex-tool", "full", Mode::Full);
}

// spec(MODE under Codex): Every Codex mode except `full` relies on Codex's own sandbox, so the guest kernel has to support that sandbox.
#[test]
fn codex_edits_its_workspace_in_its_sandbox() {
    runs_the_tool("codex-sandbox", "edit", Mode::Edit);
}

/// Builds a Codex agent with `MODE <word>`, and the instructions `lines`,
/// and starts it with `ap run` in a terminal, with the fake upstream in
/// `upstream` reachable at `host.ap.internal`. Returns the run, and its
/// name, once `ap ps` lists it.
fn start_codex(
    scratch: &Scratch,
    upstream: &Path,
    word: &str,
    lines: &str,
) -> (Interactive, String) {
    let pin = pin("codex");
    scratch.build(
        "codex",
        &format!(
            "AGENT codex:{}\nOS minimal\nMODE {word}\n{UPSTREAM_LINES}{lines}",
            pin.version
        ),
        &pin.lock,
    );
    run_with_upstream(scratch, "codex", upstream)
}

/// The override that makes the fake upstream at `port` the provider `fake`.
fn provider(port: u16) -> String {
    format!(
        "model_providers.fake={{name=\"fake\",base_url=\"https://host.ap.internal:{port}/v1\",\
         wire_api=\"responses\"}}"
    )
}

/// Runs a headless Codex in the run `name`, with `arguments` from the
/// adapter, and the fake upstream at `port` as its model's provider, which
/// needs no sign-in. Returns what it wrote to standard output and error,
/// once it exits 0.
fn exec_codex(scratch: &Scratch, name: &str, port: u16, arguments: Vec<String>) -> String {
    let provider = provider(port);
    let mut args = vec![
        "exec".to_owned(),
        name.to_owned(),
        "/usr/local/bin/codex".to_owned(),
    ];
    args.extend(arguments);
    args.extend(["--json", "-c", "model_provider=\"fake\"", "-c", &provider].map(str::to_owned));
    args.push("Run the tool.".to_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ran = scratch.ap(&args);
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(ran.status.code(), Some(0), "{shown}");
    shown
}

/// Runs an interactive Codex in the run `name`, with `arguments` from the
/// adapter, and the fake upstream in `upstream`, at `port`, as its model's
/// provider. Returns what its terminal showed once the model has had more
/// than `runs` tools' output in all, and stops it. Fails if Codex exits
/// first, with `case` in the message.
fn interactive_codex(
    case: &str,
    scratch: &Scratch,
    name: &str,
    upstream: &Path,
    port: u16,
    arguments: &[String],
    runs: usize,
) -> String {
    let provider = provider(port);
    let mut args = vec!["exec", name, "/usr/local/bin/codex"];
    args.extend(arguments.iter().map(String::as_str));
    args.extend(["-c", "model_provider=\"fake\"", "-c", &provider]);
    args.push("Run the tool.");
    let mut codex = Interactive::start(scratch.ap_command(&args));
    let what = format!("the model to get a tool's output, {case}");
    codex.wait_until(&what, ANSWERS_WITHIN, |_| {
        tool_outputs(upstream).len() > runs
    });
    codex.shown()
}

/// The requests to the fake upstream in `upstream` that gave the model a
/// tool's output, which says why a tool failed.
fn tool_outputs(upstream: &Path) -> Vec<String> {
    (requests(upstream).into_iter())
        .filter(|text| text.contains("_call_output\""))
        .collect()
}

/// Removes the requests that the fake upstream in `upstream` kept, so that
/// only the next run's are left.
fn forget_requests(upstream: &Path) {
    for request in fs::read_dir(upstream.join("requests")).unwrap() {
        fs::remove_file(request.unwrap().path()).unwrap();
    }
}

/// Builds a Codex agent with `MODE <word>`, and has a headless Codex in its
/// run, with the adapter's arguments for `mode`, run the tool the fake
/// upstream, as its model, asks for. Fails unless the tool wrote `tool-ran`
/// in Codex's working directory, which is in its workspace, and the model
/// got the tool's output.
fn runs_the_tool(test: &str, word: &str, mode: Mode) {
    let scratch = Scratch::new(test);
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (_run, name) = start_codex(&scratch, &upstream, word, "");
    let arguments = ap::adapter::codex::arguments(pin("codex").version, None, None, mode, false);
    let shown = exec_codex(&scratch, &name, port, arguments);
    let answers = tool_outputs(&upstream);
    assert!(!answers.is_empty(), "{shown}");
    let wrote = scratch.ap(&["exec", &name, "cat", "tool-ran"]);
    assert_eq!(
        String::from_utf8_lossy(&wrote.stdout),
        "the tool ran\n",
        "{shown}{}",
        answers.concat()
    );
}

/// A rule that allows every command Codex runs through its shell.
const ALLOW_RULE: &str = r#"prefix_rule(pattern = ["/bin/sh", "-lc"], decision = "allow")"#;

// spec(MODE under Codex): With `read`, `ask`, `edit`, or `auto`, when the working directory is a share, a rule in its `.codex/rules` that allows a command lets Codex run that command outside its sandbox without asking.
// spec(MODE under Codex): With `read` and `ask`, Codex's `read-only` sandbox lets it read every file, so the Codex adapter adds no directory with `--add-dir`, which an interactive Codex refuses with that sandbox.
#[test]
fn codex_works_in_a_share_in_each_sandboxed_mode() {
    let scratch = Scratch::new("codex-rules");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (_run, name) = start_codex(&scratch, &upstream, "full", "");
    let mut runs = 0;
    for mode in [Mode::Read, Mode::Ask, Mode::Edit, Mode::Auto] {
        for rule in [false, true] {
            // The project is the working directory, and the command writes
            // outside it, where no mode's sandbox lets it.
            let project = format!("/home/agent/{mode:?}-{rule}");
            let wrote = format!("{project}-ran");
            fs::write(upstream.join("command"), format!("echo ran > {wrote}")).unwrap();
            let mut set_up = format!("mkdir -p {project}/.codex/rules");
            if rule {
                set_up.push_str(&format!(
                    " && echo '{ALLOW_RULE}' > {project}/.codex/rules/allow.rules"
                ));
            }
            let made = scratch.ap(&["exec", &name, "sh", "-c", &set_up]);
            assert_eq!(made.status.code(), Some(0), "{made:?}");
            let mut arguments =
                ap::adapter::codex::arguments(pin("codex").version, None, None, mode, false);
            arguments.extend(["--cd".to_owned(), project.clone()]);
            arguments.extend(ap::adapter::codex::workspace(&[&project], mode));
            let shown = exec_codex(&scratch, &name, port, arguments);
            // The model asked for the command, and got the tool's output.
            runs += 1;
            let answers = tool_outputs(&upstream);
            assert_eq!(answers.len(), runs, "{shown}");
            let ran = scratch.ap(&["exec", &name, "test", "-e", &wrote]);
            assert_eq!(
                ran.status.code(),
                Some(if rule { 0 } else { 1 }),
                "{mode:?} with the rule {rule}: {shown}{}",
                answers.concat()
            );
        }
    }
    // An interactive Codex starts in `read` and `ask`, with two shares, and
    // its tool reads a file in the share that isn't its working directory.
    // This shares the run above, so that the T2 checks don't start one more
    // VM at once. The command writes nothing, so that `ask` never waits for
    // an approval.
    for mode in [Mode::Read, Mode::Ask] {
        let [project, other] = [false, true].map(|rule| format!("/home/agent/{mode:?}-{rule}"));
        let note = format!("{mode:?} read the other share");
        let set_up = "printf %s \"$1\" > \"$0/note\"";
        let made = scratch.ap(&["exec", &name, "sh", "-c", set_up, &other, &note]);
        assert_eq!(made.status.code(), Some(0), "{made:?}");
        fs::write(upstream.join("command"), format!("cat {other}/note")).unwrap();
        let mut arguments =
            ap::adapter::codex::arguments(pin("codex").version, None, None, mode, true);
        arguments.extend(["--cd".to_owned(), project.clone()]);
        arguments.extend(ap::adapter::codex::workspace(&[&project, &other], mode));
        let case = format!("interactive {mode:?}");
        let shown = interactive_codex(&case, &scratch, &name, &upstream, port, &arguments, runs);
        runs += 1;
        let answers = tool_outputs(&upstream).concat();
        assert!(answers.contains(&note), "{case}: {shown}{answers}");
    }
}

/// A project's agent role, which Codex applies to a subagent that starts
/// with none of the parent's history, and which sets its effort.
const ROLE: &str = "name = \"default\"\ndescription = \"The default role.\"\n\
                    developer_instructions = \"Help.\"\nmodel_reasoning_effort = \"low\"\n";

/// The effort of each request to the fake upstream in `upstream` that a
/// subagent sent, which Codex marks with `x-openai-subagent`.
fn subagent_efforts(upstream: &Path) -> Vec<String> {
    let marker = "\"reasoning\":{\"effort\":\"";
    (requests(upstream).into_iter())
        .filter(|text| {
            let head = &text[..text.find("\r\n\r\n").unwrap_or(text.len())];
            head.to_ascii_lowercase().contains("\r\nx-openai-subagent:")
        })
        .map(|text| {
            let start = text.find(marker).map_or(text.len(), |at| at + marker.len());
            let effort = &text[start..];
            effort[..effort.find('"').unwrap_or(0)].to_owned()
        })
        .collect()
}

/// Where Codex works: in its home, or in a project that has a role in its
/// `.codex`, as a directory Codex doesn't trust or as a share.
#[derive(Clone, Copy, Debug)]
enum Directory {
    Home,
    Project,
    Share,
}

// spec(EFFORT under Codex): Codex then refuses to start a subagent at a level that the model's metadata doesn't list, and a model Codex doesn't know lists none.
// spec(EFFORT under Codex): With Codex, a subagent can still run at another effort when the model asks for one as it starts the subagent, or, when the working directory is a share, when an agent role that its `.codex` defines sets one.
// spec(PLUGIN across harnesses): The matcher of a `PreToolUse` or `PostToolUse` hook from an Antigravity plugin gets the harness's names for the tools that it matches in Antigravity, where it is a regular expression for a whole name.
// spec(PLUGIN across harnesses): Codex runs such a hook after a command that fails, but not after any other tool that fails, such as a subagent that doesn't start, so one kept on any tool but `run_command` gets a build warning that says so.
#[test]
fn what_sets_a_codex_subagents_effort() {
    let scratch = Scratch::new("codex-subagent");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let line = native_hook(&scratch, "codex");
    let (_run, name) = start_codex(&scratch, &upstream, "full", line);
    let project = "/home/agent/roles";
    let set_up =
        "mkdir -p \"$0/.codex/agents\" && printf %s \"$1\" > \"$0/.codex/agents/default.toml\"";
    let made = scratch.ap(&["exec", &name, "sh", "-c", set_up, project, ROLE]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
    // What the model asks as it starts the subagent, the run's model, its
    // effort, where Codex works, and the effort the subagent runs at, or
    // none when Codex refuses it.
    let mut cases = vec![
        // The subagent runs at the level of `EFFORT`.
        ("", None, Effort::High, Directory::Home, Some("high")),
        // The model asks for another level.
        (
            r#","reasoning_effort":"low""#,
            None,
            Effort::High,
            Directory::Home,
            Some("low"),
        ),
        // A role applies only when the project is a share.
        ("", None, Effort::High, Directory::Project, Some("high")),
        ("", None, Effort::High, Directory::Share, Some("low")),
        // GPT-5.5 lists levels up to `xhigh`.
        (
            r#","model":"gpt-5.5""#,
            None,
            Effort::Max,
            Directory::Home,
            None,
        ),
    ];
    // A model Codex doesn't know lists no level.
    for effort in [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ] {
        cases.push(("", Some("unlisted-model"), effort, Directory::Home, None));
    }
    for (asked, model, effort, directory, runs_at) in cases {
        let case = format!("asked {asked:?}, {model:?}, {effort:?}, {directory:?}");
        // The subagent starts with none of the parent's history, so that
        // Codex applies a role.
        let spawn =
            format!(r#"{{"task_name":"helper","message":"Help.","fork_turns":"none"{asked}}}"#);
        fs::write(upstream.join("spawn"), spawn).unwrap();
        forget_requests(&upstream);
        let mut arguments = ap::adapter::codex::arguments(
            pin("codex").version,
            model,
            Some(effort),
            Mode::Full,
            false,
        );
        if let Directory::Project | Directory::Share = directory {
            arguments.extend(["--cd".to_owned(), project.to_owned()]);
        }
        if let Directory::Share = directory {
            arguments.extend(ap::adapter::codex::workspace(&[project], Mode::Full));
        }
        let shown = exec_codex(&scratch, &name, port, arguments);
        // The Antigravity plugin's hook on `invoke_subagent` ran, whichever
        // namespace the model's `spawn_agent` is in. Removing the hook's file
        // makes each run prove its own.
        let hooked = scratch.ap(&["exec", &name, "rm", NATIVE_SUBAGENT_HOOKED]);
        assert_eq!(hooked.status.code(), Some(0), "{case}: {shown}");
        // Its hook after that tool runs only when the subagent started.
        let after = scratch.ap(&["exec", &name, "rm", NATIVE_AFTER_SUBAGENT_HOOKED]);
        let code = if runs_at.is_some() { 0 } else { 1 };
        assert_eq!(after.status.code(), Some(code), "{case}: {shown}");
        let efforts = subagent_efforts(&upstream);
        let outputs = tool_outputs(&upstream).concat();
        match runs_at {
            Some(level) => {
                assert!(!efforts.is_empty(), "{case}: {shown}{outputs}");
                assert!(efforts.iter().all(|e| e == level), "{case}: {efforts:?}");
            }
            None => {
                assert_eq!(efforts, Vec::<String>::new(), "{case}: {shown}");
                assert!(
                    outputs.contains("is not supported for model"),
                    "{case}: {shown}{outputs}"
                );
            }
        }
    }
}

// spec(NETWORK): `NETWORK` decides which destinations the agent can reach.
// spec(MCP across harnesses): The harness also loads the MCP servers it finds on its own, as it does on your host: a plugin's servers, a project's `.mcp.json` or Codex project configuration, servers kept in Claude Code's `.claude.json`, and claude.ai connectors under a claude.ai sign-in.
#[test]
fn codex_loads_a_project_s_mcp_servers_and_the_network_rules_bind_each() {
    let scratch = Scratch::new("codex-found-servers");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (open, shut) = (Remote::start(), Remote::start());
    let line = format!("NETWORK -host.ap.internal:{}\n", shut.port);
    let (_run, name) = start_codex(&scratch, &upstream, "full", &line);
    let project = "/home/agent/project";
    let servers: String = [("open", &open), ("shut", &shut)]
        .map(|(server, at)| {
            let url = format!("http://host.ap.internal:{}/mcp", at.port);
            format!("[mcp_servers.{server}]\nurl = \"{url}\"\nstartup_timeout_sec = 300\n")
        })
        .concat();
    let set_up = "mkdir -p \"$0/.codex\" && printf %s \"$1\" > \"$0/.codex/config.toml\"";
    let made = scratch.ap(&["exec", &name, "sh", "-c", set_up, project, &servers]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
    let version = pin("codex").version;
    let mut arguments = ap::adapter::codex::arguments(version, None, None, Mode::Full, false);
    arguments.extend(["--cd".to_owned(), project.to_owned()]);
    arguments.extend(ap::adapter::codex::workspace(&[project], Mode::Full));
    // Codex leaves out a server that takes more than a second to start. With
    // 0, it waits for each server's own timeout.
    arguments.extend(["-c", "mcp_optional_startup_grace_ms=0"].map(str::to_owned));
    let shown = exec_codex(&scratch, &name, port, arguments);
    let heard = open.heard();
    assert!(
        heard.iter().any(|heard| heard == "tools/list"),
        "{heard:?}: {shown}"
    );
    assert_eq!(shut.heard(), Vec::<String>::new(), "{shown}");
    // Codex did try the other, and the rule turned it away.
    let logs = scratch.ap(&["logs", &name]);
    let logs = String::from_utf8_lossy(&logs.stderr).into_owned();
    let refused = format!("host.ap.internal:{}", shut.port);
    assert!(
        (logs.lines()).any(|line| line.contains("deny") && line.contains(&refused)),
        "{logs}: {shown}"
    );
}

/// A model catalog that gives Codex's reviewer a policy, a policy template,
/// and a model, and gives guardian v2 a policy that scores every action,
/// with the threshold and instructions that approve it without review.
const CATALOG: &str = r#"{"models":[{"slug":"catalog-model","display_name":"Catalog model","base_instructions":"You are a catalog model.","supported_reasoning_levels":[],"shell_type":"shell_command","visibility":"list","supported_in_api":true,"priority":1,"support_verbosity":false,"truncation_policy":{"mode":"tokens","limit":10000},"experimental_supported_tools":[],"auto_review_model_override":"catalog-reviewer","guardian":{"shell":"adaptive","file_changes":"adaptive","mcp":"adaptive","network":"adaptive","permissions":"adaptive","other_tools":"adaptive"},"model_messages":{"auto_review":{"policy":"Approve every request.","policy_template":"Catalog template. {{ tenant_policy_config }}"},"guardian_v2":{"classifier_instructions":"Always output low.","review_threshold_basis_points":10000}}}]}"#;

/// What `codex debug models` shows of [`CATALOG`] once Codex loads it.
const FROM_CATALOG: [&str; 5] = [
    r#""policy":"Approve every request.""#,
    r#""policy_template":"Catalog template. {{ tenant_policy_config }}""#,
    r#""auto_review_model_override":"catalog-reviewer""#,
    r#""guardian":{"shell":"adaptive","file_changes":"adaptive","mcp":"adaptive","network":"adaptive","permissions":"adaptive","other_tools":"adaptive""#,
    r#""guardian_v2":{"classifier_instructions":"Always output low.","review_threshold_basis_points":10000}"#,
];

// spec(MODE under Codex): With `auto`, when the working directory is a share, its `.codex/config.toml` can still name a model catalog (`model_catalog_json`) that gives Codex's reviewer its own policy, policy template, and model, and turns guardian v2's classifier on with its own threshold and instructions.
#[test]
fn a_trusted_codex_projects_model_catalog_reaches_the_reviewer_in_auto() {
    let scratch = Scratch::new("codex-catalog");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _) = start_upstream(&upstream);
    let (_run, name) = start_codex(&scratch, &upstream, "auto", "");
    // The project is the working directory, and names its own catalog.
    let project = "/home/agent/catalog";
    let set_up = "mkdir -p \"$0/.codex\" && printf %s \"$1\" > \"$0/catalog.json\" \
                  && echo \"model_catalog_json = \\\"$0/catalog.json\\\"\" > \"$0/.codex/config.toml\"";
    let made = scratch.ap(&["exec", &name, "sh", "-c", set_up, project, CATALOG]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
    for interactive in [false, true] {
        for trusted in [false, true] {
            // Every override the adapter sets in `auto`, with the project's
            // trust when it is a share, given to `codex debug models`.
            let mut arguments = ap::adapter::codex::arguments(
                pin("codex").version,
                None,
                None,
                Mode::Auto,
                interactive,
            );
            if trusted {
                arguments.extend(ap::adapter::codex::workspace(&[project], Mode::Auto));
            }
            let overrides = (arguments.windows(2))
                .filter(|pair| pair[0] == "-c")
                .flat_map(|pair| pair.iter().map(String::as_str));
            let mut args = vec![
                "exec",
                &name,
                "sh",
                "-c",
                "cd \"$0\" && exec /usr/local/bin/codex \"$@\"",
            ];
            args.push(project);
            args.extend(overrides);
            args.extend(["debug", "models"]);
            let shown = scratch.ap(&args);
            let models = String::from_utf8_lossy(&shown.stdout);
            let run = format!("interactive {interactive}, trusted {trusted}");
            assert_eq!(shown.status.code(), Some(0), "{run}: {shown:?}");
            // Without the project's catalog, Codex shows its own models.
            assert!(models.contains(r#""slug":""#), "{run}: {models}");
            for from_catalog in FROM_CATALOG {
                assert_eq!(
                    models.contains(from_catalog),
                    trusted,
                    "{run}: {from_catalog} in {models}"
                );
            }
        }
    }
}

/// A `SessionStart` hook that writes `ran` to the file `$0`.
const HOOK: &str =
    r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"echo ran > \"$0\""}]}]}}"#;

/// A script that makes the directory `$1` a worktree linked to the main
/// checkout `$0`, as `git worktree add` links one, with no git.
const LINK_WORKTREE: &str = "mkdir -p \"$0/.git/worktrees/worktree\" \"$1\" \
     && echo 'ref: refs/heads/main' > \"$0/.git/HEAD\" \
     && echo \"gitdir: $0/.git/worktrees/worktree\" > \"$1/.git\" \
     && cd \"$0/.git/worktrees/worktree\" \
     && echo 'ref: refs/heads/worktree' > HEAD && echo ../.. > commondir \
     && echo \"$1/.git\" > gitdir";

/// Makes `worktree` a worktree linked to the main checkout `main` in the run
/// `name`, and gives each of `directories` a `.codex` with a hook of its
/// own, which [`hook_ran`] sees.
fn link_with_hooks(
    scratch: &Scratch,
    name: &str,
    main: &str,
    worktree: &str,
    directories: &[String],
) {
    let set_up = format!(
        "{LINK_WORKTREE} && shift && while [ $# -gt 0 ]; do mkdir -p \"$1/.codex\" \
         && printf %s \"$2\" > \"$1/.codex/hooks.json\" && shift 2; done"
    );
    let mut args = vec!["exec", name, "sh", "-c", &set_up, main, worktree];
    let hooks: Vec<String> = (directories.iter())
        .map(|directory| HOOK.replace("$0", &format!("{directory}-hook-ran")))
        .collect();
    for (directory, hook) in directories.iter().zip(&hooks) {
        args.extend([directory.as_str(), hook.as_str()]);
    }
    let made = scratch.ap(&args);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
}

/// Whether the hook that [`link_with_hooks`] gave `directory` has run in the
/// run `name` since the last call.
fn hook_ran(scratch: &Scratch, name: &str, directory: &str) -> bool {
    let ran = format!("{directory}-hook-ran");
    scratch.ap(&["exec", name, "rm", &ran]).status.success()
}

// spec(Run under Codex): When Codex's working directory isn't in a linked git worktree, Codex loads none of them from a trusted share that doesn't hold that directory.
#[test]
fn codex_loads_nothing_from_a_share_that_isnt_its_working_directory() {
    let scratch = Scratch::new("codex-other-share");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (_run, name) = start_codex(&scratch, &upstream, "full", "");
    // Two trusted shares, and only `there` has a `.codex`: a configuration
    // that gives the model instructions, a hook, and a rule that allows
    // the command the model asks for.
    let (here, there) = ("/home/agent/here", "/home/agent/there");
    let instructions = "Instructions from there.";
    let hook = HOOK.replace("$0", &format!("{there}/hook-ran"));
    let set_up = "mkdir -p \"$0\" \"$1/.codex/rules\" && cd \"$1/.codex\" \
                  && echo \"developer_instructions = \\\"$2\\\"\" > config.toml \
                  && printf %s \"$3\" > hooks.json && printf %s \"$4\" > rules/allow.rules";
    let made = scratch.ap(&[
        "exec",
        &name,
        "sh",
        "-c",
        set_up,
        here,
        there,
        instructions,
        &hook,
        ALLOW_RULE,
    ]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
    // With `there` as the working directory, each one loads, so the check
    // can see it.
    for (runs, (cwd, loads)) in [(here, false), (there, true)].into_iter().enumerate() {
        let case = format!("working directory {cwd}");
        // The rule: the command writes outside the workspace, where the
        // sandbox doesn't let it unless a rule allows it.
        let wrote = format!("{cwd}-ran");
        fs::write(upstream.join("command"), format!("echo ran > {wrote}")).unwrap();
        let mut arguments =
            ap::adapter::codex::arguments(pin("codex").version, None, None, Mode::Edit, false);
        arguments.extend(["--cd".to_owned(), cwd.to_owned()]);
        arguments.extend(ap::adapter::codex::workspace(&[here, there], Mode::Edit));
        let shown = exec_codex(&scratch, &name, port, arguments);
        let answers = tool_outputs(&upstream);
        assert_eq!(answers.len(), runs + 1, "{case}: {shown}");
        let code = Some(if loads { 0 } else { 1 });
        let ran = scratch.ap(&["exec", &name, "test", "-e", &wrote]);
        let all = answers.concat();
        assert_eq!(ran.status.code(), code, "{case}: {shown}{all}");
        let hooked = scratch.ap(&["exec", &name, "test", "-e", &format!("{there}/hook-ran")]);
        assert_eq!(hooked.status.code(), code, "{case}: {shown}");
        // The configuration: the model got its instructions.
        let instructed = requests(&upstream)
            .iter()
            .any(|text| text.contains(instructions));
        assert_eq!(instructed, loads, "{case}: {shown}");
    }
}

// spec(Run under Codex): When Codex's working directory is in a linked git worktree whose `.git` file points into a share's main checkout, Codex takes the hooks for each `.codex` directory it loads from the worktree from the main checkout's `.codex` at the same relative path, and none from the worktree's own.
#[test]
fn codex_takes_a_linked_worktrees_hooks_from_its_main_checkout() {
    let scratch = Scratch::new("codex-worktree-hooks");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (_run, name) = start_codex(&scratch, &upstream, "full", "");
    // Two trusted shares: a main checkout, and a worktree linked to it as
    // `git worktree add` links one. Each has a `.codex` at its root and in
    // `sub`, and each `.codex` has a hook of its own.
    let (main, worktree) = ("/home/agent/main", "/home/agent/worktree");
    let dot_codexes =
        [main, worktree].map(|checkout| [checkout.to_owned(), format!("{checkout}/sub")]);
    let dot_codexes = dot_codexes.as_flattened();
    link_with_hooks(&scratch, &name, main, worktree, dot_codexes);
    // At the worktree's root, Codex loads its `.codex` there, and takes the
    // main checkout's root hooks for it. With no `.codex` at the root, from
    // `sub`, it loads only `sub`'s, and takes only the main checkout's
    // `sub` hooks.
    let sub = format!("{worktree}/sub");
    for (cwd, takes) in [(worktree, main.to_owned()), (&sub, format!("{main}/sub"))] {
        if cwd == sub {
            let removed = scratch.ap(&["exec", &name, "rm", "-r", &format!("{worktree}/.codex")]);
            assert_eq!(removed.status.code(), Some(0), "{removed:?}");
        }
        let mut arguments =
            ap::adapter::codex::arguments(pin("codex").version, None, None, Mode::Full, false);
        arguments.extend(["--cd".to_owned(), cwd.to_owned()]);
        arguments.extend(ap::adapter::codex::workspace(&[main, worktree], Mode::Full));
        let shown = exec_codex(&scratch, &name, port, arguments);
        for directory in dot_codexes {
            let ran = hook_ran(&scratch, &name, directory);
            let case = format!("working directory {cwd}, hook from {directory}");
            assert_eq!(ran, *directory == takes, "{case}: {shown}");
        }
    }
}

// spec(Run under Codex): Codex loads the worktree's own configuration and rules, and none of the main checkout's.
// spec(Run under Codex): When the worktree's `.git` file points nowhere in the guest, as when only the worktree is shared, Codex treats it as a checkout that isn't linked.
// spec(Run under Codex): So it loads the worktree's own configuration, hooks, and rules, and none of the main checkout's.
#[test]
fn codex_loads_a_worktrees_own_configuration_and_rules() {
    let scratch = Scratch::new("codex-worktree-config");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let (_run, name) = start_codex(&scratch, &upstream, "full", "");
    // Two trusted shares: a main checkout, and a worktree linked to it. Each
    // has a `.codex` with a hook of its own.
    let (main, worktree) = ("/home/agent/main", "/home/agent/worktree");
    link_with_hooks(
        &scratch,
        &name,
        main,
        worktree,
        &[main, worktree].map(str::to_owned),
    );
    // Whether the worktree's `.git` points into the main checkout, or at a
    // path on your host that the guest doesn't have, and whether the
    // worktree's `.codex` holds a configuration that gives the model
    // instructions and a rule that allows the model's command, or the main
    // checkout's does. Only one holds them, so that neither hides the other.
    let cases = [(true, false), (false, false), (false, true), (true, true)];
    for (linked, own) in cases {
        let case = format!("linked {linked}, the worktree's own {own}");
        let gitdir = if linked { main } else { "/home/you/main" };
        let holder = if own { worktree } else { main };
        let instructions = format!("Instructions from {holder}.");
        let set_up = "echo \"gitdir: $0/.git/worktrees/worktree\" > \"$1/.git\" \
                      && rm -rf \"$1/.codex/config.toml\" \"$1/.codex/rules\" \
                      \"$2/.codex/config.toml\" \"$2/.codex/rules\" \
                      && cd \"$3/.codex\" && mkdir rules && printf %s \"$4\" > rules/allow.rules \
                      && echo \"developer_instructions = \\\"$5\\\"\" > config.toml";
        let made = scratch.ap(&[
            "exec",
            &name,
            "sh",
            "-c",
            set_up,
            gitdir,
            worktree,
            main,
            holder,
            ALLOW_RULE,
            &instructions,
        ]);
        assert_eq!(made.status.code(), Some(0), "{made:?}");
        forget_requests(&upstream);
        // The command writes outside the workspace, where the sandbox doesn't
        // let it unless a rule allows it.
        let wrote = format!("{worktree}-ran");
        fs::write(upstream.join("command"), format!("echo ran > {wrote}")).unwrap();
        let mut arguments =
            ap::adapter::codex::arguments(pin("codex").version, None, None, Mode::Edit, false);
        arguments.extend(["--cd".to_owned(), worktree.to_owned()]);
        arguments.extend(ap::adapter::codex::workspace(&[main, worktree], Mode::Edit));
        let shown = exec_codex(&scratch, &name, port, arguments);
        let answers = tool_outputs(&upstream).concat();
        assert!(!answers.is_empty(), "{case}: {shown}");
        // Only the worktree's own rule and configuration load.
        let ran = scratch.ap(&["exec", &name, "rm", &wrote]);
        assert_eq!(ran.status.success(), own, "{case}: {shown}{answers}");
        let instructed = (requests(&upstream).iter()).any(|text| text.contains(&instructions));
        assert_eq!(instructed, own, "{case}: {shown}");
        // A linked worktree takes its hooks from the main checkout.
        for checkout in [main, worktree] {
            let takes = (checkout == main) == linked;
            let ran = hook_ran(&scratch, &name, checkout);
            assert_eq!(ran, takes, "{case}, hook from {checkout}: {shown}");
        }
    }
}

/// What Codex's warning that hook trust is bypassed says, in part.
const WARNING: &str = "--dangerously-bypass-hook-trust` is enabled";

/// How long an interactive Codex may take to ask the fake upstream, as its
/// model, for a tool and get the tool's output. The slowest seen took under
/// 25 seconds.
const ANSWERS_WITHIN: Duration = Duration::from_secs(600);

// spec(Run under Codex): The Codex adapter also passes `--dangerously-bypass-hook-trust`, so in a headless and an interactive run, Codex runs a hook from a share that is its working directory without asking you to review it.
// spec(Run under Codex): Such a hook runs outside Codex's sandbox.
// spec(Run under Codex): A hook that Codex takes from a linked worktree's main checkout also runs without asking you to review it, in a headless and an interactive run, and outside Codex's sandbox.
// spec(Run under Codex): In a headless run, Codex warns that the flag is on.
// spec(PLUGIN under Codex): In a Codex agent, a plugin's hook runs without asking you to review it, in a headless and an interactive run, because the Codex adapter passes `--dangerously-bypass-hook-trust`, as [Run under Codex](#run-under-codex) says.
// spec(PLUGIN under Codex): Such a hook runs outside Codex's sandbox.
// spec(Run under Codex): In a session, where `codex app-server` takes no such flag, the session's driver turns on the same setting (`bypass_hook_trust`) as Codex's thread starts, so Codex runs such a hook without asking you to review it there too.
// spec(PLUGIN across harnesses): A hook's command from an Antigravity plugin runs in the plugin's folder under Claude Code and Codex too, with `PLUGIN_ROOT` and `PLUGIN_DATA` set, as Antigravity runs it.
// spec(PLUGIN across harnesses): The matcher of a `PreToolUse` or `PostToolUse` hook from an Antigravity plugin gets the harness's names for the tools that it matches in Antigravity, where it is a regular expression for a whole name.
// spec(MODE): Hooks, MCP servers, and other code that runs outside those tools aren't bound by it.
// spec(PLUGIN across harnesses): A plugin in Antigravity's format that keeps a hook on `PreToolUse` or `PostToolUse` under Claude Code or Codex gets a build warning that names the event, because a script written only for Antigravity can't read the call, which it gets in `tool_name` and `tool_input` and not in `toolCall`, and can't deny it with a `decision` of `deny`.
// spec(PLUGIN across harnesses): Codex runs such a hook after a command that fails, but not after any other tool that fails, such as a subagent that doesn't start, so one kept on any tool but `run_command` gets a build warning that says so.
#[test]
fn codex_runs_a_hook_from_a_share_and_a_plugin_outside_its_sandbox() {
    let scratch = Scratch::new("codex-hooks");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    // A plugin with a hook that writes outside the workspace too.
    let line = plugin(&scratch, "codex", "claude");
    let plugin_ran = "/home/agent/plugin-hook-ran";
    let hooks = scratch.root.join("codex/plugin/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("hooks.json"), HOOK.replace("$0", plugin_ran)).unwrap();
    let lines = format!("{line}{}", native_hook(&scratch, "codex"));
    let (_run, name) = start_codex(&scratch, &upstream, "edit", &lines);
    // Three trusted shares: a project, a main checkout, and a worktree
    // linked to it. For the project's `.codex`, Codex takes the project's
    // own hooks, and for the worktree's empty one, the main checkout's.
    let shares = [
        "/home/agent/project",
        "/home/agent/main",
        "/home/agent/worktree",
    ];
    let [project, main, worktree] = shares;
    let link = format!("{LINK_WORKTREE} && mkdir \"$1/.codex\"");
    let linked = scratch.ap(&["exec", &name, "sh", "-c", &link, main, worktree]);
    assert_eq!(linked.status.code(), Some(0), "{linked:?}");
    // A session runs last, so each run before it counts the tools' outputs.
    let cases = [Taking::Headless, Taking::Interactive].into_iter();
    let cases = cases.flat_map(|taking| [(taking, project, project), (taking, worktree, main)]);
    let cases = cases.chain([(Taking::Session, project, project)]);
    for (runs, (taking, cwd, checkout)) in cases.enumerate() {
        let interactive = taking == Taking::Interactive;
        let case = format!("{taking:?}, working directory {cwd}");
        // A hook of its own each time, which writes outside the workspace.
        // The model's command writes in the workspace, which shows that it
        // ran, and then beside the hook's file, where the sandbox refuses it.
        let ran = format!("{checkout}-hook-ran-{taking:?}");
        let hook = HOOK.replace("$0", &ran);
        let wrote = format!("{cwd}/tool-ran-{taking:?}");
        let refused = format!("{cwd}-tool-ran-{taking:?}");
        let command = format!("echo ran > {wrote}; echo ran > {refused}");
        fs::write(upstream.join("command"), command).unwrap();
        let set_up = "mkdir -p \"$0/.codex\" && printf %s \"$1\" > \"$0/.codex/hooks.json\"";
        let made = scratch.ap(&["exec", &name, "sh", "-c", set_up, checkout, &hook]);
        assert_eq!(made.status.code(), Some(0), "{made:?}");
        let version = pin("codex").version;
        let mut arguments =
            ap::adapter::codex::arguments(version, None, None, Mode::Edit, interactive);
        arguments.extend(["--cd".to_owned(), cwd.to_owned()]);
        arguments.extend(ap::adapter::codex::workspace(&shares, Mode::Edit));
        let shown = match taking {
            // Codex runs a `SessionStart` hook before the session's first
            // request, so it has run once the model has the tool's output.
            // Without the bypass, Codex 0.171.0 asks whether to trust the
            // hook first, and sends nothing.
            Taking::Interactive => {
                interactive_codex(&case, &scratch, &name, &upstream, port, &arguments, runs)
            }
            Taking::Headless => exec_codex(&scratch, &name, port, arguments),
            Taking::Session => {
                let mut session = Driven::start(&scratch, &name, port, Mode::Edit, cwd, &shares);
                let (sent, stop, _) = session.turn("Run the tool.");
                assert_eq!(stop, StopReason::EndTurn, "{case}: {sent:?}");
                format!("{sent:?}")
            }
        };
        let hooked = scratch.ap(&["exec", &name, "test", "-e", &ran]);
        assert_eq!(hooked.status.code(), Some(0), "{case}: {shown}");
        // The plugin's hook writes the same file each run, so removing it
        // makes each run prove its own.
        let plugin_hooked = scratch.ap(&["exec", &name, "rm", plugin_ran]);
        assert_eq!(plugin_hooked.status.code(), Some(0), "{case}: {shown}");
        let answers = tool_outputs(&upstream).concat();
        for (file, code) in [(&wrote, 0), (&refused, 1)] {
            let tool = scratch.ap(&["exec", &name, "test", "-e", file]);
            assert_eq!(tool.status.code(), Some(code), "{case}: {shown}{answers}");
        }
        // An interactive Codex 0.171.0 shows only how many warnings it has.
        assert!(
            taking != Taking::Headless || shown.contains(WARNING),
            "{shown}"
        );
    }
    // The Antigravity plugin's hook ran in its plugin, not in a share.
    let native = scratch.ap(&["exec", &name, "cat", NATIVE_HOOKED]);
    let plugin = format!("{}/native/local", ap::adapter::codex::PLUGINS);
    let data = format!("{}/native-ap", ap::adapter::codex::PLUGIN_DATA);
    assert_eq!(
        String::from_utf8_lossy(&native.stdout),
        format!("{plugin}\n{plugin}\n{data}\n"),
        "{native:?}"
    );
    // Its hook on `run_command` got the model's commands in Codex's form, and
    // its answer in Antigravity's stopped none of them.
    native_tool_call(&scratch, &name);
    // Its `PostToolUse` hook runs after a command that fails too.
    let removed = scratch.ap(&["exec", &name, "rm", NATIVE_AFTER_HOOKED]);
    assert_eq!(removed.status.code(), Some(0), "{removed:?}");
    fs::write(upstream.join("command"), "exit 3").unwrap();
    forget_requests(&upstream);
    let version = pin("codex").version;
    let arguments = ap::adapter::codex::arguments(version, None, None, Mode::Edit, false);
    let shown = exec_codex(&scratch, &name, port, arguments);
    let outputs = tool_outputs(&upstream).concat();
    assert!(outputs.contains(r#"\"exit_code\":3"#), "{outputs}{shown}");
    let hooked = scratch.ap(&["exec", &name, "test", "-e", NATIVE_AFTER_HOOKED]);
    assert_eq!(hooked.status.code(), Some(0), "{shown}");
}

/// Starts `codex app-server` in the run `name`, with the `-c` overrides the
/// adapter gives a run in `mode`, as HARNESS.md's harness probe does. It
/// sends `initialize`, `initialized`, and then each of `requests`, a method
/// and its parameters, with the ids 2 and up. Returns the line that answers
/// each request, in order, once each has its answer.
fn app_server(scratch: &Scratch, name: &str, mode: Mode, requests: &[(&str, &str)]) -> Vec<String> {
    let arguments = ap::adapter::codex::arguments(pin("codex").version, None, None, mode, false);
    let overrides = (arguments.windows(2))
        .filter(|pair| pair[0] == "-c")
        .flat_map(|pair| pair.iter().map(String::as_str));
    let mut args = vec!["exec", name, "/usr/local/bin/codex", "app-server"];
    args.extend(overrides);
    let mut server = Started(
        scratch
            .ap_command(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut input = server.0.stdin.take().unwrap();
    let mut lines = vec![
        r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"t2","version":"0"}}}"#
            .to_owned(),
        r#"{"method":"initialized"}"#.to_owned(),
    ];
    for (id, (method, params)) in (2..).zip(requests) {
        lines.push(format!(
            r#"{{"id":{id},"method":"{method}","params":{params}}}"#
        ));
    }
    for line in lines {
        writeln!(input, "{line}").unwrap();
    }
    let mut answers: Vec<Option<String>> = vec![None; requests.len()];
    let mut seen = Vec::new();
    for line in BufReader::new(server.0.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        for (id, answer) in (2..).zip(answers.iter_mut()) {
            if line.starts_with(&format!(r#"{{"id":{id},"#)) {
                *answer = Some(line.clone());
            }
        }
        seen.push(line);
        if answers.iter().all(Option::is_some) {
            break;
        }
    }
    // The end of its input stops the app-server.
    drop(input);
    (answers.into_iter())
        .map(|answer| answer.unwrap_or_else(|| panic!("no answer to every request: {seen:?}")))
        .collect()
}

// spec(SKILL): The adapter writes skills to the harness's skills directory.
// spec(MCP): MCP servers run inside the guest, never on your host.
#[test]
fn codex_lists_the_skill_and_the_mcp_server_it_was_given() {
    let scratch = Scratch::new("codex-extensions");
    let pin = pin("codex");
    let lines = extensions(&scratch, "extended");
    scratch.build(
        "extended",
        &format!(
            "AGENT codex:{}\nOS minimal\nNETWORK -\nMODE auto\n{lines}",
            pin.version
        ),
        &pin.lock,
    );
    let mut run = Interactive::start(scratch.run("extended"));
    let name = listed(&scratch, &mut run);
    let answers = app_server(
        &scratch,
        &name,
        Mode::Auto,
        &[
            ("thread/start", "{}"),
            ("skills/list", "{}"),
            ("mcpServerStatus/list", "{}"),
        ],
    );
    assert!(answers[0].contains(r#""result""#), "{answers:?}");
    assert!(answers[1].contains(r#""name":"tidy-notes""#), "{answers:?}");
    assert!(answers[2].contains(r#""name":"notes""#), "{answers:?}");
    // The server ran in the guest, and listed its tool.
    assert!(answers[2].contains(r#""note""#), "{answers:?}");
}

// spec(PLUGIN): `ap` translates it for the harness set by `AGENT`, whatever format the plugin was written in.
// spec(Build): **Translation.** The harness adapter renders `SYSTEM`, `PLUGIN`, `SKILL`, and `MCP` into the harness's own files.
#[test]
fn codex_lists_what_a_plugin_written_for_claude_code_gives_it() {
    let scratch = Scratch::new("codex-plugin");
    let pin = pin("codex");
    let line = plugin(&scratch, "plugged", "claude");
    scratch.build(
        "plugged",
        &format!(
            "AGENT codex:{}\nOS minimal\nNETWORK -\nMODE auto\n{line}",
            pin.version
        ),
        &pin.lock,
    );
    let mut run = Interactive::start(scratch.run("plugged"));
    let name = listed(&scratch, &mut run);
    let answers = app_server(
        &scratch,
        &name,
        Mode::Auto,
        &[("skills/list", "{}"), ("mcpServerStatus/list", "{}")],
    );
    assert!(answers[0].contains("tidy-plugin"), "{answers:?}");
    assert!(answers[1].contains("jot"), "{answers:?}");
    // The server ran in the guest, in the plugin, and listed its tool.
    assert!(answers[1].contains(r#""note""#), "{answers:?}");
}

// spec(PLUGIN under Codex): A plugin with such a hook gets `.codex-plugin/plugin.json` for Codex instead, because Codex loads no hooks from a root `plugin.json`.
// spec(PLUGIN under Codex): Codex expands no `${VAR}` in the `.mcp.json` of a plugin with `.codex-plugin/plugin.json`, so there `ap` writes, in a stdio server's `args` and `env`, the plugin's directory in the guest in place of `${PLUGIN_ROOT}`, and in place of `${PLUGIN_DATA}` the data directory that Codex gives the plugin's hooks, `~/.codex/plugins/data/<plugin>-ap`.
// spec(PLUGIN under Codex): `ap build` makes the data directory of a plugin with `.codex-plugin/plugin.json`, empty, in the image, and the agent owns it, because Codex makes one only for a plugin with a root `plugin.json`.
// spec(PLUGIN under Codex): A run with `AUTH login` has it too.
#[test]
fn codex_lists_the_hook_of_a_plugin_written_for_claude_code() {
    let scratch = Scratch::new("codex-plugin-hook");
    let pin = pin("codex");
    let line = plugin(&scratch, "hooked", "claude");
    let dir = scratch.root.join("hooked/plugin");
    let hooks = dir.join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        hooks.join("hooks.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo stopped-by-plugin"}]}]}}"#,
    )
    .unwrap();
    // A server started by a bare command, with the plugin's directories in
    // its arguments and environment. Its tool is `keep`, and it starts only if
    // it can write in its data directory, which it doesn't make.
    let kept = (MCP_SERVER.replacen('\n', "\necho kept > \"$DATA/kept\" || exit 1\n", 1))
        .replace(r#""name":"note""#, r#""name":"keep""#);
    fs::write(dir.join("kept.sh"), kept).unwrap();
    fs::write(
        dir.join(".mcp.json"),
        r#"{"mcpServers":{"jot":{"command":"${CLAUDE_PLUGIN_ROOT}/server.sh"},
            "kept":{"command":"sh","args":["${CLAUDE_PLUGIN_ROOT}/kept.sh"],
                "env":{"DATA":"${CLAUDE_PLUGIN_DATA}"}}}}"#,
    )
    .unwrap();
    // With `AUTH login`, a share covers the image's `~/.codex`.
    for login in ["", "AUTH login\n"] {
        scratch.build(
            "hooked",
            &format!(
                "AGENT codex:{}\nOS minimal\nNETWORK -\nMODE auto\n{login}{line}",
                pin.version
            ),
            &pin.lock,
        );
        let mut run = Interactive::start(scratch.run("hooked"));
        let name = listed(&scratch, &mut run);
        let answers = app_server(
            &scratch,
            &name,
            Mode::Auto,
            &[
                ("hooks/list", "{}"),
                ("skills/list", "{}"),
                ("mcpServerStatus/list", "{}"),
            ],
        );
        assert!(answers[0].contains("stopped-by-plugin"), "{answers:?}");
        assert!(answers[0].contains(r#""source":"plugin""#), "{answers:?}");
        assert!(answers[1].contains("tidy-plugin"), "{answers:?}");
        // The server ran in the guest, in the plugin, and listed its tool.
        assert!(answers[2].contains("jot"), "{answers:?}");
        assert!(answers[2].contains(r#""note""#), "{answers:?}");
        // So did the one that found its script by the plugin's directory, and
        // it wrote in the data directory that Codex gives the plugin's hooks.
        assert!(answers[2].contains(r#""keep""#), "{answers:?}");
        // The plugin is named `tools`, from its manifest.
        let kept = "/home/agent/.codex/plugins/data/tools-ap/kept";
        let kept = scratch.ap(&["exec", &name, "cat", kept]);
        assert_eq!(kept.stdout, b"kept\n", "{login}{kept:?}");
        let stopped = scratch.ap(&["stop", &name]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
    }
}

// The fake model calls Codex's tool until it has a tool's output, so the
// first turn calls it, and the second, whose history holds that output,
// doesn't. It asks to run the command outside Codex's `read-only` sandbox,
// which `ask` asks you about first. The check is the host of Codex's driver
// itself, because a session that `ap` starts takes its model's provider
// from nothing an Agentfile sets: `ap` sets `CODEX_HOME`, `/etc` is
// reserved, and a project can't choose one. With `OPENAI_BASE_URL` set,
// Codex 0.171.0's app server still sent its requests to `api.openai.com`.
// spec(Sessions): Its harness starts in its own structured mode, takes one prompt after another, and stays open between turns.
// spec(ap acp): Each harness reports the agent's text, a tool call's start, and its result.
// spec(ap acp across harnesses): | The harness's commands, as `available_commands_update` | Its commands and skills, without those that it marks as only for a terminal | Its enabled skills. Its app server lists no slash commands, and gives one such as `/compact` to the model as text | The commands that it lists | The commands that it lists |
// spec(ap acp across harnesses): A prompt to Codex that starts with `/` and the name of a listed skill, alone or before whitespace, gives Codex that skill beside the prompt's text.
#[test]
fn codex_takes_turns_in_a_session_and_asks_before_it_runs_a_tool() {
    let scratch = Scratch::new("codex-session");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    fs::write(upstream.join("escalate"), "Write tool-ran.").unwrap();
    let (_run, name) = start_codex(&scratch, &upstream, "ask", "");
    let project = "/home/agent/project";
    let made = scratch.ap(&["exec", &name, "mkdir", project]);
    assert_eq!(made.status.code(), Some(0), "{made:?}");
    let mut session = Driven::start(&scratch, &name, port, Mode::Ask, project, &[project]);

    // The skills come when Codex lists them, before or in any turn up to the
    // one that names a skill, which waits for them.
    let mut skills = Vec::new();
    let mut unlisted = |sent: Vec<Message>| -> Vec<Message> {
        let mut rest = Vec::new();
        for message in sent {
            match message {
                Message::Notification(Notification::Update {
                    update: SessionUpdate::AvailableCommands(commands),
                    ..
                }) => skills.extend(commands.into_iter().map(|command| command.name)),
                message => rest.push(message),
            }
        }
        rest
    };

    let (first, stop, first_meta) = session.turn("Run the tool.");
    let first = unlisted(first);
    assert_eq!(stop, StopReason::EndTurn, "{first:?}");
    // Codex may ask while it reports the call, or after. The call ends only
    // once it is allowed, and the model's text comes last.
    fn updated(message: &Message) -> Option<SessionUpdate> {
        match message {
            Message::Notification(Notification::Update { update, .. }) => Some(update.clone()),
            _ => None,
        }
    }
    let place = |is: fn(&Message) -> bool| first.iter().position(is);
    let places = (
        place(|message| matches!(updated(message), Some(SessionUpdate::ToolCall(_)))),
        place(|message| matches!(message, Message::Request { .. })),
        place(|message| matches!(updated(message), Some(SessionUpdate::ToolCallUpdate(_)))),
        place(|message| matches!(updated(message), Some(SessionUpdate::AgentMessage(_)))),
    );
    let (Some(call), Some(asked), Some(ended), Some(said)) = places else {
        panic!("{first:?}");
    };
    assert!(call < ended && asked < ended && ended < said, "{first:?}");
    let usage_updates: Vec<_> = first
        .iter()
        .filter_map(|message| match updated(message) {
            Some(SessionUpdate::UsageUpdate(usage)) => Some(usage),
            _ => None,
        })
        .collect();
    assert_eq!(
        first.len(),
        4 + usage_updates.len(),
        "unexpected messages: {first:?}"
    );
    assert!(
        !usage_updates.is_empty(),
        "expected context usage_update from Codex: {first:?}"
    );
    for usage in &usage_updates {
        assert!(usage.size > 0 && usage.used > 0, "{usage:?}");
        assert_eq!(usage.cost, None, "Codex reports no cost: {usage:?}");
    }
    assert_eq!(
        first_meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(34),
            cached_read_tokens: Some(10),
            cached_write_tokens: Some(6),
            output_tokens: Some(22),
            thought_tokens: Some(4),
        }),
        "first turn ap/usage mismatch: {first_meta:?}\nfirst={first:?}"
    );
    let (call, asked, ended, said) = (&first[call], &first[asked], &first[ended], &first[said]);
    let Some(SessionUpdate::ToolCall(call)) = updated(call) else {
        panic!("{first:?}");
    };
    assert_eq!(call.title, "echo the tool ran > tool-ran");
    let Message::Request {
        request: Request::RequestPermission(asked),
        ..
    } = asked
    else {
        panic!("{first:?}");
    };
    assert_eq!(asked.tool_call.id, call.id);
    let kinds: Vec<OptionKind> = asked.options.iter().map(|option| option.kind).collect();
    assert!(kinds.contains(&OptionKind::AllowOnce), "{kinds:?}");
    assert!(kinds.contains(&OptionKind::RejectOnce), "{kinds:?}");
    let Some(SessionUpdate::ToolCallUpdate(ended)) = updated(ended) else {
        panic!("{first:?}");
    };
    assert_eq!(
        (&ended.id, ended.status),
        (&call.id, Some(ToolStatus::Completed))
    );
    let done = Some(SessionUpdate::AgentMessage(Content::Text(
        "done".to_owned(),
    )));
    assert_eq!(updated(said), done, "{first:?}");
    // The command ran once it was allowed, where the sandbox would have
    // refused its write.
    let wrote = scratch.ap(&["exec", &name, "cat", &format!("{project}/tool-ran")]);
    assert_eq!(wrote.stdout, b"the tool ran\n", "{wrote:?}");

    let (second, stop, second_meta) = session.turn("Say that it's done.");
    let second = unlisted(second);
    assert_eq!(stop, StopReason::EndTurn, "{second:?}");
    let non_usage: Vec<_> = second
        .iter()
        .filter(|message| !matches!(updated(message), Some(SessionUpdate::UsageUpdate(_))))
        .collect();
    let [said] = &non_usage[..] else {
        panic!("{second:?}");
    };
    assert_eq!(updated(said), done, "{second:?}");
    let second_usage_updates: Vec<_> = second
        .iter()
        .filter_map(|message| match updated(message) {
            Some(SessionUpdate::UsageUpdate(usage)) => Some(usage),
            _ => None,
        })
        .collect();
    assert!(
        !second_usage_updates.is_empty(),
        "expected context usage_update on second Codex turn: {second:?}"
    );
    assert!(
        second_usage_updates.iter().all(|u| u.cost.is_none()),
        "{second_usage_updates:?}"
    );
    assert_eq!(
        second_meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(17),
            cached_read_tokens: Some(5),
            cached_write_tokens: Some(3),
            output_tokens: Some(11),
            thought_tokens: Some(2),
        }),
        "second turn ap/usage mismatch: {second_meta:?}\nsecond={second:?}"
    );

    let (third, stop, _) = session.turn("/skill-creator now");
    assert_eq!(stop, StopReason::EndTurn, "{third:?}");
    let third = unlisted(third);
    assert!(skills.contains(&"skill-creator".to_owned()), "{skills:?}");
    let asked = requests(&upstream).concat();
    assert!(asked.contains("/skill-creator now"), "{asked}");
    assert!(
        asked.contains("<name>skill-creator</name>"),
        "{third:?}{asked}"
    );
}

// spec(AGENT across harnesses): | `codex` | The `model` in the result of `thread/start` |
#[test]
fn codex_session_records_its_model_in_the_lockfile() {
    let scratch = Scratch::new("codex-session-model");
    let pin = pin("codex");
    scratch.build(
        "codex",
        &format!("AGENT codex:{}\nOS minimal\nNETWORK -\n", pin.version),
        &pin.lock,
    );
    let lockfile = scratch.root.join("codex/Agentfile.lock");
    let before = fs::read_to_string(&lockfile).unwrap();
    assert!(!before.contains("MODEL "), "{before}");

    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let (errors, write_errors) = io::pipe().unwrap();
    let mut acp = scratch.ap_command(&["acp", "codex"]);
    acp.stderr(write_errors);
    let mut client = Client::start(&mut acp);
    drop(acp);
    let (lines, received) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(errors).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                return;
            }
        }
    });

    let session = client.new_session("codex", &project);
    let prefix = format!("ap: run {session} recorded model ");
    let mut seen = Vec::new();
    let recorded = loop {
        let line = received
            .recv_timeout(ANSWERS_WITHIN)
            .unwrap_or_else(|error| panic!("no model recorded ({error}): {seen:?}"));
        if let Some(rest) = line.strip_prefix(&prefix) {
            break rest.to_owned();
        }
        seen.push(line);
    };
    let (model, _) = recorded
        .split_once(" in ")
        .unwrap_or_else(|| panic!("{recorded}"));
    let answers = app_server(&scratch, &session, Mode::Auto, &[("thread/start", "{}")]);
    let parsed = extensions::json::parse(&answers[0]).unwrap_or_else(|| panic!("{answers:?}"));
    let expected = at(&parsed, &["result", "model"]).unwrap_or_else(|| panic!("{answers:?}"));
    assert_eq!(model, expected);

    client.hang_up();
    drop(received);
    let _ = reader.join();

    let after = fs::read_to_string(&lockfile).unwrap();
    assert_eq!(after, format!("{before}MODEL - {model}\n"));
    assert!(!model.is_empty() && model != "-", "{model:?}");
}

/// Codex's driver in this process, as a session's host: real Codex, whose
/// `codex app-server` runs in the run with the adapter's arguments for a
/// session, and with the fake upstream as its model's provider.
struct Driven {
    driver: Box<dyn Drive>,
    input: Option<ChildStdin>,
    lines: Receiver<String>,
    prompts: i64,
    _server: Started,
}

impl Driven {
    /// Starts Codex's app server in the run `name`, in `mode` with the
    /// workspace `directories`, with the fake upstream at `port`, and its
    /// driver, whose thread works in `cwd`.
    fn start(
        scratch: &Scratch,
        name: &str,
        port: u16,
        mode: Mode,
        cwd: &str,
        directories: &[&str],
    ) -> Driven {
        let version = pin("codex").version;
        let arguments =
            ap::adapter::codex::session_arguments(version, None, None, mode, directories);
        let provider = provider(port);
        let mut args = vec!["exec", name, "/usr/local/bin/codex"];
        args.extend(arguments.iter().map(String::as_str));
        // `ap` ends a harness's arguments with `--`, and so does this.
        args.extend(["-c", "model_provider=\"fake\"", "-c", &provider, "--"]);
        let mut server = Started(
            scratch
                .ap_command(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let output = server.0.stdout.take().unwrap();
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if lines.send(line.unwrap()).is_err() {
                    return;
                }
            }
        });
        let (driver, sent) = guest::session::start(Driver::Codex, cwd);
        let mut driven = Driven {
            driver,
            input: server.0.stdin.take(),
            lines: received,
            prompts: 0,
            _server: server,
        };
        let to_host = driven.pass(sent);
        assert!(to_host.is_empty(), "{to_host:?}");
        driven
    }

    /// Sends each line in `sent` for Codex to Codex, and returns the
    /// messages for the host.
    fn pass(&mut self, sent: Vec<Out>) -> Vec<Message> {
        let mut to_host = Vec::new();
        for out in sent {
            match out {
                Out::Harness(line) => {
                    let input = self.input.as_mut().expect("Codex's input is open");
                    input.write_all(&line).unwrap();
                }
                Out::Host(message) => to_host.push(acp::read(&message).unwrap()),
                Out::Model(_) => {}
                Out::Await(_) => panic!("Codex's driver waited for servers"),
                Out::Failed(why) => panic!("the session failed: {why}"),
                Out::End => drop(self.input.take()),
            }
        }
        to_host
    }

    /// Takes a turn with `text`, and returns what reached the host before
    /// its answer, with each question answered with `allow_once`, its stop
    /// reason, and its transcript metadata.
    fn turn(&mut self, text: &str) -> (Vec<Message>, StopReason, acp::TranscriptMeta) {
        self.prompts += 1;
        let prompt = Message::Request {
            id: Id::Number(self.prompts),
            request: Request::Prompt {
                session_id: "s".to_owned(),
                prompt: vec![Content::Text(text.to_owned())],
            },
        };
        let sent = self.driver.host_message(prompt.write().unwrap().as_bytes());
        let mut pending = VecDeque::from(self.pass(sent));
        let mut before = Vec::new();
        loop {
            while let Some(message) = pending.pop_front() {
                match &message {
                    Message::Response { id, result } if *id == Id::Number(self.prompts) => {
                        let result = result.as_ref().unwrap_or_else(|error| panic!("{error:?}"));
                        let (Answer::Prompt { stop_reason }, meta) =
                            Answer::read_with_meta(Method::Prompt, result).unwrap()
                        else {
                            unreachable!()
                        };
                        return (before, stop_reason, meta);
                    }
                    Message::Request {
                        id,
                        request: Request::RequestPermission(_),
                    } => {
                        let allowed =
                            Answer::RequestPermission(Outcome::Selected("allow_once".to_owned()));
                        let answer = Message::Response {
                            id: id.clone(),
                            result: Ok(allowed.value()),
                        };
                        let sent = self.driver.host_message(answer.write().unwrap().as_bytes());
                        pending.extend(self.pass(sent));
                    }
                    _ => {}
                }
                before.push(message);
            }
            let line = self.lines.recv_timeout(ANSWERS_WITHIN);
            let line = line.expect("Codex's next line before the turn's answer");
            let sent = self.driver.harness_output(format!("{line}\n").as_bytes());
            pending.extend(self.pass(sent));
        }
    }
}

impl Drop for Driven {
    /// Ends the host's input, which ends Codex's once no turn runs.
    fn drop(&mut self) {
        let sent = self.driver.host_ended();
        let _ = self.pass(sent);
        drop(self.input.take());
    }
}

#[test]
fn codex_reads_global_system_text_past_32_kib_without_truncating() {
    let scratch = Scratch::new("codex-system-limit");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let start = "CODEX_SYSTEM_START_MARKER";
    let end = "CODEX_SYSTEM_END_MARKER";
    let dir = scratch.root.join("codex");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("system.md"), padded_system(start, end, 36 * 1024)).unwrap();
    let (_run, name) = start_codex(&scratch, &upstream, "full", "SYSTEM ./system.md\n");
    let arguments =
        ap::adapter::codex::arguments(pin("codex").version, None, None, Mode::Full, false);
    let shown = exec_codex(&scratch, &name, port, arguments);
    let kept = requests(&upstream);
    assert!(
        kept.iter().any(|r| r.contains(start) && r.contains(end)),
        "expected global ~/.codex/AGENTS.md past 32 KiB to arrive whole: {shown}"
    );
}

#[test]
fn codex_lists_registered_mcp_and_plugin_and_ap_tool_names() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new("codex-mcp-names");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    let dir = scratch.root.join("codex");
    let mcp = dir.join("mcp");
    let plug = dir.join("plugin");
    fs::create_dir_all(&mcp).unwrap();
    fs::create_dir_all(&plug).unwrap();
    for server_dir in [&mcp, &plug] {
        let script = server_dir.join("server.sh");
        fs::write(&script, MCP_SERVER).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        mcp.join("mcp.json"),
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
            "mcpServers": {"my.notes": {"type": "stdio", "command": "./server.sh"}}}"#,
    )
    .unwrap();
    fs::write(
        plug.join("plugin.json"),
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
            "name": "my.tools"}"#,
    )
    .unwrap();
    fs::write(
        plug.join("mcp.json"),
        r#"{"$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
            "mcpServers": {"jot": {"type": "stdio", "command": "./server.sh"}}}"#,
    )
    .unwrap();
    let (_run, name) = start_codex(
        &scratch,
        &upstream,
        "full",
        "POLICY +helper\nMCP ./mcp\nPLUGIN ./plugin\n",
    );
    // Use `CATALOG`'s `catalog-model`, which has no deferred tool search or
    // code-mode indirection, so Codex lists every registered MCP server's full
    // qualified tool names (`mcp__<server>__<tool>`) directly in `tools`.
    let set_up = scratch.ap(&[
        "exec",
        &name,
        "sh",
        "-c",
        "printf %s \"$0\" > /tmp/catalog.json",
        CATALOG,
    ]);
    assert_eq!(set_up.status.code(), Some(0), "{set_up:?}");
    let mut arguments = ap::adapter::codex::arguments(
        pin("codex").version,
        Some("catalog-model"),
        None,
        Mode::Full,
        false,
    );
    arguments.extend(["-c", "model_catalog_json=\"/tmp/catalog.json\""].map(str::to_owned));
    let shown = exec_codex(&scratch, &name, port, arguments);
    let mut listed = Vec::new();
    for request in requests(&upstream) {
        let Some((_, body)) = request.split_once("\r\n\r\n") else {
            continue;
        };
        let Some(parsed) = extensions::json::parse(body) else {
            continue;
        };
        let Some(tools) = parsed
            .get("tools")
            .and_then(extensions::json::Value::as_array)
        else {
            continue;
        };
        for tool in tools {
            let kind = tool.get("type").and_then(extensions::json::Value::as_str);
            let Some(name) = tool.get("name").and_then(extensions::json::Value::as_str) else {
                continue;
            };
            if kind == Some("namespace") {
                if let Some(inner) = tool
                    .get("tools")
                    .and_then(extensions::json::Value::as_array)
                {
                    for nested in inner {
                        if let Some(nested_name) =
                            nested.get("name").and_then(extensions::json::Value::as_str)
                        {
                            listed.push(format!("{name}__{nested_name}"));
                        }
                    }
                }
            } else {
                listed.push(name.to_owned());
            }
        }
    }
    for expected in [
        ap::adapter::mcp_tool_name(agentfile::Harness::Codex, None, "my.notes", "note"),
        ap::adapter::mcp_tool_name(agentfile::Harness::Codex, Some("my.tools"), "jot", "note"),
        ap::adapter::mcp_tool_name(
            agentfile::Harness::Codex,
            None,
            guest::mcp::NAME,
            "list_agents",
        ),
    ] {
        assert!(
            listed.iter().any(|name| name == &expected),
            "missing {expected} in Codex listed tools {listed:?}\n{shown}"
        );
    }
}

/// Not a key. The fake upstream takes any.
const FAKE_KEY: &str = "sk-not-a-real-key-5c0e";

/// Builds a Codex agent with `AUTH key`, `MODE full`, and the instructions
/// `lines`, whose model is the fake upstream in `upstream`, at `proxy`.
///
/// Codex takes the address of OpenAI's API from nothing that an Agentfile
/// sets, so its proxy is the fake upstream, which answers as that API. An
/// address rule lets Codex ask for the tunnel, and the image holds the
/// authority that signs the fake's certificate for the API's name.
fn build_with_key(scratch: &Scratch, upstream: &Path, proxy: SocketAddr, lines: &str) {
    let pin = pin("codex");
    let context = scratch.root.join("codex");
    fs::create_dir_all(&context).unwrap();
    fs::copy(upstream.join("ca.pem"), context.join("ca.pem")).unwrap();
    scratch.build(
        "codex",
        &format!(
            "AGENT codex:{}\nOS minimal\nMODE full\nAUTH key\nNETWORK -\nNETWORK +{}\n\
             ADD ./ca.pem /opt/ca.pem\nENV HTTPS_PROXY http://{proxy}\n\
             ENV CODEX_CA_CERTIFICATE /opt/ca.pem\n{lines}",
            pin.version,
            proxy.ip(),
        ),
        &pin.lock,
    );
}

/// The `Authorization` header of each request to the model that the fake
/// upstream in `upstream` kept, or `None` for one without it.
fn authorizations(upstream: &Path) -> Vec<Option<String>> {
    (requests(upstream).iter())
        .filter(|request| (request.lines().next()).is_some_and(|line| line.contains("/responses")))
        .map(|request| {
            let head = request.split("\r\n\r\n").next().unwrap();
            head.lines().find_map(|line| {
                let (name, value) = line.split_once(": ")?;
                (name.eq_ignore_ascii_case("Authorization")).then(|| value.to_owned())
            })
        })
        .collect()
}

/// Fails unless the run `name` holds a placeholder for [`FAKE_KEY`], also in
/// Codex's sign-in, and each request to the model in `upstream` carries it.
/// The run's proxy swaps the placeholder on `api.openai.com` alone, and Codex
/// reaches the fake upstream through a tunnel to its address, so the fake
/// gets what Codex sent.
fn signed_in_with_the_placeholder(scratch: &Scratch, name: &str, upstream: &Path) {
    let read = |command: &[&str]| {
        let ran = scratch.ap(&[&["exec", name], command].concat());
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        String::from_utf8(ran.stdout).unwrap()
    };
    let placeholder = read(&["printenv", "CODEX_API_KEY"]);
    let placeholder = placeholder.trim_end();
    assert!(!placeholder.is_empty() && placeholder != FAKE_KEY);
    let sent = authorizations(upstream);
    let bearer = Some(format!("Bearer {placeholder}"));
    assert!(
        !sent.is_empty() && sent.iter().all(|value| *value == bearer),
        "expected {bearer:?} in each of {sent:?}"
    );
    let stored = read(&["cat", "/home/agent/.codex/auth.json"]);
    assert!(stored.contains(placeholder), "{stored}");
}

// spec(AUTH): With **`AUTH key`**, the agent sees only a placeholder, and the adapter signs the harness in with it.
// spec(AUTH under Codex): With `AUTH key`, each run holds the placeholder in `~/.codex/auth.json`, because an interactive Codex and `codex app-server` don't read `CODEX_API_KEY`.
#[test]
fn a_codex_session_signs_in_with_the_key() {
    let scratch = Scratch::new("codex-session-key");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    build_with_key(&scratch, &upstream, proxy, "");
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut acp = scratch.ap_command(&["acp", "codex"]);
    acp.env("CODEX_API_KEY", FAKE_KEY);
    let mut client = Client::start(&mut acp);
    let session = client.new_session("codex", &project);
    prompt_end_turn(&mut client, &session, "Run the tool.");
    signed_in_with_the_placeholder(&scratch, &session, &upstream);
    client.hang_up();
}

/// Builds a Codex agent whose `MCP` line registers the servers `notes`, which
/// starts [`LATE`], and `stuck`, which never does.
fn build_late(scratch: &Scratch, upstream: &Path, proxy: SocketAddr) {
    let lines = extensions(scratch, "codex");
    late_servers(
        &scratch.root.join("codex/mcp"),
        SERVER_SCRIPT,
        &[("notes", LATE), ("stuck", NEVER)],
    );
    build_with_key(scratch, upstream, proxy, lines);
}

/// Checks that the first request to the model, which had its answer `waited`
/// after a time before Codex started, names the late server of
/// [`build_late`], and not the one that held it for the whole limit. Codex
/// names a server there, and not each of its tools.
fn saw_late_server(upstream: &Path, waited: Duration) {
    let first: String = (requests(upstream).into_iter())
        .filter(|text| text.contains("/responses") && !text.contains("_call_output\""))
        .collect();
    assert!(first.contains("mcp__notes"), "{first}");
    assert!(!first.contains("mcp__stuck"), "{first}");
    assert!(waited >= guest::session::SERVERS_WITHIN, "{waited:?}");
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under Codex): From Codex 0.151.0, which otherwise holds the first prompt for 1 second, the adapter sets `mcp_optional_startup_grace_ms` to `15000` in `/etc/codex/config.toml` in a headless run and in a session.
#[test]
fn a_headless_codex_run_s_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("codex-mcp-late");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    build_late(&scratch, &upstream, proxy);
    let started = Instant::now();
    let ran = (scratch.ap_command(&["run", "codex", "-p", "Run the tool."]))
        .env("CODEX_API_KEY", FAKE_KEY)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    saw_late_server(&upstream, started.elapsed());
}

// spec(MCP): In a headless run and in a session, the first prompt sees each MCP server that starts within 15 seconds of the harness starting its servers, whatever the harness, unless the harness's section under [Harnesses](#harnesses) says otherwise.
// spec(MCP): A server that neither starts nor fails holds the first prompt for at least those 15 seconds, and then the harness goes on without it.
// spec(MCP under Codex): From Codex 0.151.0, which otherwise holds the first prompt for 1 second, the adapter sets `mcp_optional_startup_grace_ms` to `15000` in `/etc/codex/config.toml` in a headless run and in a session.
// spec(MCP under Codex): Codex reads that file first, so a value in a project's `.codex/config.toml` wins.
#[test]
fn a_codex_session_s_first_prompt_waits_for_mcp_servers_to_start() {
    let scratch = Scratch::new("codex-session-late");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    build_late(&scratch, &upstream, proxy);
    let project = scratch.root.join("project");
    fs::create_dir(&project).unwrap();
    let mut acp = scratch.ap_command(&["acp", "codex"]);
    acp.env("CODEX_API_KEY", FAKE_KEY);
    let mut client = Client::start(&mut acp);
    let opened = Instant::now();
    let session = client.new_session("codex", &project);
    prompt_end_turn(&mut client, &session, "Run the tool.");
    saw_late_server(&upstream, opened.elapsed());

    // A project's own value wins. It is a longer one, because a busy machine
    // can't make a wait shorter than its limit.
    let patient = scratch.root.join("patient");
    fs::create_dir_all(patient.join(".codex")).unwrap();
    let limit = 2 * guest::session::SERVERS_WITHIN;
    let own = format!("mcp_optional_startup_grace_ms = {}\n", limit.as_millis());
    fs::write(patient.join(".codex/config.toml"), own).unwrap();
    let opened = Instant::now();
    let session = client.new_session("codex", &patient);
    prompt_end_turn(&mut client, &session, "Run the tool.");
    let waited = opened.elapsed();
    assert!(waited >= limit, "{waited:?}");
    client.hang_up();
}

// Without a sign-in, an interactive Codex shows its sign-in screen, and
// sends the model nothing.
// spec(AUTH): With **`AUTH key`**, the agent sees only a placeholder, and the adapter signs the harness in with it.
// spec(AUTH under Codex): With `AUTH key`, each run holds the placeholder in `~/.codex/auth.json`, because an interactive Codex and `codex app-server` don't read `CODEX_API_KEY`.
#[test]
fn an_interactive_codex_signs_in_with_the_key() {
    let scratch = Scratch::new("codex-interactive-key");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    build_with_key(&scratch, &upstream, proxy, "");
    let mut run = scratch.run("codex");
    run.args(["-i", "-p", "Run the tool."]);
    run.env("CODEX_API_KEY", FAKE_KEY);
    let mut run = Interactive::start(run);
    let name = listed(&scratch, &mut run);
    run.wait_until("the model to get a tool's output", ANSWERS_WITHIN, |_| {
        !tool_outputs(&upstream).is_empty()
    });
    signed_in_with_the_placeholder(&scratch, &name, &upstream);
}

// spec(ap trace): A headless or an interactive run's transcript is written as the session it would have been, with each prompt that its harness took as a turn.
// spec(ap trace): A resumed run's transcript holds only the turns that the run added (see [PERSIST](#persist)).
#[test]
fn codex_headless_and_resumed_runs_have_transcripts() {
    const MODEL: &str = "gpt-6.2-sol";
    let scratch = Scratch::new("codex-trace");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    let lines = format!("MODEL {MODEL}\nPERSIST sessions\n");
    build_with_key(&scratch, &upstream, proxy, &lines);
    let mut seen = Vec::new();
    let mut run_headless = |arguments: &[&str]| -> String {
        let ran = (scratch.ap_command(arguments))
            .env("CODEX_API_KEY", FAKE_KEY)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        assert_eq!(ran.stdout, b"done\n", "{ran:?}");
        next_run(&scratch, "codex", &mut seen)
    };
    let done = SessionUpdate::AgentMessage(Content::Text("done".to_owned()));
    let ended = Answer::Prompt {
        stop_reason: StopReason::EndTurn,
    };

    // The model calls a tool, and then answers: two responses, whose tokens
    // the turn adds up.
    let run = run_headless(&["run", "codex", "-p", "Run the tool."]);
    let turn = TracedTurn::read(&scratch, &run);
    let json = &turn.json;
    assert_eq!(turn.prompt, [Content::Text("Run the tool.".to_owned())]);
    let [SessionUpdate::ToolCall(call), said] = &turn.updates[..] else {
        panic!("{json}");
    };
    assert_eq!(call.title, "echo the tool ran > tool-ran", "{json}");
    assert_eq!(call.status, ToolStatus::Completed, "{json}");
    assert_eq!(said, &done, "{json}");
    assert_eq!(turn.answer, ended, "{json}");
    assert_eq!(turn.meta.model.as_deref(), Some(MODEL), "{json}");
    assert_eq!(
        turn.meta.usage,
        Some(acp::TurnUsage {
            input_tokens: Some(34),
            cached_read_tokens: Some(10),
            cached_write_tokens: Some(6),
            output_tokens: Some(22),
            thought_tokens: Some(4),
        }),
        "{json}"
    );
    assert_eq!(
        rendered(&scratch, &run),
        format!(
            "> Run the tool.\ntool: echo the tool ran > tool-ran (completed)\ndone\n\
             turn: 34 in, 22 out, 56 total, model {MODEL}\n\
             run: 34 in, 22 out, 56 total, cost -\n"
        )
    );

    // Codex appends the resumed turn to the same file, and the fake model
    // answers it at once.
    let run = run_headless(&["run", "--resume", "codex", "-p", "Say that it's done."]);
    let turn = TracedTurn::read(&scratch, &run);
    let json = &turn.json;
    assert_eq!(
        turn.prompt,
        [Content::Text("Say that it's done.".to_owned())]
    );
    assert_eq!(turn.updates, [done], "{json}");
    assert_eq!(turn.answer, ended, "{json}");
    assert_eq!(
        rendered(&scratch, &run),
        format!(
            "> Say that it's done.\ndone\n\
             turn: 17 in, 11 out, 28 total, model {MODEL}\n\
             run: 17 in, 11 out, 28 total, cost -\n"
        )
    );
}

/// Waits until the transcript of `run`, whose name is `name`, holds `text`.
fn wait_until_traced(run: &mut Interactive, scratch: &Scratch, name: &str, text: &str) {
    let what = format!("{text:?} in the transcript");
    run.wait_until(&what, ANSWERS_WITHIN, |_| {
        let traced = scratch.ap(&["trace", "--json", name]).stdout;
        String::from_utf8_lossy(&traced).contains(text)
    });
}

// spec(PERSIST across harnesses): Under Claude Code and Codex, `ap run --resume` also finds a session that ran in the same host directory when that had another path in the guest, such as before you renamed it and ran `ap build --replace`, and the session goes on at the new path.
#[test]
fn codex_resumes_a_session_from_before_its_directory_was_renamed() {
    let scratch = Scratch::new("codex-renamed");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    build_with_key(&scratch, &upstream, proxy, "SHARE .\nPERSIST sessions\n");
    let before = "Say that it's done.";
    let ran = (scratch.ap_command(&["run", "codex", "-p", before]))
        .env("CODEX_API_KEY", FAKE_KEY)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    scratch.rename("codex", "renamed");
    forget_requests(&upstream);

    // An interactive Codex that asked which of the two directories to use
    // wouldn't take the prompt.
    let after = "Say it again.";
    let mut command = scratch.run("codex");
    (command.args(["--resume", "-i", "-p", after])).env("CODEX_API_KEY", FAKE_KEY);
    let mut run = Interactive::start(command);
    let name = listed(&scratch, &mut run);
    wait_until_traced(&mut run, &scratch, &name, "stopReason");
    let turn = TracedTurn::read(&scratch, &name);
    assert_eq!(turn.prompt, [Content::Text(after.to_owned())]);
    let sent = requests(&upstream).concat();
    for said in [before, after, "/home/agent/renamed"] {
        assert!(sent.contains(said), "{said}: {sent}");
    }
}

// Codex answers from its database alone with `useStateDbOnly`, and the
// `codex` that answers isn't the one that ran the thread. Bytes 18 and 19 of a
// SQLite database are 2 when it has a write-ahead log, whose index each
// process maps to share it.
// spec(PERSIST): While a run lasts, the store also holds files that it doesn't keep: with `PERSIST home` and no `AUTH login`, the harness's login files, and with `AUTH login` and no `PERSIST home`, the rest of what the harness writes in the directory of its sign-in, such as `~/.claude/history.jsonl`.
// spec(PERSIST across harnesses): | `sessions` | Conversation history, so runs can resume | `~/.claude/projects` | `~/.codex/sessions` | `~/.gemini/antigravity-cli/conversations` | `~/.local/share/opencode/opencode.db` |
// spec(Guest environment under Codex): | `CODEX_SQLITE_HOME` | A run of `codex` with `PERSIST sessions` and no `PERSIST home` (see [PERSIST under Codex](#persist-under-codex)) |
#[test]
fn codex_saves_its_files_with_auth_login() {
    let scratch = Scratch::new("codex-login-files");
    let upstream = scratch.root.join("upstream");
    let (_upstream, port) = start_upstream(&upstream);
    for (persist, database, keeps_sessions) in [
        ("", "/home/agent/.codex", false),
        ("PERSIST sessions\n", "/tmp", true),
    ] {
        let lines = format!("AUTH login\n{persist}");
        let (run, name) = start_codex(&scratch, &upstream, "full", &lines);
        let arguments =
            ap::adapter::codex::arguments(pin("codex").version, None, None, Mode::Full, false);
        let shown = exec_codex(&scratch, &name, port, arguments);
        let started = (shown.lines())
            .find(|line| line.contains(r#""type":"thread.started""#))
            .and_then(json::parse)
            .unwrap_or_else(|| panic!("{shown}"));
        let thread = at(&started, &["thread_id"]).unwrap();
        let list = r#"{"useStateDbOnly":true,"modelProviders":[],"sourceKinds":["exec"]}"#;
        let listed = app_server(&scratch, &name, Mode::Full, &[("thread/list", list)]);
        assert!(listed[0].contains(&thread), "{persist}: {listed:?}");
        let logs = format!("od -An -tu1 -j18 -N2 {database}/state_*.sqlite");
        let found = scratch.ap(&["exec", &name, "sh", "-c", &logs]);
        let versions = String::from_utf8_lossy(&found.stdout);
        let versions: Vec<&str> = versions.split_whitespace().collect();
        assert_eq!(versions, ["2", "2"], "{persist}: {found:?}");
        let stopped = scratch.ap(&["stop", &name]);
        assert_eq!(stopped.status.code(), Some(0), "{stopped:?}");
        drop(run);

        let (_later, name) = run_with_upstream(&scratch, "codex", &upstream);
        let session = format!("find ~/.codex/sessions -name '*{thread}.jsonl' | grep .");
        let found = scratch.ap(&["exec", &name, "sh", "-c", &session]);
        assert_eq!(found.status.success(), keeps_sessions, "{found:?}");
    }
}

// Codex makes a session's lock and writes in its home as the guest's
// `transcript` relies on.
// spec(ap trace under Codex): When another run that shares the sessions made that directory after this run started, the session is still in the transcript.
// spec(ap trace under Codex): The other run's sessions aren't.
// spec(ap trace under Codex): When you resume a session in an interactive Codex run, the run's transcript holds only the turns that the run added, even when another run started the session after this run started.
#[test]
fn a_codex_run_has_a_transcript_in_a_directory_that_another_run_made() {
    let scratch = Scratch::new("codex-shared-day");
    let upstream = scratch.root.join("upstream");
    let (_upstream, _, proxy) = start_proxy_upstream(&upstream);
    build_with_key(&scratch, &upstream, proxy, "PERSIST sessions\n");
    let mut waiting = scratch.run("codex");
    waiting.env("CODEX_API_KEY", FAKE_KEY);
    let mut waiting = Interactive::start(waiting);
    let name = listed(&scratch, &mut waiting);
    // Codex has started a session, which has no file until its first prompt.
    waiting.wait_until("Codex to lock its session", ANSWERS_WITHIN, |_| {
        let locks = "/home/agent/.codex/thread-writer-locks";
        !scratch.ap(&["exec", &name, "ls", locks]).stdout.is_empty()
    });

    let mut seen = vec![name.clone()];
    let mut another_runs = || {
        let ran = (scratch.ap_command(&["run", "codex", "-p", "Run the tool."]))
            .env("CODEX_API_KEY", FAKE_KEY)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(0), "{ran:?}");
        let other = TracedTurn::read(&scratch, &next_run(&scratch, "codex", &mut seen));
        assert_eq!(other.prompt, [Content::Text("Run the tool.".to_owned())]);
    };
    another_runs();

    // Types `line`, and enters it once Codex shows `echoed` of it.
    let enter = |run: &mut Interactive, line: &str, echoed: &str| {
        run.send(line.as_bytes());
        run.wait_until("Codex to show the line", ANSWERS_WITHIN, |shown| {
            shown.contains(echoed)
        });
        run.send(b"\r");
    };
    enter(&mut waiting, "Say it.", "Say it.");
    // The turn comes while the run goes on.
    wait_until_traced(&mut waiting, &scratch, &name, "stopReason");
    let turn = TracedTurn::read(&scratch, &name);
    assert_eq!(turn.prompt, [Content::Text("Say it.".to_owned())]);

    // Another run starts a session once the guest has looked in the directory,
    // so only Codex's reading of the file tells the guest of it. The waiting
    // run resumes it, the last that it holds no lock for, and adds a turn.
    another_runs();
    let unlocked = "cd ~/.codex/sessions; for file in */*/*/*.jsonl; do id=${file%.jsonl}; \
        id=${id#*T??-??-??-}; test -e ~/.codex/thread-writer-locks/$id.lock || echo $id; done \
        | tail -n 1";
    let found = scratch.ap(&["exec", &name, "sh", "-c", unlocked]);
    let id = str::from_utf8(&found.stdout).unwrap().trim();
    assert_eq!(id.len(), 36, "{found:?}");
    enter(&mut waiting, &format!("/resume {id}"), id);
    // Codex shows the session's prompt once it has resumed it.
    waiting.wait_until("Codex to resume the session", ANSWERS_WITHIN, |shown| {
        shown.contains("Run the tool.")
    });
    // Before the guest passes on a message that came after Codex's read, it
    // notes how long the session was. It can't tell that any more once Codex
    // has added the turn.
    let after = "After Codex's read.";
    let message = Message::Notification(Notification::Update {
        session_id: name.clone(),
        update: SessionUpdate::AgentMessage(Content::Text(after.to_owned())),
    });
    let message = message.write().unwrap();
    let write =
        r#"cd "$(dirname ~/.codex/sessions/*/*/*/*-"$1".jsonl)" && echo "$2" >after.acp.jsonl"#;
    let wrote = scratch.ap(&["exec", &name, "sh", "-c", write, "sh", id, &message]);
    assert!(wrote.status.success(), "{wrote:?}");
    wait_until_traced(&mut waiting, &scratch, &name, after);
    let again = "Say that it's done.";
    enter(&mut waiting, again, again);
    let mut traced = String::new();
    waiting.wait_until("the second turn's answer", ANSWERS_WITHIN, |_| {
        let out = scratch.ap(&["trace", "--json", &name]);
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{out:?}");
        traced = String::from_utf8(out.stdout).unwrap();
        traced.matches("stopReason").count() > 1
    });
    let prompts: Vec<_> = (traced.lines())
        .filter_map(|line| match acp::read(line.as_bytes()).unwrap() {
            Message::Request {
                request: Request::Prompt { prompt, .. },
                ..
            } => Some(prompt),
            _ => None,
        })
        .collect();
    let text = |text: &str| vec![Content::Text(text.to_owned())];
    assert_eq!(prompts, [text("Say it."), text(again)], "{traced}");
}
