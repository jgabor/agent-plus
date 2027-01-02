//! `ap reset <agent>`, from SPEC.md's `ap reset` and PERSIST sections. It
//! deletes what `ap rm` deletes beside the agent: the persisted state, with
//! the sign-in, and the finished runs, with their logs, their transcripts,
//! and, given `--force`, their pending changes. It keeps the agent's record
//! and its layers.
//!
//! `ap reset <digest>`, from its Grants section, does the same for an image
//! with no local Agentfile, and keeps its approval. No record says that the
//! store knows such an image, so it fails if it finds nothing to delete and
//! no approval.
//!
//! It refuses while a run of the agent is active, even with `--force`,
//! because the run reads and writes the state. It holds the agent's lock
//! from before it looks at the runs until it has deleted them, so no run of
//! the agent becomes active meanwhile, and a run that held the lock first is
//! active by then. A run makes and opens the agent's state only once it holds
//! the lock, so it never serves state that `ap reset` deleted.
//!
//! It first waits for any `ap apply` or `ap discard`, as `ap rm` does.

use super::rm;

/// Resets the agent, or the image with this digest, and returns the exit
/// status. With `force`, it deletes the pending changes of its runs too.
pub fn run(name: &str, force: bool) -> u8 {
    rm::status(reset(name, force))
}

fn reset(name: &str, force: bool) -> Result<(), String> {
    let root = rm::root()?;
    if !::store::names_image(name) {
        return Err(rm::unknown(name));
    }
    let runs = ::store::Runs::new(&root);
    let agents = ::store::Agents::new(&root);
    let (_held, lock) = rm::hold(&runs, &agents, name)?;
    let read = |error: std::io::Error| {
        std::io::Error::new(
            error.kind(),
            format!("can't read the runs of {name}: {error}"),
        )
    };
    let reset = agents
        .keep_then(&lock, || {
            let active = rm::runs_where(&runs, name, |run| runs.active(run)).map_err(read)?;
            if !active.is_empty() {
                return Ok(Err(format!(
                    "ap: {} has active runs, so nothing is reset. \
                     Stop them first:\n{}",
                    ap::store::called(name),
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
            let removed = rm::remove_runs_and_state(&root, &runs, name, force)?;
            if !removed && ::store::is_digest(name) {
                let image = ::store::Subject::Image(name.to_owned());
                if ::store::Approvals::new(&root).get(image)?.is_none() {
                    return Ok(Err(format!("ap: the store has nothing under {name}")));
                }
            }
            Ok(Ok(()))
        })
        .map_err(|error| format!("ap: {error}"))?;
    let (reset, unreadable) = reset.ok_or_else(|| rm::unknown(name))?;
    reset?;
    rm::warn_not_freed(&unreadable);
    Ok(())
}
