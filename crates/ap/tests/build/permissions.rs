use super::repo::local_repo;
use super::*;

// spec(PERMISSIONS): A rule for a guest path outside every share and persisted state is an error that names the path, at build time and at run time.
#[test]
fn a_permissions_rule_outside_every_share_fails_the_build() {
    let scratch = Scratch::new("permissions-outside");
    let shares = "AGENT claude\nOS minimal\nSHARE ./work\nSHARE ./todo.md /srv/todo.md ro\n";
    let rules = [
        "-read:.env",
        "-write:./src/../.husky",
        "-read:/home/agent/work/secrets",
        "-write:~",
        "-write:/srv/todo.md",
    ];
    let rules: String = rules.map(|rule| format!("PERMISSIONS {rule}\n")).concat();
    let dir = scratch.project("rules", &format!("{shares}{rules}"));
    fs::create_dir(dir.join("work")).unwrap();
    fs::write(dir.join("todo.md"), "").unwrap();
    scratch.build(&dir, &[]);

    let outside = [
        "-read:/etc/hosts",
        "-read:~/notes",
        "-write:/srv/todo.md/x",
        "-read:../work2",
    ];
    let rules: String = outside.map(|rule| format!("PERMISSIONS {rule}\n")).concat();
    scratch.write_agentfile(&dir, &format!("{shares}{rules}"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let paths = [
        "/etc/hosts",
        "/home/agent/notes",
        "/srv/todo.md/x",
        "/home/agent/work2",
    ];
    let expected: String = (outside.iter().zip(paths).enumerate())
        .map(|(index, (rule, path))| {
            format!(
                "Agentfile:{}: `PERMISSIONS {rule}`: `{path}` is outside every share and persisted state\n",
                index + 5
            )
        })
        .collect();
    assert_eq!(stderr(&output), expected);
}

// spec(PERMISSIONS): A rule for a guest path outside every share and persisted state is an error that names the path, at build time and at run time.
// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
#[test]
fn a_missing_share_causes_no_error_on_a_rule_it_could_cover() {
    let scratch = Scratch::new("permissions-missing");
    let dir = scratch.project("rules", "AGENT claude\n");
    fs::create_dir(dir.join("work")).unwrap();
    fs::create_dir(dir.join("docs")).unwrap();
    fs::write(dir.join("todo.md"), "").unwrap();
    let missing = |line: usize, name: &str| {
        format!(
            "Agentfile:{line}: {}/./{name}: No such file or directory (os error 2)\n",
            dir.display()
        )
    };
    // Each `lines` comes after a `SHARE` with no host path, on line 2. Then
    // come the rules, each with the path its error names, if it has one.
    for (lines, rules) in [
        ("", &[("-read:/srv/m/x", None)][..]),
        // Whatever the missing one is, no share could cover these.
        (
            "SHARE ./todo.md /srv/todo.md\n",
            &[
                ("-read:/srv/x", Some("/srv/x")),
                ("-read:/srv/todo.md/x", Some("/srv/todo.md/x")),
            ],
        ),
        // The missing one is the working directory, if it is a directory. An
        // error names the path from where the harness starts without it.
        ("", &[("-read:x", None), ("-read:../x", Some("/home/x"))]),
        // Only one of two missing ones may be a directory. With the second,
        // the first rule here is `/srv/todo.md`.
        (
            "SHARE ./gone /srv/app/gone\nSHARE ./todo.md /srv/todo.md\n",
            &[("-read:../../todo.md", None), ("-read:../../x", Some("/x"))],
        ),
        // `./work` is the working directory, unless the missing one is a
        // directory too.
        (
            "SHARE ./work /srv/work\n",
            &[("-read:x", None), ("-read:../x", Some("/srv/x"))],
        ),
        // Nothing that the missing one could be moves the working directory.
        (
            "SHARE ./work /srv/work\nSHARE ./docs /srv/docs\n",
            &[("-read:x", Some("/home/agent/x"))],
        ),
        (
            "SHARE ./todo.md /srv/todo.md\nWORKDIR /srv\n",
            &[
                ("-read:m/x", None),
                ("-read:todo.md/x", Some("/srv/todo.md/x")),
            ],
        ),
    ] {
        let mut agentfile = format!("AGENT claude\nSHARE ./missing /srv/m\n{lines}");
        let mut expected = missing(2, "missing");
        if lines.contains("./gone") {
            expected += &missing(3, "gone");
        }
        for (rule, path) in rules {
            agentfile += &format!("PERMISSIONS {rule}\n");
            if let Some(path) = path {
                expected += &format!(
                    "Agentfile:{}: `PERMISSIONS {rule}`: `{path}` is outside every share and persisted state\n",
                    agentfile.lines().count()
                );
            }
        }
        scratch.write_agentfile(&dir, &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{agentfile}");
        assert_eq!(stderr(&output), expected, "{agentfile}");
    }
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
#[test]
fn a_build_takes_a_permissions_rule_in_persisted_state() {
    let scratch = Scratch::new("permissions-persisted");
    let build = |persist: &str, rule: &str| {
        let agentfile = format!("AGENT claude\nOS minimal\n{persist}PERMISSIONS {rule}\n");
        let dir = scratch.project("rules", &agentfile);
        scratch.ap(&dir, &["build"])
    };
    for (persist, rule, path) in [
        (
            "PERSIST sessions\n",
            "-read:~/.claude/projects",
            "/home/agent/.claude/projects",
        ),
        ("PERSIST home\n", "-write:~/.bashrc", "/home/agent/.bashrc"),
        ("AUTH login\n", "-read:~/.claude", "/home/agent/.claude"),
    ] {
        let output = build(persist, rule);
        assert_eq!(output.status.code(), Some(0), "{persist}{rule}: {output:?}");
        // Without the persisted state, no share holds the path.
        let output = build("", rule);
        assert_eq!(output.status.code(), Some(1), "{rule}: {output:?}");
        assert_eq!(
            stderr(&output),
            format!(
                "Agentfile:3: `PERMISSIONS {rule}`: `{path}` is outside every share and persisted state\n"
            ),
        );
    }
}

// spec(PERMISSIONS): A `+write` rule for a path in an `ro` share, or for one of the files that `SHARE` keeps read-only in an `rw` share, gets a build warning that names the rule, because it can't make them writable.
// spec(PERMISSIONS): The build judges a relative rule's path against the working directory of a run without `--share`.
#[test]
fn permissions_plus_write_warns_on_ro_shares_and_rw_protected_files() {
    let scratch = Scratch::new("perm-write-warn");

    // 1. Breaking tree: `ro` directory and file shares, plus `rw` share protected
    // paths (`Agentfile`, `Agentfile.lock`, `.git`, git directory entries, nested
    // submodules/worktrees, bare repository, case-insensitive and trailing dots),
    // and relative rules resolved against working directory (`WORKDIR`, single
    // directory share, or default `~` with multiple directories).
    let dir = scratch.project(
        "breaking",
        "AGENT claude\nOS minimal\n\
         SHARE ./ro-dir /srv/ro ro\n\
         SHARE ./ro-file.txt /srv/ro-file.txt ro\n\
         SHARE ./work /srv/work rw\n\
         SHARE ./Agentfile /srv/af rw\n\
         WORKDIR /srv/work\n\
         PERMISSIONS +write:/srv/ro\n\
         PERMISSIONS +write:/srv/ro/sub/file.txt\n\
         PERMISSIONS +write:/srv/ro-file.txt\n\
         PERMISSIONS +write:Agentfile\n\
         PERMISSIONS +write:sub/AGENTFILE.\n\
         PERMISSIONS +write:Agentfile.lock..\n\
         PERMISSIONS +write:.git\n\
         PERMISSIONS +write:sub/.GIT.\n\
         PERMISSIONS +write:.git/config\n\
         PERMISSIONS +write:.git/CONFIG.\n\
         PERMISSIONS +write:.git/config.worktree\n\
         PERMISSIONS +write:.git/commondir\n\
         PERMISSIONS +write:.git/gitdir\n\
         PERMISSIONS +write:.git/hooks\n\
         PERMISSIONS +write:.git/hooks/pre-commit\n\
         PERMISSIONS +write:.git/modules/sub/config\n\
         PERMISSIONS +write:.git/modules/a/b/hooks/post-merge\n\
         PERMISSIONS +write:.git/worktrees/wt/gitdir\n\
         PERMISSIONS +write:bare.git/config\n\
         PERMISSIONS +write:bare.git/hooks/pre-receive\n\
         PERMISSIONS +write:/srv/af\n",
    );
    fs::create_dir_all(dir.join("ro-dir/sub")).unwrap();
    fs::write(dir.join("ro-file.txt"), "read-only\n").unwrap();
    fs::create_dir_all(dir.join("work/bare.git/objects")).unwrap();
    fs::create_dir_all(dir.join("work/bare.git/refs")).unwrap();
    fs::write(dir.join("work/bare.git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    let expected = [
        (8, "+write:/srv/ro"),
        (9, "+write:/srv/ro/sub/file.txt"),
        (10, "+write:/srv/ro-file.txt"),
        (11, "+write:Agentfile"),
        (12, "+write:sub/AGENTFILE."),
        (13, "+write:Agentfile.lock.."),
        (14, "+write:.git"),
        (15, "+write:sub/.GIT."),
        (16, "+write:.git/config"),
        (17, "+write:.git/CONFIG."),
        (18, "+write:.git/config.worktree"),
        (19, "+write:.git/commondir"),
        (20, "+write:.git/gitdir"),
        (21, "+write:.git/hooks"),
        (22, "+write:.git/hooks/pre-commit"),
        (23, "+write:.git/modules/sub/config"),
        (24, "+write:.git/modules/a/b/hooks/post-merge"),
        (25, "+write:.git/worktrees/wt/gitdir"),
        (26, "+write:bare.git/config"),
        (27, "+write:bare.git/hooks/pre-receive"),
        (28, "+write:/srv/af"),
    ];
    assert_eq!(lines.len(), expected.len(), "{warnings}");
    for (got, (line, rule)) in lines.iter().zip(expected) {
        assert!(
            got.starts_with(&format!("Agentfile:{line}: warning: ")),
            "got={got} expected line {line}"
        );
        assert!(got.contains(rule), "got={got} expected rule {rule}");
    }

    let strict = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(1), "{}", stderr(&strict));
    assert!(
        stderr(&strict).contains("Agentfile:8: "),
        "{}",
        stderr(&strict)
    );

    // 2. Relative rules with no `WORKDIR`:
    // (a) Single directory share -> workdir is that share.
    let single = scratch.project(
        "rel-single",
        "AGENT claude\nOS minimal\n\
         SHARE ./ro-only ro\n\
         PERMISSIONS +write:notes.txt\n",
    );
    fs::create_dir_all(single.join("ro-only")).unwrap();
    let output = scratch.ap(&single, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("Agentfile:4: warning: ")
            && stderr(&output).contains("+write:notes.txt"),
        "{}",
        stderr(&output)
    );

    // (b) Two directory shares -> workdir is `/home/agent`.
    let multi = scratch.project(
        "rel-multi",
        "AGENT claude\nOS minimal\n\
         SHARE ./docs ro\n\
         SHARE ./code rw\n\
         PERMISSIONS +write:docs/readme.md\n\
         PERMISSIONS +write:code/src\n\
         PERMISSIONS +write:code/Agentfile\n",
    );
    fs::create_dir_all(multi.join("docs")).unwrap();
    fs::create_dir_all(multi.join("code")).unwrap();
    let output = scratch.ap(&multi, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warnings = stderr(&output);
    let lines: Vec<&str> = warnings.lines().collect();
    assert_eq!(lines.len(), 2, "{warnings}");
    assert!(
        lines[0].starts_with("Agentfile:5: warning: ")
            && lines[0].contains("+write:docs/readme.md"),
        "{lines:?}"
    );
    assert!(
        lines[1].starts_with("Agentfile:7: warning: ")
            && lines[1].contains("+write:code/Agentfile"),
        "{lines:?}"
    );

    // (c) A directory share and a repository -> workdir is `/home/agent`.
    let repo = scratch.project(
        "rel-repo",
        "AGENT claude\nOS minimal\n\
         SHARE ./docs ro\n\
         REPO ./tools\n\
         PERMISSIONS +write:docs/readme.md\n",
    );
    fs::create_dir_all(repo.join("docs")).unwrap();
    local_repo(&repo.join("tools"));
    let output = scratch.ap(&repo, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("`/home/agent/docs/readme.md` is in an `ro` share"),
        "{}",
        stderr(&output)
    );

    // 3. Clean tree: writable paths in `rw` (including `.git/index`, `.git/objects`,
    // `.git/refs`, `.git/modules/sub/index`, `bare.git/HEAD`, `config` outside `.git`),
    // `cow` share (`Agentfile`, `.git/config`), and `-write` / `+read` on `ro` and
    // `rw` protected paths produce zero warnings.
    let clean = scratch.project(
        "clean",
        "AGENT claude\nOS minimal\n\
         SHARE ./ro-dir /srv/ro ro\n\
         SHARE ./work /srv/work rw\n\
         SHARE ./cow /srv/cow\n\
         WORKDIR /srv/work\n\
         PERMISSIONS -write:/srv/ro/sub\n\
         PERMISSIONS +read:/srv/ro/sub\n\
         PERMISSIONS -write:Agentfile\n\
         PERMISSIONS +read:.git/config\n\
         PERMISSIONS +write:src/lib.rs\n\
         PERMISSIONS +write:config\n\
         PERMISSIONS +write:.git/index\n\
         PERMISSIONS +write:.git/objects\n\
         PERMISSIONS +write:.git/refs/heads/main\n\
         PERMISSIONS +write:.git/modules/sub/index\n\
         PERMISSIONS +write:bare.git/HEAD\n\
         PERMISSIONS +write:bare.git/objects\n\
         PERMISSIONS +write:/srv/cow/Agentfile\n\
         PERMISSIONS +write:/srv/cow/Agentfile.lock\n\
         PERMISSIONS +write:/srv/cow/.git/config\n",
    );
    fs::create_dir_all(clean.join("ro-dir")).unwrap();
    fs::create_dir_all(clean.join("work/bare.git/objects")).unwrap();
    fs::create_dir_all(clean.join("work/bare.git/refs")).unwrap();
    fs::write(clean.join("work/bare.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(clean.join("cow")).unwrap();
    let strict = scratch.ap(&clean, &["build", "--strict"]);
    assert_eq!(strict.status.code(), Some(0), "{}", stderr(&strict));
    assert_eq!(stderr(&strict), "");
}
