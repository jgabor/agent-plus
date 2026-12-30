use super::harness::{Settling, anthropic, listed};
use super::lockfile::holds_the_lockfile;
use super::*;
use agentfile::Harness;
use ap::session::ModelRecorder;

// spec(EFFORT): A level the harness doesn't accept is a build warning, and the adapter uses the nearest lower level, or the harness's lowest level if none is lower.
#[test]
fn an_effort_the_locked_codex_doesnt_take_is_a_warning() {
    let scratch = Scratch::new("codex-effort-warning");
    let dir = scratch.project("notes", "AGENT codex:0.137.0\nOS minimal\nEFFORT max\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Codex 0.137.0 doesn't accept `EFFORT max`, so it uses `xhigh`\n"
    );
}

// spec(EFFORT): A level the harness doesn't accept is a build warning, and the adapter uses the nearest lower level, or the harness's lowest level if none is lower.
// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn an_effort_the_locked_version_doesnt_take_is_a_warning() {
    let scratch = Scratch::new("effort-warning");
    let dir = scratch.project("notes", "AGENT claude:2.1.110\nOS minimal\nEFFORT xhigh\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert_eq!(
        message,
        "Agentfile:3: Claude Code 2.1.110 doesn't accept `EFFORT xhigh`, so it uses `high`\n"
    );
    assert!(scratch.agents().get("notes").unwrap().is_none());

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        "Agentfile:3: warning: Claude Code 2.1.110 doesn't accept `EFFORT xhigh`, so it uses `high`\n"
    );

    // A version that takes the level builds without a word.
    scratch.write_agentfile(&dir, "AGENT claude:2.1.111\nOS minimal\nEFFORT xhigh\n");
    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stderr(&output), "");
}

// spec(EFFORT): A level the model doesn't support is left to the harness, at run time.
#[test]
fn an_effort_with_a_model_ap_doesnt_know_builds_without_a_warning() {
    let scratch = Scratch::new("effort-unknown-model");
    for (agent, model) in [
        ("claude:2.1.323", "no-such-model"),
        ("codex:0.171.0", "no-such-model"),
        ("antigravity:1.5.30", "no-such-model"),
        ("opencode:2.5.1", "no-such/model"),
    ] {
        let source = format!("AGENT {agent}\nOS minimal\nMODEL {model}\nEFFORT max\n");
        let dir = scratch.project("notes", &source);
        let output = scratch.ap(&dir, &["build", "--strict"]);
        assert_eq!(output.status.code(), Some(0), "{agent}: {output:?}");
        assert_eq!(stderr(&output), "", "{agent}");
    }
}

