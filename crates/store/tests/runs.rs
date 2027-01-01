//! The store keeps each run under its name, and a run is active while the
//! process that started it holds the lock on its record.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use store::{Runs, TranscriptMark, random_name, sha256, valid_run_name};

#[cfg(target_os = "linux")]
mod common;

/// A fresh store root for one test.
fn store_root(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("runs")
        .join(test);
    let _ = fs::remove_dir_all(&dir);
    dir.join("home/.local/share/ap")
}

// spec(Run): `ap` picks the name at random, and picks again if the store already has a run with that name.
#[test]
fn a_name_the_store_has_is_picked_again() {
    let root = store_root("again");
    let runs = Runs::new(&root);
    let first = runs.create("notes", 7).unwrap();
    let mut picks = vec![Ok("k3x9q2mf".to_owned()), Ok(first.name.clone())];
    let second = runs
        .create_with("notes", 9, || picks.pop().unwrap())
        .unwrap();
    assert!(picks.is_empty());
    assert_eq!(second.name, "k3x9q2mf");
    assert_eq!(runs.get(&first.name).unwrap().unwrap().started, 7);
    assert_eq!(runs.get("k3x9q2mf").unwrap(), Some(second));
    // Only the two records are left, with no unfinished file.
    assert_eq!(fs::read_dir(root.join("runs")).unwrap().count(), 2);
}

#[test]
fn a_run_is_of_an_agent_or_of_an_image_by_its_digest() {
    let runs = Runs::new(store_root("digest"));
    let digest = sha256(b"image");
    for of in ["notes", &digest] {
        let run = runs.create(of, 7).unwrap();
        assert_eq!(run.agent, *of);
        assert_eq!(runs.get(&run.name).unwrap(), Some(run));
    }
    for of in ["Notes", &digest[1..], &digest.to_uppercase(), ".."] {
        // One digit short of a digest, it is an agent's name.
        let is_name = of.len() == 63;
        assert_eq!(runs.create(of, 7).is_ok(), is_name, "{of}");
    }
}

// spec(Run): A command that takes a run accepts a name of any length, so names can get longer later.
#[test]
fn a_name_shorter_or_longer_than_a_new_one_names_a_run() {
    for name in ["k", "k3x", "k3x9q2mfa1b2c3d4e5f6g7h8"] {
        assert!(valid_run_name(name), "{name}");
    }
}

#[test]
fn a_run_is_active_while_its_record_is_locked() {
    let runs = Runs::new(store_root("active"));
    let run = runs.create("notes", 1).unwrap();
    assert!(!runs.active(&run.name).unwrap());
    let file = runs.hold(&run.name).unwrap();
    assert!(runs.active(&run.name).unwrap());
    drop(file);
    assert!(!runs.active(&run.name).unwrap());
    assert!(!runs.active("k3x9q2mf").unwrap());
    assert_eq!(runs.get("k3x9q2mf").unwrap(), None);
    assert!(runs.get("../agents").is_err());
    assert!(runs.hold("k3x9q2mf").is_err());
    assert!(runs.create("Notes", 1).is_err());
    assert!(random_name().is_ok());
}

#[test]
fn a_run_is_active_while_a_file_that_can_only_read_its_record_holds_it() {
    let runs = Runs::new(store_root("read"));
    let run = runs.create("notes", 1).unwrap();
    let file = runs.lock(&run.name).unwrap();
    // The run process and a share server each have a copy.
    let copy = file.try_clone().unwrap();
    drop(file);
    assert!(runs.active(&run.name).unwrap());
    drop(copy);
    assert!(!runs.active(&run.name).unwrap());
}

#[test]
fn a_record_that_you_can_only_read_still_says_whether_its_run_is_active() {
    use std::os::unix::fs::PermissionsExt;
    let root = store_root("read-only");
    let runs = Runs::new(&root);
    let run = runs.create("notes", 1).unwrap();
    let record = root.join("runs").join(&run.name);
    fs::set_permissions(record, fs::Permissions::from_mode(0o400)).unwrap();
    assert!(!runs.active(&run.name).unwrap());
    let _file = runs.lock(&run.name).unwrap();
    assert!(runs.active(&run.name).unwrap());
}

