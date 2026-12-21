//! Replays a finished headless or interactive run of an ACP-capable harness
//! through the harness's ACP server (`session/list` and `session/load`) offline,
//! turning replayed `user_message_chunk` updates into `session/prompt` turn
//! boundaries for the host's run transcript.

use std::process::Command;
use std::time::Duration;

/// How long one replay pass (`initialize` through `session/load`) may run
/// before the guest stops the ACP server and finishes cleanly.
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// Options that steer one ACP replay pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Working directory passed to `session/list` and `session/load`.
    pub cwd: String,
    /// Optional ACP authentication method ID to use in `authenticate`.
    pub auth_method: Option<String>,
    /// Whether to attach `ap/model` from `session/load`'s `configOptions`
    /// `model`-category entry to each emitted turn's answer.
    pub read_model: bool,
    /// Specific session ID to load (e.g. from `--resume`), or `None` to pick
    /// the newest non-child session from `session/list`.
    pub target_session: Option<String>,
    /// Number of initial turns to skip (pre-run baseline on `--resume`).
    pub skip_turns: usize,
}

/// The outcome of one ACP replay pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The session ID that was loaded, if any session was found and loaded.
    pub session_id: Option<String>,
    /// Total number of turns present in the loaded session (before skipping).
    pub total_turns: usize,
    /// Emitted ACP JSON-RPC messages (each without trailing newline) for the
    /// kept turns, ready to stream as `ToHost::Acp`.
    pub messages: Vec<Vec<u8>>,
    /// Whether the replay completed cleanly (as opposed to timing out, exiting
    /// early, or failing with an ACP error).
    pub completed: bool,
}

/// Captures the pre-run baseline `(session_id, total_turns)` before a resumed
/// run starts, running `command` with `options` within `timeout`. Returns
/// `None` if no baseline could be established.
pub fn baseline(_command: Command, _options: &Options, _timeout: Duration) -> Option<(String, usize)> {
    None
}

/// Runs `command` (the harness's ACP server) offline within `timeout`,
/// authenticates when configured, lists and loads the session, converts
/// `user_message_chunk` updates into `session/prompt` turns, and returns the
/// emitted ACP messages.
pub fn run(_command: Command, _options: &Options, _timeout: Duration) -> Outcome {
    Outcome {
        session_id: None,
        total_turns: 0,
        messages: Vec::new(),
        completed: false,
    }
}