// spec(EFFORT under Antigravity): `EFFORT` with such a `MODEL` and a different level is a build error under Antigravity, and the error names both lines.
#[test]
fn an_antigravity_effort_unlike_the_level_in_the_model_name_fails_the_build() {
    let scratch = Scratch::new("agy-levels");
    let agent = "AGENT antigravity:1.5.30\nOS minimal\n";
    let dir = scratch.project(
        "levels",
        &format!("{agent}MODEL gemini-3.8-flash-medium\nEFFORT low\n"),
    );
    let refused = "Agentfile:4: `MODEL gemini-3.8-flash-medium` on line 3 ends in the level \
                   `medium`, so it conflicts with `EFFORT low`. Remove this `EFFORT` line, or the \
                   level from the model's name\n";
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(stderr(&output), refused);
    // So there is no agent that an interactive run, a headless run, or a
    // session could start, and a run that names the path gives the error.
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    for arguments in [&["run", "./"][..], &["run", "./", "-p", "Say hi."]] {
        let output = scratch.ap(&dir, arguments);
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        assert!(stderr(&output).contains(refused), "{output:?}");
    }
    let output = scratch.ap(&dir, &["acp", "levels"]);
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert_eq!(stderr(&output), "ap: no agent named levels\n");

    // The lines can come in either order.
    scratch.write_agentfile(
        &dir,
        &format!("{agent}EFFORT xhigh\nMODEL gemini-4-neon-high\n"),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let message = stderr(&output);
    assert!(
        message.starts_with("Agentfile:3: `MODEL gemini-4-neon-high` on line 4 "),
        "{message}"
    );

    // The same level, a name with none, and another harness's model build.
    for settings in [
        "AGENT antigravity:1.5.30\nMODEL gemini-3.8-flash-medium\nEFFORT medium\n",
        "AGENT antigravity:1.5.30\nMODEL gemini-3.8-flash-medium\n",
        "AGENT antigravity:1.5.30\nMODEL gemini-3.8-flash\nEFFORT low\n",
        "AGENT claude\nMODEL custom-medium\nEFFORT low\n",
        "AGENT opencode:2.5.1\nMODEL google/gemini-3.8-flash-medium\nEFFORT low\n",
    ] {
        let dir = scratch.project("builds", &format!("{settings}OS minimal\n"));
        scratch.build(&dir, &[]);
    }
}

// spec(Build): A lockfile holds one `MODEL` line at most, and a build records no model.
#[test]
fn build_records_no_model_and_refuses_second_or_bad_model_line() {
    let scratch = Scratch::new("model-line-limits");
    for (name, agentfile) in [
        ("with-model", "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n"),
        ("without-model", "AGENT claude:2.1.3\nOS minimal\n"),
    ] {
        let dir = scratch.project(name, agentfile);
        scratch.build(&dir, &[]);
        let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
        assert!(
            !lock.lines().any(|line| line.starts_with("MODEL ")),
            "{name}: {lock}"
        );
    }

    let dir = scratch.project("bad-model", "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n");
    let valid_lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let too_long = "a".repeat(257);
    for bad in [
        "MODEL\n".to_string(),
        "MODEL opus\n".to_string(),
        "MODEL opus claude-opus-5-5 extra\n".to_string(),
        "MODEL \"\" claude-opus-5-5\n".to_string(),
        "MODEL opus \"\"\n".to_string(),
        "MODEL opus \"claude opus\"\n".to_string(),
        "MODEL opus \\u{a}\n".to_string(),
        "MODEL opus café\n".to_string(),
        format!("MODEL opus {too_long}\n"),
    ] {
        fs::write(dir.join("Agentfile.lock"), format!("{valid_lock}{bad}")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{bad}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile.lock:"), "{bad}: {message}");
    }

    fs::write(
        dir.join("Agentfile.lock"),
        format!("{valid_lock}MODEL opus claude-opus-5-5\nMODEL opus claude-opus-5-5\n"),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let duplicate_line = valid_lock.lines().count() + 2;
    assert!(
        message.starts_with(&format!("Agentfile.lock:{duplicate_line}: ")),
        "{message}"
    );
    assert!(message.contains("a second `MODEL`"), "{message}");
    assert!(scratch.agents().get("bad-model").unwrap().is_none());
}

// spec(Build): The `MODEL` line that a session adds (see [MODEL](#model)), such as `MODEL opus claude-opus-5-5`, holds the name that the Agentfile's `MODEL` gives, or `-` for an Agentfile with none, and then the model that the agent's harness reported.
// spec(Build): The line is part of the key only of a layer that captures the lockfile, such as one from `ADD .`, so a build after a session adds it builds that layer again, and no other.
#[test]
fn a_session_model_line_rebuilds_no_layer_without_the_lockfile() {
    let scratch = Scratch::new("model-line-noop");
    for (name, agentfile, model_line) in [
        (
            "named",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
        ),
        (
            "default",
            "AGENT claude:2.1.3\nOS minimal\n",
            "MODEL - claude-opus-5-5",
        ),
    ] {
        let dir = scratch.project(name, agentfile);
        scratch.build(&dir, &[]);
        let before = scratch.agent(name);
        let lock_path = dir.join("Agentfile.lock");
        let with_model = format!("{}{model_line}\n", fs::read_to_string(&lock_path).unwrap());
        fs::write(&lock_path, &with_model).unwrap();

        let out = scratch.build(&dir, &[]);
        let lines = layer_lines(&out);
        assert!(!lines.is_empty(), "{name}: {out}");
        assert!(
            lines.iter().all(|(status, _)| status == "hit"),
            "{name}: {out}"
        );
        assert_eq!(scratch.agent(name).layers, before.layers, "{name}");
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            with_model,
            "{name}"
        );
    }
}

// spec(Build): The line is part of the key only of a layer that captures the lockfile, such as one from `ADD .`, so a build after a session adds it builds that layer again, and no other.
#[test]
fn a_session_model_line_rebuilds_only_a_layer_with_the_lockfile() {
    let scratch = Scratch::new("model-line-add");
    let dir = scratch.project(
        "notes",
        "AGENT claude:2.1.3\nOS minimal\nMODEL opus\nADD .\n",
    );
    scratch.build(&dir, &[]);
    holds_the_lockfile(&scratch, &dir);

    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let with_model = format!("{lock}MODEL opus claude-opus-5-5\n");
    fs::write(&path, &with_model).unwrap();
    let out = scratch.build(&dir, &[]);
    let lines = layer_lines(&out);
    assert!(lines.len() > 1, "{out}");
    for (status, label) in lines {
        let expected = if label == "ADD ." { "built" } else { "hit" };
        assert_eq!(status, expected, "{label}: {out}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), with_model);
    holds_the_lockfile(&scratch, &dir);
}

// spec(Build): A build keeps the line while its name is the one that the Agentfile's `MODEL` gives, or `-` for none, and while the lockfile's harness is the one that `AGENT` names, at any version.
#[test]
fn build_keeps_matching_model_line_across_harness_version_change() {
    let digest = common::digest(common::HARNESS);
    for (name, agentfile, model_line) in [
        (
            "keep-named",
            "AGENT claude:2.1.311\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
        ),
        (
            "keep-default",
            "AGENT claude:2.1.311\nOS minimal\n",
            "MODEL - claude-opus-5-5",
        ),
    ] {
        let server = anthropic(&digest);
        let settling = Settling::new(name, agentfile);
        fs::write(
            settling.dir.join("Agentfile.lock"),
            format!("HARNESS claude 2.1.3 {}\n{model_line}\n", listed(&digest)),
        )
        .unwrap();
        assert!(settling.settle(&server).unwrap(), "{name}");
        assert_eq!(
            settling.lockfile().unwrap(),
            format!(
                "LOCK 1\nHARNESS claude 2.1.311 {}\n{model_line}\n",
                listed(&digest)
            ),
            "{name}"
        );
    }
}

// spec(Build): Otherwise, the build drops the line.
#[test]
fn build_drops_nonmatching_model_line() {
    let scratch = Scratch::new("model-line-drop");
    for (name, before_file, model_line, after_file) in [
        (
            "changed-model",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
            "AGENT claude:2.1.3\nOS minimal\nMODEL sonnet\n",
        ),
        (
            "removed-model",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
            "AGENT claude:2.1.3\nOS minimal\n",
        ),
        (
            "added-model",
            "AGENT claude:2.1.3\nOS minimal\n",
            "MODEL - claude-opus-5-5",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
        ),
    ] {
        let dir = scratch.project(name, before_file);
        scratch.build(&dir, &[]);
        let lock_path = dir.join("Agentfile.lock");
        let with_model = format!("{}{model_line}\n", fs::read_to_string(&lock_path).unwrap());
        fs::write(&lock_path, with_model).unwrap();
        fs::write(dir.join("Agentfile"), after_file).unwrap();

        scratch.build(&dir, &[]);
        let lock = fs::read_to_string(&lock_path).unwrap();
        assert!(
            !lock.lines().any(|line| line.starts_with("MODEL ")),
            "{name}: {lock}"
        );
    }

    let digest = common::digest(common::HARNESS);
    for (name, old_lock) in [
        (
            "drop-other-harness",
            format!(
                "HARNESS codex 0.169.0 {}\nMODEL opus gpt-5.5\n",
                listed(&format!("{digest} - -"))
            ),
        ),
        (
            "drop-missing-harness",
            "MODEL opus claude-opus-5-5\n".to_string(),
        ),
    ] {
        let server = anthropic(&digest);
        let settling = Settling::new(name, "AGENT claude:2.1.311\nOS minimal\nMODEL opus\n");
        fs::write(settling.dir.join("Agentfile.lock"), old_lock).unwrap();
        assert!(settling.settle(&server).unwrap(), "{name}");
        assert_eq!(
            settling.lockfile().unwrap(),
            format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest)),
            "{name}"
        );
    }
}

// spec(Build): `ap update` drops it too, so the next session records the model again.
#[test]
fn update_drops_the_model_line() {
    let scratch = Scratch::new("model-line-update");
    for (name, agentfile, model_line) in [
        (
            "update-named",
            "AGENT claude:2.1.3\nOS minimal\nMODEL opus\n",
            "MODEL opus claude-opus-5-5",
        ),
        (
            "update-default",
            "AGENT claude:2.1.3\nOS minimal\n",
            "MODEL - claude-opus-5-5",
        ),
    ] {
        let dir = scratch.project(name, agentfile);
        scratch.build(&dir, &[]);
        let lock_path = dir.join("Agentfile.lock");
        let base_lock = fs::read_to_string(&lock_path).unwrap();
        fs::write(&lock_path, format!("{base_lock}{model_line}\n")).unwrap();

        let output = scratch.ap(&dir, &["update"]);
        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        let updated = fs::read_to_string(&lock_path).unwrap();
        assert!(
            !updated.lines().any(|line| line.starts_with("MODEL ")),
            "{name}: {updated}"
        );
        assert_eq!(updated, base_lock, "{name}");
    }

    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new(
        "update-channel-model",
        "AGENT claude:stable\nOS minimal\nMODEL opus\n",
    );
    fs::write(
        settling.dir.join("Agentfile.lock"),
        format!(
            "HARNESS claude 2.1.3 {}\nMODEL opus claude-opus-5-5\n",
            listed(&digest)
        ),
    )
    .unwrap();
    assert!(settling.update(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

// spec(MODEL): When another directory has taken the place of that one since the build, and its lockfile has no `MODEL` line, `ap` adds none, says so on standard error, and goes on with the run.
// spec(MODEL): Where the lockfile there has one, the session compares the model with it.
// spec(MODEL): A directory that you made again, such as by cloning its repository again, is another one until you build the agent again.
#[test]
fn a_session_adds_no_model_to_a_directory_that_replaced_the_agents() {
    let scratch = Scratch::new("model-moved");
    let agentfile = "AGENT claude:2.1.3\nOS minimal\n";
    let [notes, coder] = ["notes", "coder"].map(|name| {
        let dir = scratch.project(name, agentfile);
        scratch.build(&dir, &[]);
        dir
    });
    let old = notes.with_file_name("old");
    let lockfile = |dir: &Path| fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let unrecorded = lockfile(&notes);
    assert_eq!(lockfile(&coder), unrecorded);
    // What a session of `notes` says when its harness reports `model`.
    let session = |model: &str| {
        let agent = scratch.agent("notes");
        ModelRecorder::new(
            "notes-1".to_owned(),
            Path::new(&agent.directory),
            agent.directory_id,
            Harness::Claude,
            None,
        )
        .report(model.as_bytes())
    };
    let refused = |said: Option<String>| {
        let said = said.expect("the session said nothing");
        assert!(!said.contains('\n'), "{said:?}");
        assert!(
            said.contains("notes-1 couldn't update Agentfile.lock")
                && said.contains("build the agent again"),
            "{said}"
        );
    };

    fs::rename(&notes, &old).unwrap();
    fs::rename(&coder, &notes).unwrap();
    let said = session("first");
    assert_eq!(lockfile(&notes), unrecorded, "{said:?}");
    refused(said);

    // Its `MODEL` line is still compared.
    let recorded = format!("{unrecorded}MODEL - first\n");
    fs::write(notes.join("Agentfile.lock"), &recorded).unwrap();
    assert_eq!(session("first"), None);
    assert!(session("second").unwrap().contains("differs from first"));
    assert_eq!(lockfile(&notes), recorded);

    // The directory that the agent was built from takes the line.
    fs::rename(&notes, &coder).unwrap();
    fs::rename(&old, &notes).unwrap();
    assert!(session("first").unwrap().contains("recorded model first"));
    assert_eq!(lockfile(&notes), recorded);

    // Made again with the same files, while the first one still has its inode.
    fs::rename(&notes, &old).unwrap();
    fs::create_dir(&notes).unwrap();
    fs::copy(old.join("Agentfile"), notes.join("Agentfile")).unwrap();
    fs::write(notes.join("Agentfile.lock"), &unrecorded).unwrap();
    refused(session("first"));
    assert_eq!(lockfile(&notes), unrecorded);
    scratch.build(&notes, &[]);
    assert!(session("first").unwrap().contains("recorded model first"));
    assert_eq!(lockfile(&notes), recorded);
}
