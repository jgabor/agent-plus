//! The OpenCode adapter.
//!
//! OpenCode 2.5.1 shows its first screen with no credentials, and asks
//! nothing before it, so the adapter prepares no first-launch state.
//! `--standalone` gives a start a server of its own, which ends with it.
//! Without it, OpenCode uses a background server that every start shares.
//!
//! `opencode run` reads a standard input that isn't a terminal to its end
//! before it sends its prompt, and adds what it read to it, so a headless
//! run's is closed, as the guest closes every harness's.
//!
//! `opencode` takes a project's directory as its argument, and a prompt only
//! as the value of `--prompt`. It reads `--prompt -x` as two options, so
//! [`prompt`] writes one argument.
//!
//! Each start writes [`CONFIG`], which OpenCode reads after a project's
//! configuration, so each key there wins. `opencode run` drops the variant of
//! the model that a configuration names, so a headless run gets the model as
//! `--model` too. A start in a terminal has no such option.

use agentfile::Effort;
use extensions::json::{self, Layout, Value};

use super::Taking;

/// The name of the executable, in `opencode-linux-x64.tar.gz`, and in
/// `/usr/local/bin`, where the adapter starts it.
pub const BINARY: &str = "opencode";

/// The instructions that the adapter doesn't write for OpenCode yet, which
/// `ap build` refuses, so that none is silently left out. It also refuses a
/// `POLICY` that allows an agent, because only `ap`'s own MCP server calls one.
pub const NOT_BUILT: [&str; 6] = ["MODE", "PLUGIN", "SKILL", "MCP", "AUTH", "PERSIST"];

/// Where OpenCode reads your instructions for every project.
pub const INSTRUCTIONS: &str = "/home/agent/.config/opencode/AGENTS.md";

/// The directory of [`CONFIG`], which the image holds, because a run only
/// writes a file in a directory that is there.
pub const CONFIG_DIR: &str = "/etc/opencode";

/// The file that the adapter writes at every start, which wins over a
/// project's `opencode.json`.
pub const CONFIG: &str = "/etc/opencode/opencode.json";

/// Where OpenCode reads your user skills, each in a directory named after it.
pub const SKILLS: &str = "/home/agent/.config/opencode/skills";

/// The variable that turns OpenCode's updater off.
pub const DISABLE_AUTOUPDATE: &str = "OPENCODE_DISABLE_AUTOUPDATE";

/// The variable that turns off the models that OpenCode offers for free.
pub const DISABLE_FREE_MODELS: &str = "OPENCODE_DISABLE_FREE_MODELS";

/// The providers whose free models [`DISABLE_FREE_MODELS`] turns off.
const FREE_PROVIDERS: [&str; 2] = ["opencode", "opencode-go"];

/// OpenCode's own agents that you talk to. Each can have a model of its own.
const PRIMARY_AGENTS: [&str; 2] = ["build", "plan"];

/// The variables the adapter sets, besides the certificate variables.
pub const SET: &[&str] = &[DISABLE_AUTOUPDATE, DISABLE_FREE_MODELS];

/// The request headers that the proxy may put a hidden secret's value in,
/// from SPEC.md's SECRET section.
pub const HEADERS: &[&str] = &["Authorization", "X-Api-Key"];

/// The variables a run of OpenCode with `model` gets: [`DISABLE_AUTOUPDATE`],
/// and [`DISABLE_FREE_MODELS`] when `model` is another provider's. OpenCode
/// 2.5.1 sends an interactive run's prompt to the first model it lists when
/// `model` isn't listed yet, and it lists its free models first.
pub fn environment(model: Option<&str>) -> Vec<(String, String)> {
    let provider = model.and_then(|model| model.split_once('/'));
    let others = provider.is_some_and(|(provider, _)| !FREE_PROVIDERS.contains(&provider));
    let free = others.then_some(DISABLE_FREE_MODELS);
    (std::iter::once(DISABLE_AUTOUPDATE).chain(free))
        .map(|name| (name.to_owned(), "1".to_owned()))
        .collect()
}

/// The files the adapter puts in the image: [`INSTRUCTIONS`], with the
/// `SYSTEM` texts in `system`, if there are any.
pub fn files(system: &[Vec<u8>]) -> Vec<(&'static str, Vec<u8>)> {
    match system {
        [] => Vec::new(),
        _ => vec![(INSTRUCTIONS, super::system(system))],
    }
}

/// `model` with `effort` as its variant, as OpenCode names them.
fn reference(model: Option<&str>, effort: Option<Effort>) -> Option<String> {
    let model = model?;
    Some(match effort {
        Some(effort) => format!("{model}#{}", super::effort_name(effort)),
        None => model.to_owned(),
    })
}

/// What [`CONFIG`] holds: no updates, and `model` with `effort`, for the
/// session and for each of [`PRIMARY_AGENTS`], because a project can give an
/// agent a model, which wins over the session's.
pub fn config(model: Option<&str>, effort: Option<Effort>) -> Vec<u8> {
    let object = |key: &str, value| Value::Object(vec![(key.to_owned(), value)]);
    let mut members = vec![("update".to_owned(), Value::String("disable".to_owned()))];
    if let Some(model) = reference(model, effort).map(Value::String) {
        let agents = PRIMARY_AGENTS
            .iter()
            .map(|agent| ((*agent).to_owned(), object("model", model.clone())))
            .collect();
        members.push(("model".to_owned(), model));
        members.push(("agents".to_owned(), Value::Object(agents)));
    }
    format!(
        "{}\n",
        json::text(&Value::Object(members), Layout::Indented)
    )
    .into_bytes()
}

/// The arguments that start OpenCode taking its prompts as `taking` says,
/// with `model` and `effort`, which only a headless start takes there.
pub fn arguments(taking: Taking, model: Option<&str>, effort: Option<Effort>) -> Vec<String> {
    let arguments: &[&str] = match taking {
        Taking::Headless => &["run", "--standalone"],
        Taking::Interactive => &["--standalone"],
        Taking::Session => &["acp"],
    };
    let mut arguments: Vec<String> = arguments.iter().map(|&one| one.to_owned()).collect();
    if taking == Taking::Headless
        && let Some(model) = reference(model, effort)
    {
        arguments.extend(["--model".to_owned(), model]);
    }
    arguments
}

/// The argument that gives an interactive OpenCode `prompt` as its first.
pub fn prompt(prompt: &[u8]) -> Vec<u8> {
    [b"--prompt=", prompt].concat()
}
