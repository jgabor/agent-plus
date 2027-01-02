//! `ap rm <agent>`, from SPEC.md's `ap rm` section. It removes the agent's
//! record, even one that can't be read, and frees the layers no other agent
//! uses, as the Build section says. The approval stays, because it belongs to
//! the Agentfile's path and not to the agent.
//!
//! It also removes the agent's finished runs, their logs, and their
//! transcripts. An active run keeps its log and transcript, until `ap rm` of
//! that name runs again, which then removes them even though the agent is
//! gone. A record that doesn't say whose run it is stays, with all that the
//! run left, and stops nothing.
//!
//! It holds the agent's lock until it has removed the runs. A run of the
//! agent that starts meanwhile either finds its agent gone, and fails before
//! its VM starts, or holds the lock first. Then `ap rm` waits until the run
//! is active and has opened its layers.
//!
//! It refuses, and removes nothing, while any run of the agent has pending
//! changes, as the SHARE section says, so they can still be found by the
//! agent's name. That holds for the runs an earlier `ap rm` left, too.
//! `ap rm --force` deletes the pending changes of the finished runs it
//! removes. An active run keeps them, as it keeps its log, because its
//! share server may still be writing them.
//!
//! With or without `--force`, it waits for any `ap apply` or `ap discard`,
//! because an `ap apply` still uses its run's pending directory once every
//! change in it has landed. It holds nothing while it waits for one of them,
//! or for a run that is starting, so it has removed nothing yet, no run waits
//! to start, and no command on another agent waits for that run.
//!
//! It also removes the agent's persisted state, as the PERSIST section
//! says, with the runs and under the same lock. An active run's share
//! server may still be writing it, so while any run of the agent is active
//! it stays, as that run's log does, until `ap rm` of that name runs again,
//! or `ap build` gives the name to a new agent, which never gets the state.
//! The repositories the agent kept are part of its home, so the layers they
//! depend on are freed with the agent's own.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ap::output;

use super::discard::hold_pending;

/// Reads the arguments of `ap rm` and `ap reset`: an optional `--force`,
/// then one agent's name, or an image's digest, and returns the name and
/// whether `--force` was given. Anything else is bad usage.
pub fn parse(args: &[OsString]) -> Option<(String, bool)> {
    let (force, args) = match args {
        [flag, rest @ ..] if flag == "--force" => (true, rest),
        _ => (false, args),
    };
    match args {
        [name] if !name.as_encoded_bytes().starts_with(b"-") => {
            Some((name.to_str()?.to_string(), force))
        }
        _ => None,
    }
}

/// Removes the agent, and returns the exit status. With `force`, it removes
/// the agent even while its runs have pending changes, and deletes them.
pub fn run(name: &str, force: bool) -> u8 {
    status(remove(name, force))
}

/// The exit status of `ap rm` or `ap reset`, which say why they failed on
/// standard error.
pub fn status(result: Result<(), String>) -> u8 {
    match result {
        Ok(()) => 0,
        Err(message) => {
            output::eprintln(message);
            1
        }
    }
}

/// The store's root.
pub fn root() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME");
    ap::store::default_root(
        std::env::var_os("XDG_DATA_HOME").as_deref(),
        home.as_deref(),
    )
    .ok_or_else(|| "ap: HOME isn't an absolute path, so there's no place for the store".into())
}

/// Says that the store has no agent named `name`.
pub fn unknown(name: &str) -> String {
    let shown = agentfile::print_argument(name);
    format!("ap: no agent named {shown}")
}

/// Says that nothing is `done` because of the runs in `pending` of `name`,
/// an agent or an image's digest, which have pending changes.
pub fn pending(name: &str, done: &str, pending: &[String]) -> String {
    format!(
        "ap: {} has pending changes, so nothing is {done}. \
         Apply or discard them first:\n{}",
        ap::store::called(name),
        pending.join("\n")
    )
}

/// Takes the store's lock on pending changes, which `ap apply` and
/// `ap discard` hold until they finish, and the lock on `name`, an agent or
/// an image's digest. A run of either holds its lock while it starts. This
/// holds neither lock while it waits for the other.
pub fn hold(
    runs: &::store::Runs,
    agents: &::store::Agents,
    name: &str,
) -> Result<(Option<::store::Held>, ::store::AgentLock), String> {
    let failed = |error: std::io::Error| format!("ap: {error}");
    loop {
        let held = hold_pending(runs).map_err(|error| format!("ap: {error}"))?;
        if let Some(lock) = agents.try_lock(name).map_err(failed)? {
            return Ok((held, lock));
        }
        drop(held);
        drop(agents.lock(name).map_err(failed)?);
    }
}

/// Warns that no layer was freed because of `unreadable`, the records of
/// agents that can't be read.
pub fn warn_not_freed(unreadable: &[::store::Unreadable]) {
    for ::store::Unreadable { name, error } in unreadable {
        let warning = ap::store::warning(format_args!(
            "{error}, so no layer was freed, because {name} may need it. \
             To replace this record, build {name} with `--replace`, or remove it with `ap rm {name}`"
        ));
        output::eprintln(format_args!("ap: {warning}"));
    }
}