/// To see whether a run is active takes its lock for a moment, so a second
/// look waits for the first, and doesn't take it for the run.
#[cfg(target_os = "linux")]
#[test]
fn two_looks_at_an_ended_run_at_once_both_find_it_ended() {
    let root = store_root("looks");
    let runs = Runs::new(&root);
    let run = runs.create("notes", 1).unwrap();
    let dir = root.join("runs");
    // The first look, held still between its locks and letting them go.
    let first = fs::File::open(&dir).unwrap();
    first.lock().unwrap();
    let looked = runs.hold(&run.name).unwrap();

    std::thread::scope(|scope| {
        let second = scope.spawn(|| runs.active(&run.name).unwrap());
        common::wait_until("the second look", || {
            second.is_finished() || common::waits_for_a_lock_on(&dir)
        });
        drop(looked);
        drop(first);
        assert!(!second.join().unwrap(), "the run has ended");
    });
}

#[test]
fn a_run_ends_when_its_hold_drops_though_a_copy_of_the_file_is_open() {
    let runs = Runs::new(store_root("copied"));
    let run = runs.create("notes", 1).unwrap();
    let held = runs.hold(&run.name).unwrap();
    // A child that another thread forked has a copy of the file until its
    // exec, and the copy shares the lock, as this one does.
    let copy = held.try_clone().unwrap();
    drop(held);
    assert!(!runs.active(&run.name).unwrap());
    drop(copy);
}

#[test]
fn a_run_keeps_its_status_and_log_until_it_is_removed() {
    let root = store_root("kept");
    let runs = Runs::new(&root);
    assert_eq!(runs.list().unwrap().runs, Vec::new());
    let run = runs.create("notes", 1).unwrap();
    let other = runs.create("other", 2).unwrap();
    assert!(runs.log(&run.name).unwrap().is_none());
    let mut log = runs.create_log(&run.name).unwrap();
    log.write_all(b"said").unwrap();
    assert!(runs.create_log(&run.name).is_err());
    assert_eq!(
        io::read_to_string(runs.log(&run.name).unwrap().unwrap()).unwrap(),
        "said"
    );

    let ports = [
        store::Forward {
            host: 5174,
            guest: 5173,
        },
        store::Forward {
            host: 9000,
            guest: 8080,
        },
    ];
    store::record_ports(&runs.appending(&run.name).unwrap(), &ports).unwrap();
    let held = runs.hold(&run.name).unwrap();
    store::record_exit(&held, 3).unwrap();
    drop(held);
    let kept = runs.get(&run.name).unwrap().unwrap();
    assert_eq!((kept.exited, kept.ports), (Some(3), ports.to_vec()));
    let mut listed = runs.list().unwrap().runs;
    listed.sort_by_key(|run| run.started);
    assert_eq!(
        listed
            .iter()
            .map(|run| (&*run.agent, run.exited))
            .collect::<Vec<_>>(),
        [("notes", Some(3)), ("other", None)]
    );

    runs.remove(&run.name).unwrap();
    runs.remove(&run.name).unwrap();
    assert_eq!(runs.get(&run.name).unwrap(), None);
    assert!(runs.log(&run.name).unwrap().is_none());
    assert_eq!(runs.list().unwrap().runs, vec![other]);
    assert!(runs.remove("../agents").is_err());
    assert!(runs.log("../agents").is_err());
}

