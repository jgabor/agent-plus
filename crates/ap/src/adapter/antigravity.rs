//! The Antigravity adapter.
//!
//! Its files are the global instructions from `SYSTEM`, and the user settings
//! that mark onboarding complete, trust the run's working directory, and pick
//! the Gemini API provider under `AUTH key`. Its environment turns automatic
//! updates off with `AGY_CLI_DISABLE_AUTO_UPDATE=true`, because Antigravity
//! 1.5.30 still spawns its background updater when the variable is `"1"`.

use extensions::json::{self, Layout, Value};

use super::Taking;

/// The executable inside `agy_cli_linux_x64.tar.gz`.
pub const ARCHIVE_MEMBER: &str = "antigravity";
/// The command name in `/usr/local/bin` that the adapter starts.
pub const BINARY: &str = "agy";

/// Where `SYSTEM` goes.
pub const INSTRUCTIONS: &str = "/home/agent/.gemini/AGENTS.md";
/// Antigravity's configuration directory, which holds [`INSTRUCTIONS`],
/// [`SETTINGS`], [`SKILLS`], [`MCP_CONFIG`], [`PLUGINS`], and [`SESSIONS`].
pub const CONFIG_DIR: &str = "/home/agent/.gemini";
/// The user settings, where Antigravity 1.5.30 reads `modelProvider`,
/// `onboardingComplete`, and `trustedWorkspaces`.
pub const SETTINGS: &str = "/home/agent/.gemini/antigravity-cli/settings.json";
/// Where Antigravity reads user skills.
pub const SKILLS: &str = "/home/agent/.gemini/config/skills";
/// Where Antigravity reads user MCP servers.
pub const MCP_CONFIG: &str = "/home/agent/.gemini/config/mcp_config.json";
/// Where Antigravity reads user plugins.
pub const PLUGINS: &str = "/home/agent/.gemini/config/plugins";
/// Where Antigravity stores conversations.
pub const SESSIONS: &str = "/home/agent/.gemini/antigravity-cli/conversations";

/// The variable that turns Antigravity's background updater off. Antigravity
/// 1.5.30 disables updates when it is `"true"`, and spawns the updater for
/// `"1"`.
pub const DISABLE_AUTO_UPDATE: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

/// The variables the adapter sets, besides the certificate variables.
pub const SET: &[&str] = &[DISABLE_AUTO_UPDATE];

/// The variables Antigravity reads for sign-in.
pub const SIGN_IN: &[&str] = &["GEMINI_API_KEY"];

/// The variable that `AUTH key` reads on your host and sets in the guest.
/// Antigravity 1.5.30 sends it in `x-goog-api-key` to
/// `generativelanguage.googleapis.com`.
pub const KEY: &str = "GEMINI_API_KEY";
/// The hosts the proxy swaps the key's value in on.
pub const KEY_HOSTS: &[&str] = &["generativelanguage.googleapis.com"];

/// The request headers that the proxy may put a hidden secret's value in,
/// from SPEC.md's SECRET section. Antigravity sends its key in
/// `X-Goog-Api-Key`, in addition to `Authorization` and `X-Api-Key`.
pub const HEADERS: &[&str] = &["Authorization", "X-Api-Key", "X-Goog-Api-Key"];

/// The hosts Antigravity connects to for its model.
pub const HOSTS: &[&str] = &["generativelanguage.googleapis.com"];

/// The variables every run of Antigravity gets: [`DISABLE_AUTO_UPDATE`].
pub fn environment() -> Vec<(String, String)> {
    vec![(DISABLE_AUTO_UPDATE.to_owned(), "true".to_owned())]
}

/// The files the adapter puts in the configuration layer, by guest path:
/// `SYSTEM`'s values in [`INSTRUCTIONS`], if there are any, then [`SETTINGS`]
/// with onboarding done and `/home/agent` trusted.
pub fn files(system: &[Vec<u8>]) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = Vec::new();
    if !system.is_empty() {
        files.push((INSTRUCTIONS, super::system(system)));
    }
    files.push((SETTINGS, settings("/home/agent", false)));
    files
}

/// What [`SETTINGS`] holds for a run starting in `directory`: onboarding
/// marked complete, `directory` (normalized) listed in `trustedWorkspaces`,
/// and with `api_key` (`AUTH key`), `"modelProvider": "gemini"` so
/// Antigravity uses `GEMINI_API_KEY` instead of starting Google sign-in.
pub fn settings(directory: &str, api_key: bool) -> Vec<u8> {
    let mut members = Vec::new();
    if api_key {
        members.push((
            "modelProvider".to_owned(),
            Value::String("gemini".to_owned()),
        ));
    }
    members.push(("onboardingComplete".to_owned(), Value::Bool(true)));
    members.push((
        "trustedWorkspaces".to_owned(),
        Value::Array(vec![Value::String(normalized(directory))]),
    ));
    let state = Value::Object(members);
    format!("{}\n", json::text(&state, Layout::Indented)).into_bytes()
}

/// `state`, Antigravity's settings as [`SETTINGS`] holds it, with what a run
/// adds to it, or `None` when it holds that already, or isn't a JSON object
/// whose `trustedWorkspaces`, if present, is an array. The run ensures
/// `onboardingComplete` is `true`, trusts `directory` (normalized), sets
/// `modelProvider` when `run` sets it, and clears `"modelProvider": "gemini"`
/// when `run` omits it so switching a persisted home off `AUTH key` doesn't
/// keep it on the API-key provider.
pub fn added(state: &[u8], run: &[u8], directory: &str) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(state).ok()?;
    let mut state = json::parse(text)?;
    let after = &text[text.trim_ascii_end().len()..];
    let provider = (std::str::from_utf8(run).ok())
        .and_then(json::parse)
        .and_then(|run| run.get("modelProvider")?.as_str().map(str::to_owned));
    let Value::Object(members) = &mut state else {
        return None;
    };
    let mut changed = false;
    if let Some(provider) = provider {
        let current = super::json_member(members, "modelProvider", Value::Null);
        let wanted = Value::String(provider);
        changed |= *current != wanted;
        *current = wanted;
    } else if members
        .iter()
        .rposition(|(k, _)| k == "modelProvider")
        .is_some_and(|i| members[i].1.as_str() == Some("gemini"))
    {
        members.retain(|(k, _)| k != "modelProvider");
        changed = true;
    }
    let onboarding = super::json_member(members, "onboardingComplete", Value::Null);
    changed |= *onboarding != Value::Bool(true);
    *onboarding = Value::Bool(true);
    let Value::Array(trusted) =
        super::json_member(members, "trustedWorkspaces", Value::Array(Vec::new()))
    else {
        return None;
    };
    let path = Value::String(normalized(directory));
    if !trusted.contains(&path) {
        trusted.push(path);
        changed = true;
    }
    changed.then(|| format!("{}{after}", json::text(&state, Layout::Indented)).into_bytes())
}

/// The arguments after `agy` for how it is `taking` its prompts.
pub fn arguments(taking: Taking) -> Vec<String> {
    match taking {
        Taking::Interactive => Vec::new(),
        Taking::Headless => vec!["-p".to_owned()],
        Taking::Session => vec!["acp".to_owned()],
    }
}

/// `directory` as an absolute normalized path, with `.` and `..` resolved and
/// no trailing slash unless it is `/`.
fn normalized(directory: &str) -> String {
    let parts = super::parts(directory);
    match parts.is_empty() {
        true => "/".to_owned(),
        false => format!("/{}", parts.join("/")),
    }
}
