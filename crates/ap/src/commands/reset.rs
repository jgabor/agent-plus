//! `ap reset <agent>`, from SPEC.md's `ap reset` and PERSIST sections. It
//! deletes what `ap rm` deletes beside the agent: the persisted state, with
//! the sign-in, and the finished runs, with their logs, their transcripts,
//! and, given `--force`, their pending changes. It keeps the agent's record
//! and its layers.
//!
//! It refuses while a run of the agent is active, even with `--force`,
//! because the run reads and writes the state. It holds the lock on the
//! store's agents from before it looks at the runs until it has deleted
//! them, so no run of the agent becomes active meanwhile, and a run that
//! held the lock first is active by then. A run makes and opens the agent's
//! state only once it holds the lock, so it never serves state that
//! `ap reset` deleted.
//!
//! With `--force`, it first waits for any `ap apply` or `ap discard`, as
//! `ap rm --force` does.

use super::rm;

/// Resets the agent, and returns the exit status. With `force`, it deletes
/// the pending changes of the agent's runs too.
pub fn run(name: &str, force: bool) -> u8 {
    rm::status(reset(name, force))
}

fn reset(name: &str, force: bool) -> Result<(), String> {
    let root = rm::root()?;
    if !::store::valid_name(name) {
        return Err(rm::unknown(name));
    }
    let runs = ::store::Runs::new(&root);
    let _held = rm::hold_forced(&runs, force)?;
    let read = |error: std::io::Error| {
        std::io::Error::new(
            error.kind(),
            format!("can't read the runs of {name}: {error}"),
        )
    };
    let reset = ::store::Agents::new(&root)
        .keep_then(name, || {
            let active = rm::runs_where(&runs, name, |run| runs.active(run)).map_err(read)?;
            if !active.is_empty() {
                return Ok(Err(format!(
                    "ap: agent {name} has active runs, so nothing is reset. \
                     Stop them first:\n{}",
                    active.join("\n")
                )));
            }
            if !force {
                let pending =
                    rm::runs_where(&runs, name, |run| runs.has_pending(run)).map_err(read)?;
                if !pending.is_empty() {
                    return Ok(Err(rm::pending(name, "reset", &pending)));
                }
            }
            rm::remove_runs_and_state(&root, &runs, name, force)?;
            Ok(Ok(()))
        })
        .map_err(|error| format!("ap: {error}"))?;
    reset.unwrap_or_else(|| Err(rm::unknown(name)))
}