// spec(SHARE): The next run starts from your current files, not from earlier unapplied changes.
#[test]
fn each_run_gets_a_pending_directory_of_its_own() {
    use std::os::unix::fs::PermissionsExt;
    let root = store_root("pending");
    let runs = Runs::new(&root);
    let run = runs.create("notes", 1).unwrap();
    let pending = runs.create_pending(&run.name).unwrap();
    assert_eq!(pending, root.join("pending").join(&run.name));
    for dir in [&pending, &root.join("pending")] {
        let mode = fs::metadata(dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
    }
    // A run never takes over another's changes.
    fs::write(pending.join("records"), "").unwrap();
    let error = runs.create_pending(&run.name).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    let other = runs.create("notes", 2).unwrap();
    assert!(runs.create_pending(&other.name).is_ok());
    assert!(runs.create_pending("../escape").is_err());
}

/// Run by `a_share_s_pending_directory_is_on_disk_before_its_run_starts`, in
/// a child process: makes a run's pending directory, with two shares.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "a helper that the test of what is synced runs in a child process"]
fn make_a_pending_directory_with_two_shares() {
    let root = std::env::var_os("RUNS_TEST_ROOT").expect("RUNS_TEST_ROOT");
    let runs = Runs::new(root);
    runs.create_pending("k3x9q2mf").unwrap();
    for share in ["/work/one", "/work/two"] {
        runs.create_pending_share("k3x9q2mf", Path::new(share))
            .unwrap();
    }
}

// The share server syncs what the agent's fsync needs in the share's own
// directory, and nothing above it. So a power loss could lose the directory,
// or leave its `root` empty, unless both were on disk before the run starts.
#[cfg(target_os = "linux")]
#[test]
fn a_share_s_pending_directory_is_on_disk_before_its_run_starts() {
    use std::process::Command;
    let root = store_root("pending-synced");
    let home = root.ancestors().nth(3).unwrap();
    let test = home.parent().unwrap();
    fs::create_dir_all(test).unwrap();
    let trace = test.join("trace");
    let output = Command::new("strace")
        .args(["-f", "-qq", "-y", "-e", "status=successful", "-e"])
        .arg("trace=?mkdir,mkdirat,openat,write,fsync,fdatasync")
        .arg("-o")
        .arg(&trace)
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "make_a_pending_directory_with_two_shares"])
        .args(["--ignored", "--test-threads", "1", "--quiet"])
        .env("RUNS_TEST_ROOT", &root)
        .output()
        .expect("this test runs itself under strace, which must be on PATH");
    assert!(output.status.success(), "{output:?}");

    let trace = fs::read_to_string(trace).unwrap();
    let steps: Vec<_> = trace.lines().filter_map(changed_or_synced).collect();
    for share in ["1", "2"] {
        let file = root.join("pending/k3x9q2mf").join(share).join("root");
        for path in file.ancestors().take_while(|path| path.starts_with(home)) {
            let last = |synced| steps.iter().rposition(|step| *step == (synced, path));
            let changed = last(false);
            assert!(changed.is_some(), "{} never changed", path.display());
            assert!(
                last(true) > changed,
                "{} isn't synced after its last change:\n{trace}",
                path.display()
            );
        }
    }
}

/// The file or directory that a line of `strace -y`'s output syncs, with
/// `true`, or whose contents it changes, with `false`. A new name changes
/// the directory that holds it.
#[cfg(target_os = "linux")]
fn changed_or_synced(line: &str) -> Option<(bool, &Path)> {
    let (call, arguments) = line.split_once('(')?;
    let open = || Some(Path::new(arguments.split_once('<')?.1.split_once('>')?.0));
    let named = || Path::new(arguments.split('"').nth(1)?).parent();
    // With `-f`, each line starts with the id of the process that called.
    match call.split_whitespace().last()? {
        "fsync" | "fdatasync" => Some((true, open()?)),
        "write" => Some((false, open()?)),
        "openat" if !arguments.contains("O_CREAT") => None,
        _ => Some((false, named()?)),
    }
}

// spec(SHARE): `ap` never gives a run the name of an agent in the store.
#[test]
fn a_run_never_takes_an_agent_s_name() {
    let root = store_root("agent-name");
    let agents = store::Agents::new(&root);
    agents
        .record(
            &store::Agent {
                name: "k3x9q2mf".to_owned(),
                edition: store::DEFAULT_EDITION,
                directory: "/work/k3x9q2mf".to_owned(),
                directory_id: None,
                agentfile: "/work/k3x9q2mf/Agentfile".to_owned(),
                layers: Vec::new(),
                sealed: Vec::new(),
                kinds: Vec::new(),
                declared: vec![store::Declared {
                    name: "AGENT".to_owned(),
                    arguments: vec!["claude".to_owned()],
                }],
            },
            false,
        )
        .unwrap();
    let runs = Runs::new(&root);
    let mut picks = vec![Ok("a1b2c3d4".to_owned()), Ok("k3x9q2mf".to_owned())];
    let run = runs
        .create_with("notes", 1, || picks.pop().unwrap())
        .unwrap();
    assert!(picks.is_empty());
    assert_eq!(run.name, "a1b2c3d4");
    assert_eq!(runs.get("k3x9q2mf").unwrap(), None);
}

