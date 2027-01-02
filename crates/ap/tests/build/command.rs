use store::Runs;

use super::*;

// spec(Build): `ap build [path]` reads the Agentfile in `path` (default: the current directory) and writes an image into the local store.
#[test]
fn build_reads_the_agentfile_in_path() {
    let scratch = Scratch::new("in-path");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    let out = scratch.build(&scratch.root, &["notes"]);
    assert!(out.ends_with("agent notes\n"), "{out}");
    let agent = scratch.agent("notes");
    assert_eq!(agent.directory, dir.to_str().unwrap());
    // The OS, the harness, the `ADD` layer, and the harness configuration.
    assert_eq!(agent.layers.len(), 4);
    assert_eq!(scratch.layer_files().len(), 4);
}

// spec(Build): `ap build [path]` reads the Agentfile in `path` (default: the current directory) and writes an image into the local store.
#[test]
fn build_defaults_to_the_current_directory() {
    let scratch = Scratch::new("current");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(scratch.agent("notes").directory, dir.to_str().unwrap());
}

#[test]
fn build_without_an_agentfile_fails() {
    let scratch = Scratch::new("no-agentfile");
    fs::create_dir(scratch.root.join("empty")).unwrap();
    let output = scratch.ap(&scratch.root, &["build", "empty"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("no Agentfile"),
        "{}",
        stderr(&output)
    );
}

// spec(Build): **Name.** The image is named after the Agentfile's directory.
// spec(Build): `ap build -t <name>` overrides it.
#[test]
fn the_name_comes_from_the_directory_or_t() {
    let scratch = Scratch::new("name");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    scratch.build(&dir, &[]);
    scratch.build(&dir, &["-t", "reviewer"]);
    let names: Vec<String> = scratch
        .agents()
        .list()
        .unwrap()
        .agents
        .into_iter()
        .map(|agent| agent.name)
        .collect();
    assert_eq!(names, ["notes", "reviewer"]);
}

// spec(Build): A directory name that doesn't fit needs `-t`.
#[test]
fn a_directory_name_that_does_not_fit_needs_t() {
    let scratch = Scratch::new("bad-name");
    let dir = scratch.project("My Notes", "AGENT claude\nOS minimal\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("-t"), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    scratch.build(&dir, &["-t", "my-notes"]);
    assert_eq!(scratch.agent("my-notes").directory, dir.to_str().unwrap());
}

#[test]
fn an_invalid_t_name_fails() {
    let scratch = Scratch::new("bad-t");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let output = scratch.ap(&dir, &["build", "-t", "Notes"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("Notes"), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(ap build): An empty `<path>`, or a second `--exe`, is bad usage.
#[test]
fn bad_usage_exits_2() {
    let scratch = Scratch::new("usage");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    for args in [
        &["build", "--nope"][..],
        &["build", "-t"],
        &["build", "a", "b"],
        &["build", "--strict", "--strict"],
        &["build", "--replace", "--replace"],
        &["build", "--exe="],
        &["build", "--exe", "--exe"],
        &["build", "--exe", "--exe=notes.run"],
        &["update", "--exe"],
    ] {
        let output = scratch.ap(&dir, args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(stderr(&output).contains("ap build"), "{args:?}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn an_export_is_not_built_yet_on_macos() {
    let scratch = Scratch::new("export-macos");
    let dir = scratch.project("notes", "AGENT codex\nOS minimal\n");
    let output = scratch.ap(&dir, &["build", "--exe"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr(&output);
    assert!(stderr.contains("not built yet on macOS"), "{stderr}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn the_usage_message_lists_build() {
    let scratch = Scratch::new("usage-lists");
    let output = scratch.ap(&scratch.root, &[]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains(
            "ap build [--strict] [--replace] [--approve=file] [--exe[=path]] [-t name] [dir]"
        ),
        "{}",
        stderr(&output)
    );
}

// spec(Build): The store remembers which directory each name was built from, and building a different directory under an existing name is an error.
#[test]
fn another_directory_under_a_name_fails() {
    let scratch = Scratch::new("taken");
    let first = scratch.project("one", "AGENT claude\nOS minimal\n");
    let second = scratch.project("two", "AGENT codex\nOS minimal\n");
    scratch.build(&first, &["-t", "agent"]);
    let output = scratch.ap(&second, &["build", "-t", "agent"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("agent"), "{}", stderr(&output));
    assert_eq!(scratch.agent("agent").directory, first.to_str().unwrap());
}

// spec(Build): If you moved the directory, `ap build --replace` takes over the name and keeps the agent's persisted state, and history and pending changes for paths under the old directory move to the new one.
#[test]
fn replace_takes_over_a_name_from_a_moved_directory() {
    let scratch = Scratch::new("replace");
    let old = scratch.project("old", "AGENT claude\nOS minimal\nSYSTEM \"before\"\n");
    scratch.build(&old, &["-t", "agent"]);
    let before = scratch.agent("agent");
    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    scratch.write_agentfile(&moved, "AGENT claude\nOS minimal\nSYSTEM \"after\"\n");

    let output = scratch.ap(&moved, &["build", "-t", "agent"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("--replace"), "{}", stderr(&output));
    assert_eq!(scratch.agent("agent"), before);

    let out = scratch.build(&moved, &["--replace", "-t", "agent"]);
    assert!(out.ends_with("agent agent\n"), "{out}");
    let after = scratch.agent("agent");
    assert_eq!(after.directory, moved.to_str().unwrap());
    assert!(holds(&scratch.configuration("agent"), "after"));
    // The old configuration layer is freed, and only the new one is kept.
    assert_eq!(scratch.layer_files().len(), after.layers.len());

    // The name now belongs to the new directory, so a plain build is a hit.
    let out = scratch.build(&moved, &["-t", "agent"]);
    assert!(
        layer_lines(&out).iter().all(|(verb, _)| verb == "hit"),
        "{out}"
    );
}

/// The directory of the history of `agent` for the host directory `host`,
/// made if it is missing, as a run that starts there makes it.
fn history_of(scratch: &Scratch, agent: &str, host: &Path) -> PathBuf {
    ap::store::sessions(&scratch.store(), agent, "claude", Some(host)).unwrap()
}

/// The lock that a run holds on `history` while it is active in it.
fn active_in(history: &Path) -> fs::File {
    let lock = fs::File::create(ap::store::state_lock(history)).unwrap();
    lock.lock_shared().unwrap();
    lock
}

/// Whether a run is active in `history`.
fn is_active(history: &Path) -> bool {
    let lock = fs::File::open(ap::store::state_lock(history)).unwrap();
    matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock))
}

/// Keeps a session named `session` in the history of `agent` for the host
/// directory `host`, as a run that starts in it does, and returns the
/// history's directory.
fn keep_session(scratch: &Scratch, host: &Path, session: &str) -> PathBuf {
    let history = history_of(scratch, "agent", host);
    fs::create_dir_all(history.join("tree")).unwrap();
    fs::write(history.join("tree").join(session), session).unwrap();
    let record = format!("FILE \"{session}\" 600\n");
    fs::write(history.join("records"), record).unwrap();
    history
}

/// The names of the sessions that a run of `agent` finds when it starts in
/// the host directory `host`.
fn sessions_in(scratch: &Scratch, host: &Path) -> Vec<String> {
    let history = history_of(scratch, "agent", host);
    let sessions = fs::read_dir(history.join("tree")).into_iter().flatten();
    sessions
        .map(|session| session.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// A run of `agent` that deleted `data` in a copy-on-write share of `root`,
/// and its name.
fn run_that_deleted_data(scratch: &Scratch, agent: &str, root: &Path) -> String {
    let runs = Runs::new(scratch.store());
    let run = runs.create(agent, 1).unwrap().name;
    runs.create_pending(&run).unwrap();
    let pending = runs.create_pending_share(&run, root).unwrap();
    fs::write(pending.join("records"), "DELETE \"data\"\n").unwrap();
    run
}

// spec(Build): If you moved the directory, `ap build --replace` takes over the name and keeps the agent's persisted state, and history and pending changes for paths under the old directory move to the new one.
// spec(Build): Another agent's history and pending changes stay.
// spec(SHARE): `ap build --replace` leaves that run's pending changes as they are.
#[test]
fn replace_moves_history_and_pending_changes_under_a_moved_directory() {
    let scratch = Scratch::new("replace-moves");
    let agentfile = "AGENT claude\nOS minimal\nSHARE ./project\nPERSIST sessions\n";
    let old = scratch.project("old", agentfile);
    // Its path starts as the old one does, and it isn't under it.
    let beside = scratch.root.join("old-notes");
    for dir in [&old.join("project"), &beside] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("data"), "data\n").unwrap();
    }
    scratch.build(&old, &["-t", "agent"]);
    let history = keep_session(&scratch, &old.join("project"), "project");
    let _active = active_in(&history);
    // `--share` can share the directory itself.
    let itself = keep_session(&scratch, &old, "itself");
    let _active_in_itself = active_in(&itself);
    keep_session(&scratch, &beside, "beside");
    let run = run_that_deleted_data(&scratch, "agent", &old.join("project"));
    let run_beside = run_that_deleted_data(&scratch, "agent", &beside);
    let run_of_another = run_that_deleted_data(&scratch, "another", &old.join("project"));
    let history_of_another = history_of(&scratch, "another", &old.join("project"));
    // Its record no longer says whose run it is.
    let run_lost = run_that_deleted_data(&scratch, "agent", &old.join("project"));
    fs::write(scratch.store().join("runs").join(&run_lost), [0; 40]).unwrap();

    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    // Another directory can be at the old path by now.
    fs::create_dir_all(old.join("project")).unwrap();
    // A run that kept nothing leaves an empty history.
    history_of(&scratch, "agent", &moved.join("project"));
    scratch.build(&moved, &["--replace", "-t", "agent"]);

    assert_eq!(sessions_in(&scratch, &moved.join("project")), ["project"]);
    assert_eq!(sessions_in(&scratch, &moved), ["itself"]);
    assert_eq!(sessions_in(&scratch, &beside), ["beside"]);
    assert_eq!(sessions_in(&scratch, &old.join("project")), [""; 0]);
    assert_eq!(sessions_in(&scratch, &old), [""; 0]);
    // The run is still active in the history, where the next run looks.
    let history = history_of(&scratch, "agent", &moved.join("project"));
    assert!(is_active(&history));

    let diff = scratch.ap(&scratch.root, &["diff", &run]);
    assert_eq!(diff.status.code(), Some(0), "{}", stderr(&diff));
    assert!(stdout(&diff).contains("-data\n"), "{}", stdout(&diff));
    let root = |run: &str| {
        let shares = Runs::new(scratch.store()).pending_shares(run).unwrap();
        shares[0].root.clone()
    };
    assert_eq!(root(&run), moved.join("project"));
    assert_eq!(root(&run_beside), beside);
    assert_eq!(root(&run_of_another), old.join("project"));
    assert_eq!(root(&run_lost), old.join("project"));
    let runs = Runs::new(scratch.store());
    assert!(runs.has_pending(&run_lost).unwrap());
    assert!(history_of_another.is_dir());

    // It moves again, before a run starts where it is.
    let again = scratch.root.join("again");
    fs::rename(&moved, &again).unwrap();
    // A build that was killed had moved this history already, and not its
    // lock.
    let histories = [&moved, &again].map(|host| history_of(&scratch, "agent", host));
    fs::remove_dir(&histories[1]).unwrap();
    fs::rename(&histories[0], &histories[1]).unwrap();
    scratch.build(&again, &["--replace", "-t", "agent"]);
    assert_eq!(sessions_in(&scratch, &again.join("project")), ["project"]);
    assert_eq!(sessions_in(&scratch, &again), ["itself"]);
    assert!(is_active(&histories[1]));
    assert_eq!(root(&run), again.join("project"));
}

// spec(Build): If the agent already has history for the new path, or a run is active there, that history stays, and the old path keeps its own.
#[test]
fn replace_keeps_the_history_that_the_new_directory_has() {
    let scratch = Scratch::new("replace-keeps");
    let agentfile = "AGENT claude\nOS minimal\nPERSIST sessions\n";
    let old = scratch.project("old", agentfile);
    scratch.build(&old, &["-t", "agent"]);
    keep_session(&scratch, &old, "before");
    keep_session(&scratch, &old.join("active"), "before");
    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    // As `ap run --share .` there keeps it.
    keep_session(&scratch, &moved, "after");
    // A run is active here, and has kept nothing yet.
    let _active = active_in(&history_of(&scratch, "agent", &moved.join("active")));
    scratch.build(&moved, &["--replace", "-t", "agent"]);

    assert_eq!(sessions_in(&scratch, &moved), ["after"]);
    assert_eq!(sessions_in(&scratch, &old), ["before"]);
    assert_eq!(sessions_in(&scratch, &moved.join("active")), [""; 0]);
    assert_eq!(sessions_in(&scratch, &old.join("active")), ["before"]);
}

// spec(Build): When `ap` can't read the record of the agent that has the name, `ap build` is an error, and `ap build --replace` replaces the record.
// spec(Build): It then keeps the agent's persisted state, and moves no history or pending changes, because it can't tell which directory the agent was built from.
// spec(Build): It says so in a warning on standard error.
#[test]
fn replace_replaces_a_record_that_can_t_be_read_and_keeps_the_history() {
    let scratch = Scratch::new("replace-damaged");
    let old = scratch.project("old", "AGENT claude\nOS minimal\nPERSIST sessions\n");
    scratch.build(&old, &["-t", "agent"]);
    keep_session(&scratch, &old, "before");
    let run = run_that_deleted_data(&scratch, "agent", &old);
    let record = scratch.store().join("agents/agent");
    fs::write(&record, [0; 40]).unwrap();
    let agentfile = "AGENT claude\nOS minimal\nSYSTEM \"after\"\nPERSIST sessions\n";
    let moved = scratch.project("moved", agentfile);

    let output = scratch.ap(&moved, &["build", "-t", "agent"]);
    assert_eq!(output.status.code(), Some(1));
    let said = stderr(&output);
    assert!(said.starts_with("ap: agent agent: "), "{said}");
    assert!(said.contains("--replace"), "{said}");
    assert_eq!(fs::read(&record).unwrap(), [0; 40]);

    let output = scratch.ap(&moved, &["build", "--replace", "-t", "agent"]);
    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(said.starts_with("ap: warning: agent agent: "), "{said}");
    assert!(
        said.contains("history and pending changes stay with the old one"),
        "{said}"
    );
    assert_eq!(said.lines().count(), 1, "{said}");
    let after = scratch.agent("agent");
    assert_eq!(after.directory, moved.to_str().unwrap());
    // The old configuration layer is freed, and only the new one is kept.
    assert_eq!(scratch.layer_files().len(), after.layers.len());
    assert_eq!(sessions_in(&scratch, &old), ["before"]);
    assert_eq!(sessions_in(&scratch, &moved), [""; 0]);
    let shares = Runs::new(scratch.store()).pending_shares(&run).unwrap();
    assert_eq!(shares[0].root, old);
}

// spec(Build): While the store has an agent's record that `ap` can't read, `ap rm`, `ap reset`, and a rebuild that changes the agent free no layer, because that agent may need it.
// spec(Build): They warn on standard error, and name each such agent.
#[test]
fn a_rebuild_frees_no_layer_while_another_record_can_t_be_read() {
    let scratch = Scratch::new("rebuild-beside-damaged");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nSYSTEM \"before\"\n");
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers.len();
    for broken in ["broken", "also-broken"] {
        fs::write(scratch.store().join("agents").join(broken), [0; 40]).unwrap();
    }

    scratch.write_agentfile(&dir, "AGENT claude\nOS minimal\nSYSTEM \"after\"\n");
    let output = scratch.ap(&dir, &["build"]);

    let said = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{said}");
    let warnings: Vec<&str> = said.lines().collect();
    assert_eq!(warnings.len(), 2, "{said}");
    for (warning, broken) in warnings.iter().zip(["also-broken", "broken"]) {
        let agent = format!("ap: warning: agent {broken}: ");
        assert!(warning.starts_with(&agent), "{said}");
        assert!(warning.contains("no layer was freed"), "{said}");
    }
    // The old configuration layer stays too.
    assert_eq!(scratch.layer_files().len(), before + 1);

    // This build changes nothing, so it frees nothing, and has no warning.
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stderr(&output), "");
}

// spec(Build): If the new directory is under the old one, history and pending changes for paths already under the new one stay.
#[test]
fn replace_moves_nothing_twice_into_a_directory_under_the_old_one() {
    let scratch = Scratch::new("replace-nested");
    let agentfile = "AGENT claude\nOS minimal\nPERSIST sessions\n";
    let old = scratch.project("old", agentfile);
    scratch.build(&old, &["-t", "agent"]);
    keep_session(&scratch, &old.join("project"), "before");
    let run = run_that_deleted_data(&scratch, "agent", &old.join("project"));
    let aside = scratch.root.join("aside");
    let nested = old.join("nested");
    fs::rename(&old, &aside).unwrap();
    fs::create_dir(&old).unwrap();
    fs::rename(&aside, &nested).unwrap();
    // As `ap run --share .` there keeps them.
    keep_session(&scratch, &nested, "after");
    let run_after = run_that_deleted_data(&scratch, "agent", &nested);
    scratch.build(&nested, &["--replace", "-t", "agent"]);

    assert_eq!(sessions_in(&scratch, &nested.join("project")), ["before"]);
    assert_eq!(sessions_in(&scratch, &nested), ["after"]);
    let shares = |run: &str| Runs::new(scratch.store()).pending_shares(run).unwrap();
    assert_eq!(shares(&run)[0].root, nested.join("project"));
    assert_eq!(shares(&run_after)[0].root, nested);
}

// spec(SHARE): `ap apply`, `ap discard`, `ap rm`, `ap reset`, and `ap build --replace` take turns, even for different runs, because two runs can change the same file, and none may delete or move what an `ap apply` is landing or still uses.
// spec(SHARE): One that waits for its turn says so on standard error, even if it then succeeds.
#[cfg(target_os = "linux")]
#[test]
fn replace_waits_for_an_apply_that_is_landing_the_changes() {
    let scratch = Scratch::new("replace-waits");
    let old = scratch.project("old", "AGENT claude\nOS minimal\n");
    scratch.build(&old, &["-t", "agent"]);
    let run = run_that_deleted_data(&scratch, "agent", &old);
    let moved = scratch.root.join("moved");
    fs::rename(&old, &moved).unwrap();
    // Held as an `ap apply` of the run holds it.
    let runs = Runs::new(scratch.store());
    let held = runs.hold_pending(|| {}).unwrap().unwrap();
    let pending_lock = scratch.store().join("pending");
    // Held as an `ap build` of any agent holds it.
    let agents = scratch.store().join("agents/.lock");
    let writing = fs::File::open(&agents).unwrap();
    writing.lock().unwrap();
    let args = ["build", "--replace", "-t", "agent"];
    let mut build = scratch.command(&moved, &args, &[], "");
    build.stdout(std::process::Stdio::piped());
    build.stderr(std::process::Stdio::piped());
    let mut build = build.spawn().unwrap();
    common::wait_until("ap build", || {
        build.try_wait().unwrap().is_some()
            || common::waits_for_a_lock(build.id(), Some(&pending_lock))
    });
    assert_eq!(runs.pending_shares(&run).unwrap()[0].root, old);
    assert_eq!(scratch.agent("agent").directory, old.to_str().unwrap());
    drop(held);
    common::wait_until("ap build's turn", || {
        build.try_wait().unwrap().is_some() || common::waits_for_a_lock(build.id(), Some(&agents))
    });
    // It is its turn now, and no `ap apply` starts until it finishes.
    assert!(matches!(
        fs::File::open(&pending_lock).unwrap().try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    assert_eq!(runs.pending_shares(&run).unwrap()[0].root, old);
    drop(writing);

    let build = build.wait_with_output().unwrap();
    assert_eq!(build.status.code(), Some(0), "{}", stderr(&build));
    assert_eq!(
        stderr(&build),
        "ap: waiting for another `ap` command to finish with the pending changes\n"
    );
    assert_eq!(runs.pending_shares(&run).unwrap()[0].root, moved);
}

#[test]
fn replace_on_a_new_name_just_builds() {
    let scratch = Scratch::new("replace-new");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    scratch.build(&dir, &["--replace"]);
    assert_eq!(scratch.agent("notes").directory, dir.to_str().unwrap());
}
