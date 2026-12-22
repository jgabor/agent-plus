//! `ap discard <agent | run>`, from SPEC.md's `SHARE` section. It throws a
//! finished run's pending changes away, with the partial copy that a killed
//! `ap apply` left beside your file. It refuses while the run is active,
//! whose share server may still be writing them. It waits for any other
//! `ap apply`, `ap discard`, `ap rm --force`, `ap reset --force`, or
//! `ap build --replace`, of any run.

use ap::{output, pending};
use store::{Held, Runs};

use super::diff::resolve;

/// Discards the run's changes, and returns the exit status.
pub fn run(name: &str) -> u8 {
    match discard(name) {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(format_args!("ap: {message}"));
            1
        }
    }
}

fn discard(name: &str) -> Result<(), String> {
    let (root, run) = resolve(name)?;
    let Some(run) = run else {
        return Ok(());
    };
    let runs = Runs::new(&root);
    if runs.active(&run).map_err(|error| error.to_string())? {
        return Err(format!(
            "run {run} is active, so its changes stay. Stop it with `ap stop {run}` first"
        ));
    }
    let _held = hold_pending(&runs)?;
    pending::discard(&runs, &run)
        .map_err(|error| format!("can't discard the changes of run {run}: {error}"))
}

/// Takes the store's lock on pending changes, which `ap apply`,
/// `ap discard`, `ap rm --force`, `ap reset --force`, and
/// `ap build --replace` hold until they finish, and says so if it waits for
/// another.
pub(super) fn hold_pending(runs: &Runs) -> Result<Option<Held>, String> {
    let waiting = || {
        output::eprintln("ap: waiting for another `ap` command to finish with the pending changes")
    };
    (runs.hold_pending(waiting)).map_err(|error| format!("can't lock the pending changes: {error}"))
}