fn remove(name: &str, force: bool) -> Result<(), String> {
    let root = root()?;
    if !::store::valid_name(name) {
        return Err(unknown(name));
    }
    let runs = ::store::Runs::new(&root);
    let agents = ::store::Agents::new(&root);
    let (_held, lock) = hold(&runs, &agents, name)?;
    let pending_runs = match force {
        true => Vec::new(),
        false => runs_where(&runs, name, |run| runs.has_pending(run))
            .map_err(|error| format!("ap: can't read the runs of {name}: {error}"))?,
    };
    if !pending_runs.is_empty() {
        return Err(pending(name, "removed", &pending_runs));
    }
    // The runs go before the lock does, so no run of the agent starts while
    // they are looked at, and none is found finished before it has begun.
    // An agent removed while it ran leaves that run's log and the agent's
    // state, which go now.
    let (removed, left, unreadable) = agents
        .remove_then(&lock, || remove_runs_and_state(&root, &runs, name, force))
        .map_err(|error| format!("ap: {error}"))?;
    if !removed && !left {
        return Err(unknown(name));
    }
    warn_not_freed(&unreadable);
    Ok(())
}

/// The names of the runs of the agent `name` for which `has` is true,
/// newest first.
pub fn runs_where(
    runs: &::store::Runs,
    name: &str,
    mut has: impl FnMut(&str) -> std::io::Result<bool>,
) -> std::io::Result<Vec<String>> {
    let mut found = Vec::new();
    for run in runs.list()?.runs {
        if run.agent == name && has(&run.name)? {
            found.push(run);
        }
    }
    found.sort_by(|a, b| b.started.cmp(&a.started).then(a.name.cmp(&b.name)));
    Ok(found.into_iter().map(|run| run.name).collect())
}

/// Removes the finished runs of the agent `name`, as [`remove_runs`] does,
/// then its persisted state, unless a run of the agent is still active. It
/// returns whether it removed anything.
pub fn remove_runs_and_state(
    root: &Path,
    runs: &::store::Runs,
    name: &str,
    force: bool,
) -> std::io::Result<bool> {
    let (removed, active) = remove_runs(runs, name, force).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("can't remove the runs of {name}: {error}"),
        )
    })?;
    if active {
        return Ok(removed > 0);
    }
    let state = ap::store::remove_state(root, name).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("can't remove the persisted state of {name}: {error}"),
        )
    })?;
    Ok(removed > 0 || state)
}

/// Fails if the store has state of `name`, an agent that was removed, and a
/// run of it is active, which may still be writing the state.
pub fn check_left_state(root: &Path, runs: &::store::Runs, name: &str) -> Result<(), String> {
    let read = |error: std::io::Error| format!("can't read the runs of {name}: {error}");
    if !(::store::state(root, name).try_exists())
        .map_err(|error| format!("can't read the persisted state of {name}: {error}"))?
    {
        return Ok(());
    }
    let active = runs_where(runs, name, |run| runs.active(run)).map_err(read)?;
    match active.is_empty() {
        true => Ok(()),
        false => Err(format!(
            "agent {name} was removed, but its runs are still active and use its persisted \
             state. Stop them first:\n{}",
            active.join("\n")
        )),
    }
}

/// Removes the state that `name`, an agent that was removed, left in the
/// store, as when a run of it was active, or `ap rm` was killed. It fails as
/// [`check_left_state`] does. The caller holds the agent's lock, so no run of
/// it starts meanwhile. The removal survives a power loss, even one that an
/// earlier `ap rm` made, so that no agent recorded after it finds the state.
pub fn remove_left_state(root: &Path, runs: &::store::Runs, name: &str) -> Result<(), String> {
    check_left_state(root, runs, name)?;
    let removed = ap::store::remove_state(root, name).and_then(|_| {
        match std::fs::File::open(root.join("state")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            states => states?.sync_all(),
        }
    });
    removed.map_err(|error| format!("can't remove the persisted state of {name}: {error}"))
}

/// Removes the finished runs of the agent `name`, their logs, and their
/// pending changes, and returns how many it removed, and whether a run of
/// the agent is still active. Without `force`, it keeps a run with pending
/// changes, which a run that finished after the check can have. The changes
/// go first, so a failure leaves them findable by the run's name.
fn remove_runs(runs: &::store::Runs, name: &str, force: bool) -> std::io::Result<(usize, bool)> {
    let mut removed = 0;
    let mut active = false;
    for run in (runs.list()?.runs.into_iter()).filter(|run| run.agent == name) {
        if runs.active(&run.name)? {
            active = true;
        } else {
            if !force && runs.has_pending(&run.name)? {
                continue;
            }
            ap::pending::discard(runs, &run.name)?;
            runs.remove(&run.name)?;
            removed += 1;
        }
    }
    Ok((removed, active))
}
