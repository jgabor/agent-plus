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

use super::Taking;

/// The name of the executable, in `opencode-linux-x64.tar.gz`, and in
/// `/usr/local/bin`, where the adapter starts it.
pub const BINARY: &str = "opencode";

/// The instructions that the adapter doesn't write for OpenCode yet, which
/// `ap build` refuses, so that none is silently left out. It also refuses a
/// `POLICY` that allows an agent, because only `ap`'s own MCP server calls one.
pub const NOT_BUILT: [&str; 9] = [
    "SYSTEM", "MODEL", "EFFORT", "MODE", "PLUGIN", "SKILL", "MCP", "AUTH", "PERSIST",
];

/// Where OpenCode reads your user skills, each in a directory named after it.
pub const SKILLS: &str = "/home/agent/.config/opencode/skills";

/// The variable that turns OpenCode's updater off.
pub const DISABLE_AUTOUPDATE: &str = "OPENCODE_DISABLE_AUTOUPDATE";

/// The variables the adapter sets, besides the certificate variables.
pub const SET: &[&str] = &[DISABLE_AUTOUPDATE];

/// The request headers that the proxy may put a hidden secret's value in,
/// from SPEC.md's SECRET section.
pub const HEADERS: &[&str] = &["Authorization", "X-Api-Key"];

/// The variables every run of OpenCode gets: [`DISABLE_AUTOUPDATE`].
pub fn environment() -> Vec<(String, String)> {
    vec![(DISABLE_AUTOUPDATE.to_owned(), "1".to_owned())]
}

/// The arguments that start OpenCode taking its prompts as `taking` says.
pub fn arguments(taking: Taking) -> Vec<String> {
    let arguments: &[&str] = match taking {
        Taking::Headless => &["run", "--standalone"],
        Taking::Interactive => &["--standalone"],
        Taking::Session => &["acp"],
    };
    arguments.iter().map(|&one| one.to_owned()).collect()
}

/// The argument that gives an interactive OpenCode `prompt` as its first.
pub fn prompt(prompt: &[u8]) -> Vec<u8> {
    [b"--prompt=", prompt].concat()
}