// spec(SHARE): `ap discard <agent | run>` throws the changes away.
#[test]
fn discard_removes_a_directory_you_can_t_write_to() {
    use std::os::unix::fs::PermissionsExt;
    let root = store_root("discard-read-only");
    let runs = Runs::new(&root);
    let run = runs.create("notes", 1).unwrap();
    runs.create_pending(&run.name).unwrap();
    let share = runs
        .create_pending_share(&run.name, Path::new("/x"))
        .unwrap();
    let hooks = share.join("git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    fs::write(hooks.join("pre-commit"), "").unwrap();
    fs::set_permissions(&hooks, fs::Permissions::from_mode(0o555)).unwrap();
    // A symlink to a directory you can't write to isn't followed.
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
    std::os::unix::fs::symlink(&outside, share.join("git/link")).unwrap();
    runs.discard(&run.name).unwrap();
    assert!(!root.join("pending").join(&run.name).exists());
    let mode = fs::metadata(&outside).unwrap().permissions().mode();
    assert_eq!(mode & 0o7777, 0o500);
}

// spec(ap trace): `ap` keeps a run's transcript in the store, in a file that only you can read.
// spec(ap trace): A run's transcript is kept and deleted with its log, so a finished run's transcript is kept until `ap rm <agent>` or `ap reset <agent>` deletes it.
#[test]
fn a_run_keeps_its_0600_transcript_until_it_is_removed() {
    use std::os::unix::fs::PermissionsExt;
    let root = store_root("transcript");
    let runs = Runs::new(&root);
    let run = runs.create("notes", 1).unwrap();
    let marks = [TranscriptMark::Limited, TranscriptMark::LeftOut];
    assert!(runs.transcript(&run.name).unwrap().is_none());
    for mark in marks {
        assert!(!runs.transcript_has(&run.name, mark).unwrap());
    }

    let mut transcript = runs.create_transcript(&run.name).unwrap();
    transcript.write_all(b"{\"jsonrpc\":\"2.0\"}\n").unwrap();
    // Can't create a second transcript for the same run.
    assert!(runs.create_transcript(&run.name).is_err());

    let path = root.join("transcripts").join(&run.name);
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "{}", path.display());
    let dir_mode = fs::metadata(root.join("transcripts"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(dir_mode & 0o777, 0o700);
    assert_eq!(
        io::read_to_string(runs.transcript(&run.name).unwrap().unwrap()).unwrap(),
        "{\"jsonrpc\":\"2.0\"}\n"
    );

    runs.mark_transcript(&run.name, marks[0]).unwrap();
    assert!(runs.transcript_has(&run.name, marks[0]).unwrap());
    assert!(!runs.transcript_has(&run.name, marks[1]).unwrap());
    runs.mark_transcript(&run.name, marks[1]).unwrap();
    assert!(runs.transcript_has(&run.name, marks[1]).unwrap());
    for mark in ["limit", "left-out"] {
        let path = root
            .join("transcripts")
            .join(format!("{}.{mark}", run.name));
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mark}");
    }

    runs.remove(&run.name).unwrap();
    assert!(runs.transcript(&run.name).unwrap().is_none());
    assert!(runs.transcript("../agents").is_err());
    assert!(runs.create_transcript("../agents").is_err());
    for mark in marks {
        assert!(!runs.transcript_has(&run.name, mark).unwrap());
        assert!(runs.mark_transcript("../agents", mark).is_err());
        assert!(runs.transcript_has("../agents", mark).is_err());
    }
}
