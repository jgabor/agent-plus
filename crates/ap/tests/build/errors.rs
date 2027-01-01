use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixListener;

use super::hooks::plugin_hooks;
use super::mcp::mcp_source;
use super::plugins::claude_plugin;
use super::*;
use crate::common::linted::{HIDDEN, lines, unreadable_by_link};
#[cfg(target_os = "linux")]
use crate::outputs::full;
use crate::outputs::unread;

/// Binds a Unix socket at `path`, however long the checkout's path is.
///
/// A socket address holds about 104 bytes, fewer than a deep checkout's
/// target directory needs, so this binds through a short link in `/tmp` to the
/// socket's directory, and removes the link afterwards.
fn bind(path: &Path) -> UnixListener {
    let link = PathBuf::from(format!("/tmp/ap-build-{}", std::process::id()));
    let _ = fs::remove_file(&link);
    symlink(path.parent().unwrap(), &link).unwrap();
    let socket = UnixListener::bind(link.join(path.file_name().unwrap()));
    fs::remove_file(&link).unwrap();
    socket.unwrap()
}

// spec(Text values): A missing file is an error, never silently treated as text.
// spec(Text values): **Bare path.** A value that is one [argument](#arguments) and starts with an unquoted `./`, `../`, `/`, or `~/` is the path of a host file whose content is the text.
#[test]
fn a_missing_text_file_is_an_error() {
    let scratch = Scratch::new("text-missing");
    for (name, line) in [
        ("system", "SYSTEM ./missing.md"),
        ("prompt", "PROMPT ./missing.md"),
        ("command", "PROMPT /review"),
    ] {
        let dir = scratch.project(name, &format!("AGENT claude\nOS minimal\n{line}\n"));
        let output = scratch.ap(&dir, &["build", "-t", "notes"]);
        assert_eq!(output.status.code(), Some(1), "{line}");
        let message = stderr(&output);
        assert!(message.starts_with("Agentfile:3: "), "{message}");
        let file = line.rsplit(['/', ' ']).next().unwrap();
        assert!(message.contains(file), "{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    // Quoted, it is a slash command.
    let dir = scratch.project("quoted", "AGENT claude\nOS minimal\nPROMPT \"/review\"\n");
    scratch.build(&dir, &[]);
    assert_eq!(
        configured(&scratch, "quoted", "/etc/ap/prompt").as_deref(),
        Some("/review")
    );
}

/// Checks that a build and an update in `dir` fail with only `error`, and so
/// before they ask for approval. The kernel stops either one that reads on.
#[cfg(target_os = "linux")]
fn refuses_before_approval(scratch: &Scratch, dir: &Path, error: &str) {
    for command in ["build", "update"] {
        let mut ap = scratch.ap_command(dir);
        ap.arg(command).stdin(std::process::Stdio::null());
        common::repo::limit_cpu(&mut ap, 20);
        common::repo::limit_memory(&mut ap, 256 << 20);
        let output = ap.output().unwrap();
        assert_eq!(stderr(&output), format!("{error}\n"), "{command}");
        assert_eq!(output.status.code(), Some(1), "{command}");
    }
}

// spec(Text values): A path to anything but a regular file, such as a directory or a device, is an error too.
#[cfg(target_os = "linux")]
#[test]
fn a_text_path_to_no_regular_file_is_an_error() {
    let scratch = Scratch::new("text-no-file");
    for instruction in ["SYSTEM", "PROMPT"] {
        let agentfile = format!("AGENT claude\nOS minimal\n{instruction} /dev/zero\n");
        let dir = scratch.project("device", &agentfile);
        refuses_before_approval(&scratch, &dir, "Agentfile:3: /dev/zero isn't a file");

        let agentfile = format!("AGENT claude\nOS minimal\n{instruction} ./text\n");
        let dir = scratch.project("others", &agentfile);
        let text = dir.join("text");
        let error = format!("Agentfile:3: {} isn't a file", text.display());
        common::mkfifo(&text);
        refuses_before_approval(&scratch, &dir, &error);
        fs::remove_file(&text).unwrap();
        fs::create_dir(&text).unwrap();
        refuses_before_approval(&scratch, &dir, &error);
        fs::remove_dir(&text).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_exact_version_that_is_not_supported_is_refused_before_approval() {
    let scratch = Scratch::new("version-before-approval");
    let dir = scratch.project("notes", "AGENT codex:0.1.0\nOS minimal\n");
    refuses_before_approval(
        &scratch,
        &dir,
        "Agentfile:1: Codex 0.1.0 is older than 0.137.0, the oldest version `ap` configures",
    );
}

// spec(Build): `ap build` and `ap update` refuse an `Agentfile.lock` that is, or links to, something other than a regular file.
#[cfg(target_os = "linux")]
#[test]
fn a_lockfile_that_is_no_regular_file_is_refused() {
    let scratch = Scratch::new("lock-no-file");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let lock = dir.join("Agentfile.lock");
    let kept = dir.join("kept.lock");
    fs::rename(&lock, &kept).unwrap();
    symlink("/dev/zero", &lock).unwrap();
    refuses_before_approval(&scratch, &dir, "ap: Agentfile.lock: /dev/zero isn't a file");
    fs::remove_file(&lock).unwrap();
    common::mkfifo(&lock);
    let error = format!("ap: Agentfile.lock: {} isn't a file", lock.display());
    refuses_before_approval(&scratch, &dir, &error);
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    refuses_before_approval(&scratch, &dir, &error);
    fs::remove_dir(&lock).unwrap();
    symlink("kept.lock", &lock).unwrap();
    scratch.build(&dir, &[]);
}

/// The most bytes that a build reads of an Agentfile, a lockfile, a `PROMPT`
/// file, or all the `SYSTEM` files.
#[cfg(target_os = "linux")]
const MOST: u64 = 4 << 20;

/// Makes the file at `path` `len` bytes long, with zeros that take no space
/// after what it holds.
#[cfg(target_os = "linux")]
fn extend(path: &Path, len: u64) {
    let mut options = fs::OpenOptions::new();
    let file = options.create(true).append(true).open(path).unwrap();
    file.set_len(len).unwrap();
}

// spec(Text values): `ap build` and `ap update` refuse a `PROMPT` file over 4 MiB, and `SYSTEM` files over 4 MiB in all, where one that two lines name counts twice.
#[cfg(target_os = "linux")]
#[test]
fn text_files_past_the_limit_are_an_error() {
    let scratch = Scratch::new("text-too-long");
    for instruction in ["SYSTEM", "PROMPT"] {
        let agentfile = format!("AGENT claude\nOS minimal\n{instruction} ./text\n");
        // Its own project, because the build at the end approves this one.
        let dir = scratch.project(&instruction.to_lowercase(), &agentfile);
        let text = dir.join("text");
        let error = format!(
            "Agentfile:3: {} is over 4 MiB, the most that a build reads",
            text.display()
        );
        for len in [8 << 30, MOST + 1] {
            extend(&text, len);
            refuses_before_approval(&scratch, &dir, &error);
        }
        extend(&text, MOST);
        scratch.build(&dir, &[]);
        fs::remove_file(&text).unwrap();
    }

    let agentfile = "AGENT claude\nOS minimal\nSYSTEM ./text\nSYSTEM ./text\n";
    let dir = scratch.project("two", agentfile);
    let text = dir.join("text");
    extend(&text, MOST / 2 + 1);
    let error =
        "Agentfile:4: with ./text, the SYSTEM files are over 4 MiB, the most that a build reads";
    refuses_before_approval(&scratch, &dir, error);
    extend(&text, MOST / 2);
    scratch.build(&dir, &[]);
}

// spec(Build): They also refuse an Agentfile or an `Agentfile.lock` over 4 MiB.
#[cfg(target_os = "linux")]
#[test]
fn an_agentfile_or_a_lockfile_past_the_limit_is_refused() {
    let scratch = Scratch::new("agentfile-too-long");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let lock = dir.join("Agentfile.lock");
    let mut locked = fs::read(&lock).unwrap();
    let error = format!(
        "ap: Agentfile.lock: {} is over 4 MiB, the most that a build reads",
        lock.display()
    );
    for len in [8 << 30, MOST + 1] {
        extend(&lock, len);
        refuses_before_approval(&scratch, &dir, &error);
    }
    locked.push(b'#');
    locked.resize(MOST as usize, b'-');
    fs::write(&lock, locked).unwrap();
    scratch.build(&dir, &[]);

    let dir = scratch.project("unapproved", "AGENT claude\nOS minimal\n");
    let agentfile = dir.join("Agentfile");
    let error = "ap: Agentfile is over 4 MiB, the most that a build reads";
    for len in [8 << 30, MOST + 1] {
        extend(&agentfile, len);
        refuses_before_approval(&scratch, &dir, error);
    }
    let mut text = b"AGENT claude\nOS minimal\n#".to_vec();
    text.resize(MOST as usize, b'-');
    fs::write(&agentfile, text).unwrap();
    scratch.build(&dir, &[]);
}

// spec(SHARE): A missing `<src>` is an error, at build time and at run time.
#[test]
fn a_missing_share_source_is_an_error() {
    let scratch = Scratch::new("share-missing");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nSHARE ./here\nSHARE ./gone\n",
    );
    fs::create_dir(dir.join("here")).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("gone"), "{message}");
    assert_eq!(message.lines().count(), 1, "{message}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn a_missing_add_source_is_an_error() {
    let scratch = Scratch::new("add-missing");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./gone\n");
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("gone"), "{message}");
}

#[test]
fn instructions_that_are_not_built_yet_fail() {
    let scratch = Scratch::new("not-yet");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\n\
         SEAL GITHUB_TOKEN @api.github.com\n\
         NETWORK +\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert_eq!(message, "Agentfile:3: `SEAL` is not built yet\n");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
#[test]
fn build_reports_every_error() {
    let scratch = Scratch::new("every-error");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nNOPE x\nMODEL opus\nMODEL sonnet\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 2, "{message}");
    assert!(lines[0].starts_with("Agentfile:3: "), "{message}");
    assert!(lines[1].starts_with("Agentfile:5: "), "{message}");

    // Errors that need the host are reported together, in line order.
    scratch.write_agentfile(
        &dir,
        "AGENT claude\nOS minimal\nSHARE ./gone\nSYSTEM ./missing.md\nADD ./absent\nREPO ./local\n",
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 4, "{message}");
    for (line, number) in lines.iter().zip(3..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn a_destination_error_does_not_hide_other_errors() {
    let scratch = Scratch::new("destination-and-more");
    let dir = scratch.project(
        "notes",
        "AGENT claude\nOS minimal\nADD ./data /etc/data\nREPO jgabor/tools/part\nSYSTEM ./missing.md\n",
    );
    fs::write(dir.join("data"), "one").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    let lines: Vec<&str> = message.lines().collect();
    assert_eq!(lines.len(), 3, "{message}");
    for (line, number) in lines.iter().zip(3..) {
        assert!(
            line.starts_with(&format!("Agentfile:{number}: ")),
            "{message}"
        );
    }
}

// spec(NETWORK): `+` IP rules that leave no private `/16` for the pool, such as `+0.0.0.0/0`, are a build error.
#[test]
fn plus_ip_rules_that_leave_the_resolver_no_pool_are_an_error() {
    let scratch = Scratch::new("no-pool");
    // Every block of the pool but `10.1.0.0/16`, and `10.0.0.0/16`, which
    // has the guest's own network.
    let blocks = [
        "198.18.0.0/15",
        "100.64.0.0/10",
        "172.16.0.0/12",
        "192.168.1.1",
        "10.128.0.0/9",
        "10.64.0.0/10",
        "10.32.0.0/11",
        "10.16.0.0/12",
        "10.8.0.0/13",
        "10.4.0.0/14",
        "10.2.0.0/15",
    ];
    let blocks = blocks.map(|block| format!("NETWORK +{block}\n")).concat();
    // The rules, and the one that leaves no pool, with its line.
    for (at, (rules, refused)) in [
        ("NETWORK +0.0.0.0/0\n", Some((3, "+0.0.0.0/0"))),
        ("NETWORK +0.0.0.0/0:443\n", Some((3, "+0.0.0.0/0:443"))),
        (
            "NETWORK +\nNETWORK +[::ffff:0:0]/96\nNETWORK +0.0.0.0/0\n",
            Some((4, "+[::ffff:0:0]/96")),
        ),
        (
            &format!("{blocks}NETWORK +10.1.0.0/16:22\nNETWORK +192.0.2.1\n"),
            Some((14, "+10.1.0.0/16:22")),
        ),
        // A `-` rule can cover the pool, and an IPv6 rule doesn't meet it.
        (
            &format!("{blocks}NETWORK -10.1.0.0/16\nNETWORK -0.0.0.0/0\nNETWORK +[::]/0\n"),
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let agentfile = format!("AGENT claude\nOS minimal\n{rules}");
        let dir = scratch.project(&format!("rules-{at}"), &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        match refused {
            Some((line, rule)) => {
                assert_eq!(output.status.code(), Some(1), "{rules}{message}");
                let error = format!(
                    "Agentfile:{line}: `{rule}` leaves no private `/16` for the resolver's pool, which can't overlap a `+` IP rule\n"
                );
                assert_eq!(message, error, "{rules}");
            }
            None => assert_eq!(output.status.code(), Some(0), "{rules}{message}"),
        }
    }
}

// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
// spec(Overview): An error that depends on what another line says waits while that line can't be read.
#[test]
fn no_error_in_the_agentfile_hides_another() {
    let scratch = Scratch::new("every-error-together");
    // Each Agentfile, with the lines of its errors.
    for (agentfile, lines) in [
        // A line that can't be read, a reserved destination, and a name used
        // twice.
        (
            "AGENT claude\nOS minimal\nNOPE x\nADD ./data /etc/data\nREPO a/tools\nREPO b/tools\n",
            &[3, 4, 6][..],
        ),
        // A destination, and the name of `ap`'s own MCP server.
        (
            "AGENT claude\nOS minimal\nADD ./data /etc/data\nMCP ap https://example.com/mcp\n",
            &[3, 4],
        ),
        // Lines that can't be read, with each check of a destination or a
        // source.
        (
            "AGENT claude\nOS huge\nADD\nADD ../data\nSHARE ./data ~/a\nADD ./data ~/a/b\n\
             REPO a/tools/part\nMCP ap https://example.com/mcp\n\
             MCP docs https://example.com/mcp\nMCP docs https://example.com/mcp\n",
            &[2, 3, 4, 6, 7, 8, 10],
        ),
        // A name used twice, and a source that names a subdirectory.
        (
            "AGENT claude\nOS minimal\nREPO a/tools\nREPO b/tools\nREPO c/other/part\n",
            &[4, 5],
        ),
        // `EFFORT` against `MODEL`, whatever the other settings are.
        (
            "AGENT antigravity\nOS huge\nMODEL gemini-3.8-flash-low\nEFFORT high\n",
            &[2, 4],
        ),
        (
            "AGENT opencode\nOS minimal\nNOPE x\nMODEL opus\nPERSIST home\n",
            &[3, 4, 5],
        ),
        // A rule for a harness host is an error whatever the other rules say.
        (
            "AGENT claude\nNETWORK \"+github.com\nNETWORK +https://api.anthropic.com/v1\n",
            &[2, 3],
        ),
        // So is a `+` IP rule that leaves the resolver no pool.
        (
            "AGENT claude\nNETWORK \"+github.com\nNETWORK +0.0.0.0/0\nNOPE x\n",
            &[2, 3, 4],
        ),
        // The first line has the error of a missing `AGENT` and its own.
        ("ADD ./data /etc/data\nOS minimal\n", &[1, 1]),
        ("NOPE x\nOS minimal\nADD ./data /etc/data\n", &[1, 1, 3]),
        // A name that every harness keeps, whichever one `AGENT` would name.
        ("AGENT bogus\nENV HOME /tmp\n", &[1, 2]),
        ("AGENT \"codex\nENV HOME /tmp\n", &[1, 2]),
        ("AGENT codex 0.50.0\nENV HOME /tmp\n", &[1, 2]),
        ("AGENT bogus\nSECRET HOME visible\n", &[1, 2]),
        // No line gets an error only because another can't be read.
        ("AGENT codex 0.50.0\nAUTH token\n", &[1]),
        ("AGENT bogus\nENV ANTHROPIC_API_KEY x\n", &[1]),
        ("AGENT opencode\nMODEL acme/x high\nAUTH key\n", &[2]),
        ("AGENT \"claude\nAGENT opencode\nPERSIST home\n", &[1, 2]),
        (
            "AGENT claude\nNETWORK \"+*.com\nNETWORK +anthropic.com\nNETWORK -console.anthropic.com\n",
            &[2],
        ),
        (
            "AGENT opencode\nOS minimal\nMODEL \"a/b\nEFFORT high\nAUTH \"login\nPERSIST home\n",
            &[3, 5],
        ),
        (
            "AGENT claude\nNETWORK \"+api.example.com\nSECRET TOKEN @api.example.com\n",
            &[2],
        ),
        // A rule outside every share and persisted state, beside a line that
        // can't be read, and beside a reserved destination.
        (
            "AGENT claude\nOS minimal\nNOPE x\nPERMISSIONS -read:/srv/x\n",
            &[3, 4],
        ),
        (
            "AGENT claude\nOS minimal\nADD ./data /etc/data\nPERMISSIONS -read:/srv/x\n",
            &[3, 4],
        ),
        // A relative rule, where no share can move the working directory.
        ("AGENT claude\nNOPE x\nPERMISSIONS -read:.env\n", &[2, 3]),
        (
            "AGENT claude\nNOPE x\nSHARE ./data /srv/data\nWORKDIR /srv\nPERMISSIONS -read:x\n",
            &[2, 5],
        ),
        (
            "AGENT claude\nNOPE x\nSHARE ./data /srv/data\nREPO a/b\nREPO a/c\nPERMISSIONS -read:x\n",
            &[2, 6],
        ),
        // Whether the share is a directory decides these, so they wait.
        (
            "AGENT claude\nNOPE x\nSHARE ./data /srv/data\nPERMISSIONS -read:x\n\
             PERMISSIONS -read:/srv/data/x\n",
            &[2],
        ),
        (
            "AGENT claude\nNOPE x\nSHARE ./data /srv/data\nREPO a/b\nPERMISSIONS -read:x\n",
            &[2],
        ),
        // A `SHARE` that can't be read, or that has no place, could cover any
        // path. One that overlaps another line names its own.
        (
            "AGENT claude\nSHARE \"./data\nPERMISSIONS -read:/srv/x\n",
            &[2],
        ),
        (
            "AGENT claude\nSHARE ./data /etc/data\nPERMISSIONS -read:/srv/x\n",
            &[2],
        ),
        (
            "AGENT claude\nADD ./data /srv/x\nSHARE ./data /srv/x\nPERMISSIONS -read:/srv/x\n\
             PERMISSIONS -read:/srv/y\n",
            &[3, 5],
        ),
        // Only a relative rule depends on `WORKDIR` and `REPO`.
        (
            "AGENT claude\nWORKDIR \"/srv\nPERMISSIONS -read:x\nPERMISSIONS -read:/srv/x\n",
            &[2, 4],
        ),
        (
            "AGENT claude\nWORKDIR /srv\nWORKDIR /opt\nPERMISSIONS -read:x\n",
            &[3],
        ),
        (
            "AGENT claude\nREPO \"a/b\nPERMISSIONS -read:x\nPERMISSIONS -read:/srv/x\n",
            &[2, 4],
        ),
        (
            "AGENT claude\nSHARE ./data /srv/data\nREPO a/b\nREPO \"a/c\nPERMISSIONS -read:x\n",
            &[4, 5],
        ),
        // Persisted state is in the home, and the harness says where there.
        (
            "AGENT claude\nPERSIST \"home\nPERMISSIONS -read:~/x\nPERMISSIONS -read:/srv/x\n",
            &[2, 4],
        ),
        (
            "AGENT claude\nAUTH \"login\nPERMISSIONS -read:~/.claude\nPERMISSIONS -read:~/.codex\n",
            &[2, 4],
        ),
        (
            "AGENT bogus\nAUTH login\nPERMISSIONS -read:~/.codex\nPERMISSIONS -read:~/x\n",
            &[1, 4],
        ),
        (
            "AGENT claude\nAGENT codex\nAUTH login\nPERMISSIONS -read:~/.codex\n\
             PERMISSIONS -read:~/x\n",
            &[2, 5],
        ),
        (
            "AGENT opencode\nPERSIST sessions\nPERMISSIONS -read:~/.local/share/opencode\n\
             PERMISSIONS -read:~/x\n",
            &[2, 4],
        ),
        (
            "AGENT claude\nOS huge\nAUTH login\nPERMISSIONS -read:~/.codex\n",
            &[2, 4],
        ),
    ] {
        let dir = scratch.project("notes", agentfile);
        fs::write(dir.join("data"), "one").unwrap();
        // The harness that `project` pins isn't one when `AGENT` has an error.
        fs::remove_file(dir.join("Agentfile.lock")).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{agentfile}");
        let message = stderr(&output);
        let found: Vec<usize> = (message.lines())
            .map(|line| {
                let rest = line.strip_prefix("Agentfile:").expect(&message);
                rest.split(':').next().unwrap().parse().unwrap()
            })
            .collect();
        assert_eq!(found, lines, "{agentfile}{message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Overview): `ap build` reports every error it can find in the Agentfile itself.
#[test]
fn a_lockfile_error_hides_no_error_in_the_agentfile() {
    let scratch = Scratch::new("lockfile-and-more");
    let destination = "AGENT claude\nOS minimal\nADD ./data /etc/data\n";
    let unparsed = format!("{destination}NOPE x\n");
    let old = common::digest(b"an older OS image");
    let old = format!("OS minimal 12-ap.9 {old}\n");
    for (command, agentfile, lock, starts) in [
        // A reserved destination, which parsing doesn't look for.
        (
            "build",
            destination,
            "NOT_A_LINE\n",
            &["Agentfile:3: ", "Agentfile.lock:1: "][..],
        ),
        (
            "update",
            destination,
            "NOT_A_LINE\n",
            &["Agentfile:3: ", "Agentfile.lock:1: "],
        ),
        // A line that can't be parsed hides no error of the lockfile either.
        (
            "build",
            &unparsed,
            "NOT_A_LINE\n",
            &["Agentfile:3: ", "Agentfile:4: ", "Agentfile.lock:1: "],
        ),
        // A lockfile that can be read, with an OS image `ap` can't build with.
        (
            "build",
            destination,
            &old,
            &["Agentfile:3: ", "Agentfile.lock: OS minimal 12-ap.9 "],
        ),
    ] {
        let dir = scratch.project("notes", agentfile);
        fs::write(dir.join("data"), "one").unwrap();
        fs::write(dir.join("Agentfile.lock"), lock).unwrap();
        let output = scratch.ap(&dir, &[command]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{command}: {message}");
        let lines: Vec<&str> = message.lines().collect();
        assert_eq!(lines.len(), starts.len(), "{command}: {message}");
        for (line, start) in lines.iter().zip(starts) {
            assert!(line.starts_with(start), "{command}: {message}");
        }
    }
}

#[test]
fn a_layer_that_can_not_be_made_writes_nothing() {
    let scratch = Scratch::new("bad-image");
    let long = "x".repeat(256);
    let dir = scratch.project(
        "notes",
        &format!("AGENT claude\nOS minimal\nADD ./a\nADD ./b /work/{long}\n"),
    );
    fs::write(dir.join("a"), "one").unwrap();
    fs::write(dir.join("b"), "two").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn errors_name_the_agentfile_by_its_path() {
    let scratch = Scratch::new("error-path");
    scratch.project("notes", "AGENT claude\nOS minimal\nNOPE x\n");
    let output = scratch.ap(&scratch.root, &["build", "notes"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).starts_with("notes/Agentfile:3: "),
        "{}",
        stderr(&output)
    );
}

// spec(Build): **Paths in messages.** A build's warnings and errors escape what approval prompts escape in the paths of the Agentfile, its lockfile, and its directory, and quote such a path only where they list grants.
#[test]
fn the_agentfiles_path_prints_escaped_in_build_messages() {
    let scratch = Scratch::new("escape-path");
    let raw = "n\u{202e}o\x1b[8m\nt\u{200b}e s";
    let shown = agentfile::printable(raw);
    let agent = "AGENT claude\nOS minimal\n";
    let hidden = |c: char| {
        c != '\n' && (c.is_control() || agentfile::changes_direction(c) || agentfile::ignorable(c))
    };
    // Builds `raw` with `args`, and gives what it printed on standard error.
    let build = |args: &[&str], code: i32| {
        let output = scratch.ap(&scratch.root, &[&["build", raw], args].concat());
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(code), "{message:?}");
        // Each message is one line, so a newline only ends one.
        assert_eq!(message.lines().count(), 1, "{message:?}");
        assert!(!message.contains(hidden), "{message:?}");
        message
    };
    let starts = |message: String, start: &str| {
        assert!(message.starts_with(start), "{message:?} {start:?}");
    };
    let named = &["-t", "notes"];

    // The directory and the Agentfile that aren't there.
    let missing = format!("ap: {shown} isn't a directory\n");
    assert_eq!(build(named, 1), missing);
    fs::create_dir(scratch.root.join(raw)).unwrap();
    assert_eq!(build(named, 1), format!("ap: no Agentfile in {shown}\n"));

    // An error about a line, and a name that the directory can't give.
    let dir = scratch.project(raw, &format!("{agent}NOPE x\n"));
    starts(build(named, 1), &format!("{shown}/Agentfile:3: "));
    let unnamed = format!("ap: the directory name `{shown}` can't name an agent");
    starts(build(&[], 1), &unnamed);

    // Without a terminal, the grants that nobody approved.
    scratch.write_agentfile(&dir, agent);
    let mut unapproved = scratch.ap_command(&scratch.root);
    let output = unapproved.args(["build", raw, "-t", "notes"]).output();
    let message = stderr(&output.unwrap());
    let quoted = agentfile::print_argument(&format!("{raw}/Agentfile"));
    let asks = format!("ap: {quoted} asks for these grants:\n");
    assert!(message.contains(&asks), "{message:?} {asks:?}");
    assert!(!message.contains(hidden), "{message:?}");

    // A warning, and with `--strict` an error.
    scratch.write_agentfile(&dir, &format!("{agent}ADD ./data\n"));
    fs::create_dir(dir.join("data")).unwrap();
    common::mkfifo(&dir.join("data/pipe"));
    let warning = format!("{shown}/Agentfile:3: warning: skipped ");
    starts(build(named, 0), &warning);
    let strict = format!("{shown}/Agentfile:3: skipped ");
    starts(build(&["-t", "notes", "--strict"], 1), &strict);
    fs::remove_dir_all(dir.join("data")).unwrap();

    // A name that another directory has.
    scratch.write_agentfile(&dir, agent);
    let other = scratch.project("other", agent);
    scratch.build(&other, &[]);
    let taken = build(&["-t", "other"], 1);
    assert!(taken.contains(&format!("/{shown}")), "{taken:?}");

    // Files that can't be read.
    for approval in fs::read_dir(scratch.store().join("approvals")).unwrap() {
        fs::write(approval.unwrap().path(), "NOPE\n").unwrap();
    }
    let approval = build(named, 1);
    starts(approval.clone(), "ap: the approval for ");
    assert!(
        approval.contains(&format!("/{shown}/Agentfile")),
        "{approval:?}"
    );
    let lockfile = dir.join("Agentfile.lock");
    fs::write(&lockfile, "NOPE\n").unwrap();
    starts(build(named, 1), &format!("{shown}/Agentfile.lock:1: "));
    fs::write(&lockfile, b"\xff").unwrap();
    let lockfile = format!("ap: {shown}/Agentfile.lock isn't UTF-8 text\n");
    assert_eq!(build(named, 1), lockfile);
    fs::write(dir.join("Agentfile"), b"\xff").unwrap();
    let text = format!("ap: {shown}/Agentfile isn't UTF-8 text\n");
    assert_eq!(build(named, 1), text);

    // A link to an Agentfile that its own directory doesn't lead to.
    fs::create_dir(dir.join("sub")).unwrap();
    fs::rename(dir.join("Agentfile"), dir.join("sub/agent")).unwrap();
    symlink("sub/agent", dir.join("Agentfile")).unwrap();
    starts(build(named, 1), &format!("ap: {shown}/Agentfile links to "));

    // A link to a name that isn't UTF-8, which APFS refuses.
    if cfg!(target_os = "linux") {
        let name = OsStr::from_bytes(b"\x1b\xff");
        fs::write(dir.join(name), agent).unwrap();
        fs::remove_file(dir.join("Agentfile")).unwrap();
        symlink(name, dir.join("Agentfile")).unwrap();
        fs::remove_file(dir.join("Agentfile.lock")).unwrap();
        let text = build(named, 1);
        let name = agentfile::printable(&name.to_string_lossy());
        let end = format!("/{shown}/{name} isn't UTF-8\n");
        assert!(text.ends_with(&end), "{text:?} {end:?}");
    }
}

// spec(Build): **Paths in messages.** A build's warnings and errors escape what approval prompts escape in the paths of the Agentfile, its lockfile, and its directory, and quote such a path only where they list grants.
#[test]
fn the_path_that_an_agentfile_links_to_prints_escaped_in_build_messages() {
    let scratch = Scratch::new("escape-link");
    let build = |dir: &Path| scratch.ap(dir, &["build", "-t", "notes"]);
    let (link, shown) = unreadable_by_link(&scratch.root, build);
    // Builds `agentfile` through the link, and checks its only message.
    let starts = |agentfile: &str, code: i32, start: &str| {
        let dir = scratch.project(HIDDEN.0, agentfile);
        assert!(dir.join("Agentfile").is_symlink());
        let output = build(&link);
        let messages = lines(&output);
        assert_eq!(output.status.code(), Some(code), "{messages:?}");
        assert_eq!(messages.len(), 1, "{messages:?}");
        let message = &messages[0];
        assert!(
            message.starts_with(&format!("{shown}{start}")),
            "{message:?}"
        );
        assert!(!message.contains(['\x1b', '\u{202e}']), "{message:?}");
    };
    starts("AGENT claude\nOS minimal\nNOPE x\n", 1, ":3: ");
    let data = scratch.root.join(HIDDEN.0).join("data");
    fs::create_dir(&data).unwrap();
    common::mkfifo(&data.join("pipe"));
    let warned = "AGENT claude\nOS minimal\nADD ./data\n";
    starts(warned, 0, ":3: warning: skipped ");
}

// spec(Build): `ap build --strict` turns warnings into errors.
#[test]
fn strict_turns_a_warning_into_an_error() {
    let scratch = Scratch::new("strict");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\nADD ./data\n");
    fs::create_dir(dir.join("data")).unwrap();
    let _socket = bind(&dir.join("data/socket"));

    let output = scratch.ap(&dir, &["build", "--strict"]);
    assert_eq!(output.status.code(), Some(1));
    let error = stderr(&output);
    // The path in it is under the checkout, so it can hold any word, even
    // `warning`.
    assert!(error.starts_with("Agentfile:3: skipped "), "{error}");
    assert!(error.contains("socket"), "{error}");
    assert_eq!(error.lines().count(), 1, "{error}");
    assert!(scratch.agents().list().unwrap().agents.is_empty());
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let warning = error.replacen("Agentfile:3: ", "Agentfile:3: warning: ", 1);
    assert_eq!(stderr(&output), warning);
    scratch.agent("notes");
}

// spec(Grants): `ap` does the same with any name, path, host, or reason that it shows and that a source, an agent, or a guest chose, with any other text that a source names in a build's warnings and errors, with the reason that it gives a client for a session it refuses to start, and with what the processes behind a run's VM, network, and shares write to standard error.
#[test]
fn what_a_source_names_prints_escaped_in_build_messages() {
    // Each source names a text that would drive your terminal, or show a
    // line of its own above the approval prompt, if it were printed as it
    // is.
    let command = printed_raw(
        "escape-command",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n",
        "\x1b[8m\nhi\u{202e}",
        |dir| {
            claude_plugin(&dir.join("tools"), Some("tools"));
            let manifest = concat!(
                r#"{"name": "tools", "commands": "#,
                r#"{"\u001b[8m\nhi\u202e": {"content": "Say hi."}}}"#,
            );
            fs::write(dir.join("tools/.claude-plugin/plugin.json"), manifest).unwrap();
        },
    );
    let hook = printed_raw(
        "escape-hook",
        "AGENT codex:0.171.0\nOS minimal\nPLUGIN ./tools\n",
        "x\x1b[8m",
        |dir| {
            claude_plugin(&dir.join("tools"), Some("tools"));
            plugin_hooks(&dir.join("tools"), &["x\\u001b[8m"]);
        },
    );
    let server = printed_raw(
        "escape-server",
        "AGENT codex:0.171.0\nOS minimal\nMCP ./servers\n",
        "x\x1b[8m",
        |dir| {
            let servers = concat!(
                r#"{"mcpServers": {"x\u001b[8m": "#,
                r#"{"type": "sse", "url": "https://events.example.com/sse"}}}"#,
            );
            mcp_source(&dir.join("servers"), ".mcp.json", servers);
        },
    );
    let skill = printed_raw(
        "escape-skill",
        "AGENT claude\nOS minimal\nSKILL ./review\n",
        "\x1b]52;c;aGk=\x07",
        |dir| {
            fs::create_dir_all(dir.join("review")).unwrap();
            let front = "---\nname: \"\\e]52;c;aGk=\\a\"\ndescription: Reviews.\n---\n\nReview.\n";
            fs::write(dir.join("review/SKILL.md"), front).unwrap();
        },
    );
    let raw: Vec<String> = [command, hook, server, skill]
        .into_iter()
        .flatten()
        .collect();
    assert!(raw.is_empty(), "{raw:#?}");
}

/// Builds `agentfile`, in a project where `source` writes what it names,
/// with no terminal, so approval fails after the warnings print. Gives what
/// `ap build` printed, if a message in it holds a control character or a
/// bidirectional override, or doesn't show `named` as `print_argument`
/// escapes it.
fn printed_raw(name: &str, agentfile: &str, named: &str, source: fn(&Path)) -> Option<String> {
    let scratch = Scratch::new(name);
    let dir = scratch.project("notes", agentfile);
    source(&dir);
    let output = scratch.ap_command(&dir).arg("build").output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{name}");
    let message = stderr(&output);
    // A newline ends a message, and every other one is inside it.
    let hidden = |c: char| c != '\n' && (c.is_control() || agentfile::changes_direction(c));
    let shown = agentfile::print_argument(named);
    (message.contains(hidden) || !message.contains(&shown)).then(|| format!("{name}: {message:?}"))
}

// spec(Build): **Lint.** `ap build` prints no finding of [ap lint](#ap-lint)'s rules.
#[test]
fn build_prints_no_lint_findings() {
    let scratch = Scratch::new("build-no-lint-findings");
    let dir = scratch.project(
        "noisy",
        "AGENT antigravity:1.5.30\nOS minimal\nSYSTEM ./system.md\nSKILL ./skills\n",
    );

    // Build inputs that trigger every `ap lint` rule (`system-size`,
    // `system-unread`, `skill-size`, `duplicate-text`, `rule-conflict`, and
    // `trigger-overlap`) without triggering any `ap build` warning.
    let repeated = (1..=20)
        .map(|n| format!("word{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut system = format!("Always use spaces.\n\n{repeated}\n\n");
    for n in 1..=205 {
        system.push_str(&format!("Guideline {n}: {}.\n", "x".repeat(120)));
    }
    fs::write(dir.join("system.md"), system).unwrap();

    fs::create_dir_all(dir.join("skills/report")).unwrap();
    let mut report_skill = format!(
        "---\n\
         name: report\n\
         description: Analyze repository logs and generate concise weekly status reports.\n\
         ---\n\
         Never use spaces.\n\n\
         {repeated}\n\n"
    );
    for n in 1..=505 {
        report_skill.push_str(&format!("Step {n}.\n"));
    }
    fs::write(dir.join("skills/report/SKILL.md"), report_skill).unwrap();

    fs::create_dir_all(dir.join("skills/report-summary")).unwrap();
    fs::write(
        dir.join("skills/report-summary/SKILL.md"),
        "---\n\
         name: report-summary\n\
         description: Analyze repository logs and generate concise monthly status reports.\n\
         ---\n\
         Keep summaries short.\n",
    )
    .unwrap();

    let rules = [
        "system-size",
        "system-unread",
        "skill-size",
        "duplicate-text",
        "rule-conflict",
        "trigger-overlap",
    ];

    // Confirm `ap lint` reports every rule and `ap lint --strict` fails.
    let lint = scratch.ap(&dir, &["lint"]);
    assert_eq!(lint.status.code(), Some(0), "{}", stderr(&lint));
    let lint_err = stderr(&lint);
    for rule in rules {
        assert!(
            lint_err.contains(&format!("warning: {rule}:")),
            "expected {rule} from `ap lint`: {lint_err}"
        );
    }
    let strict_lint = scratch.ap(&dir, &["lint", "--strict"]);
    assert_eq!(
        strict_lint.status.code(),
        Some(1),
        "{}",
        stderr(&strict_lint)
    );

    // Neither `ap build` nor `ap build --strict` prints any lint finding.
    for args in [&["build"][..], &["build", "--strict"][..]] {
        let out = scratch.ap(&dir, args);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        let err = stderr(&out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            err.is_empty(),
            "`ap {}` printed warnings: {err}",
            args.join(" ")
        );
        for rule in rules {
            assert!(
                !stdout.contains(rule),
                "`ap {}` mentioned {rule} on stdout: {stdout}",
                args.join(" ")
            );
        }
    }
}

// spec(Commands): `ap build`, `ap update`, and `ap lint --cost` do the same for their standard output, and exit with status 1 if they can't write it.
// spec(Commands): `ap build` and `ap update` keep the agent that they built, and its `Agentfile.lock`, all the same.
#[cfg(target_os = "linux")]
#[test]
fn a_build_that_can_t_write_its_output_fails_and_keeps_the_agent() {
    let scratch = Scratch::new("output-full");
    for command in ["build", "update"] {
        let dir = scratch.project(command, "AGENT claude:2.1.3\nOS minimal\n");
        // The lockfile names no OS image yet, so the build writes it.
        let path = dir.join("Agentfile.lock");
        let lock = fs::read_to_string(&path).unwrap();
        let harness = common::locked_harness(&lock);
        fs::write(&path, format!("LOCK 1\n{harness}\n")).unwrap();
        let mut build = scratch.command(&dir, &[command], &[], "");
        let output = build.stdout(full()).output().unwrap();
        assert_eq!(
            stderr(&output),
            "ap: can't write to standard output: No space left on device (os error 28)\n",
            "{command}"
        );
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert!(!scratch.agent(command).layers.is_empty(), "{command}");
        assert_eq!(fs::read_to_string(&path).unwrap(), lock, "{command}");
    }
}

// spec(Commands): `ap build`, `ap update`, and `ap lint --cost` do the same for their standard output, and exit with status 1 if they can't write it.
#[test]
fn a_build_whose_reader_went_away_is_no_error() {
    let scratch = Scratch::new("output-unread");
    for command in ["build", "update"] {
        let dir = scratch.project(command, "AGENT claude:2.1.3\nOS minimal\n");
        let mut build = scratch.command(&dir, &[command], &[], "");
        let output = build.stdout(unread()).output().unwrap();
        assert_eq!(stderr(&output), "", "{command}");
        assert_eq!(output.status.code(), Some(0), "{command}");
        assert!(!scratch.agent(command).layers.is_empty(), "{command}");
    }
}
