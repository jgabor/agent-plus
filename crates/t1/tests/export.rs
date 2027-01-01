//! What `ap build --exe` writes, run as on a machine that has never had an
//! `ap`: with a new home, no local store, and no network. Checks beside `ap
//! build`'s own follow what it refuses.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use store::{Agent, Agents, DEFAULT_EDITION};
use t1::scratch::{Run, Scratch};
use t1::{guest_binary, kernel, os, sha256};

/// How long each `ap` or export may take: a guard against a hang.
const TIMEOUT: Duration = Duration::from_secs(240);
/// The fake harness exits with this, so that a run's status is the harness's.
const STATUS: i32 = 3;

/// An Agentfile for the fake harness, with `lines` after its first ones.
fn agentfile(lines: &str) -> String {
    format!("AGENT codex:0.137.0\nOS minimal\nENV FAKE_HARNESS_STATUS {STATUS}\nNETWORK -\n{lines}")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Builds the agent `name` from `lines`, and exports it with `exe`, an
/// `--exe` option, from the scratch's directory `out`. Returns its image's
/// digest, as the build printed it.
fn export(scratch: &Scratch, name: &str, lines: &str, exe: &str) -> String {
    scratch.build(name, &agentfile(lines));
    let output = exporting(scratch, name, exe).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = text(&output.stdout);
    let mut digests = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("image "));
    let digest = digests.next().expect("no digest").to_owned();
    assert_eq!(digests.next(), None, "{stdout}");
    digest
}

/// The build that exports the agent `name`, which is built already, with the
/// option `exe`, from the scratch's directory `out`.
fn exporting(scratch: &Scratch, name: &str, exe: &str) -> Command {
    let dir = scratch.root.join(name);
    let mut command = scratch.command(&["build", exe, dir.to_str().unwrap()]);
    let out = scratch.root.join("out");
    fs::create_dir_all(&out).unwrap();
    command.current_dir(out);
    command
}

/// A home that no `ap` has used, with an exported agent.
struct Machine {
    /// An `ap` with the same home, to look with. The export never sees it.
    ap: Scratch,
    exe: PathBuf,
    /// The directory that the export starts from.
    here: PathBuf,
}

impl Machine {
    /// The machine `name`, with the export `exe`, which it gets a copy of
    /// under the name `notes.run`.
    fn new(scratch: &Scratch, name: &str, exe: &Path) -> Machine {
        let root = scratch.root.join(name);
        for dir in ["home", "here"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        copy(&guest_binary::ap(), &root.join("ap"));
        let copied = root.join("notes.run");
        copy(exe, &copied);
        let mut ap = Scratch::open(&root, TIMEOUT);
        // Beside the scratch's own, whose path is short enough for a socket.
        ap.runtime = scratch.runtime.join(name);
        fs::create_dir(&ap.runtime).unwrap();
        fs::set_permissions(&ap.runtime, fs::Permissions::from_mode(0o700)).unwrap();
        Machine {
            exe: copied,
            here: root.join("here"),
            ap,
        }
    }

    /// The export with `args`, with no network, no `PATH`, and no input.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("unshare");
        command
            .args(["--user", "--map-current-user", "--net", "timeout"])
            .args(["-k", "10", &TIMEOUT.as_secs().to_string()])
            .arg(&self.exe)
            .args(args)
            .current_dir(&self.here)
            .env_clear()
            .env("HOME", &self.ap.home)
            .env("XDG_RUNTIME_DIR", &self.ap.runtime)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs the export with `args`, which must end with the harness's status,
    /// and returns what it printed.
    fn ran(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert_eq!(output.status.code(), Some(STATUS), "{output:?}");
        text(&output.stdout)
    }

    /// Approves the grants that the export's first run asks for, and returns
    /// what it asked.
    fn approve(&self) -> String {
        let asked = self.run(&["-p", "hi"]);
        assert_eq!(asked.status.code(), Some(125), "{asked:?}");
        let asked = text(&asked.stderr);
        let grants: String = (asked.lines())
            .filter_map(|line| line.strip_prefix("  "))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(self.ap.root.join("grants"), grants).unwrap();
        asked
    }

    /// The `--approve` option for what [`Machine::approve`] approved.
    fn approved(&self) -> String {
        format!("--approve={}", self.ap.root.join("grants").display())
    }

    /// Checks that the run `command` fails because the export is damaged.
    fn damaged(&self, mut command: Command) {
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        let stderr = text(&output.stderr);
        assert!(stderr.contains("this export is damaged"), "{stderr}");
        assert_eq!(text(&output.stdout), "");
    }

    /// The name of each run of the image `digest`.
    fn runs(&self, digest: &str) -> Vec<String> {
        let listed = text(&self.ap.ap(&["ps", "-a"]).stdout);
        let rows = listed.lines().filter(|row| row.contains(digest));
        rows.map(|row| row.split_whitespace().next().unwrap().to_owned())
            .collect()
    }

    fn store(&self) -> PathBuf {
        self.ap.home.join(".local/share/ap")
    }

    /// The layers in the store that runs read, by digest, each with its inode
    /// number, which a new copy changes.
    fn layers(&self) -> BTreeMap<String, u64> {
        let Ok(copies) = fs::read_dir(self.store().join("plain-layers")) else {
            return BTreeMap::new();
        };
        let copies = copies.map(|entry| entry.unwrap());
        (copies.map(|entry| (entry.file_name(), entry.metadata().unwrap().ino())))
            .map(|(name, inode)| (name.into_string().unwrap(), inode))
            .collect()
    }
}

/// Copies `from` to `to` in a process of its own. A file that this process
/// had open to write could still be open in a child that another test starts,
/// and then no process can run it.
fn copy(from: &Path, to: &Path) {
    let status = Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(status.success(), "cp: {status}");
}

/// Changes the byte at `at` in `file`, as [`copy`] copies.
fn change(file: &Path, at: u64) {
    let byte = {
        let mut byte = [0];
        let file = fs::File::open(file).unwrap();
        file.read_exact_at(&mut byte, at).unwrap();
        byte[0]
    };
    let mut dd = Command::new("dd")
        .arg(format!("of={}", file.display()))
        .arg(format!("seek={at}"))
        .args(["bs=1", "count=1", "conv=notrunc", "status=none"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = dd.stdin.take().unwrap();
    input.write_all(&[byte ^ 1]).unwrap();
    drop(input);
    assert!(dd.wait().unwrap().success());
}

/// Each file below `dir`, but for what is below `except`.
fn files(dir: &Path, except: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path == except {
            continue;
        }
        match fs::symlink_metadata(&path).unwrap().is_dir() {
            true => found.extend(files(&path, except)),
            false => found.push(path),
        }
    }
    found
}

// spec(ap build): `ap build --exe` exports an agent as a standalone executable.
// spec(ap build): **Path.** `ap build --exe` builds the agent as `ap build` does, and then writes the executable to your current directory, under the agent's name.
// spec(ap build): **Digest.** On success, `ap build --exe` prints `image <digest>` on standard output, with the image's digest as 64 lowercase hexadecimal digits.
// spec(ap build): **Host.** The executable is for the kind of host that wrote it, with the same operating system and CPU architecture.
// spec(ap build): It needs no `ap` and no local store on the machine that runs it.
// spec(ap build): **Options.** The executable runs its image as `ap run` runs an agent.
// spec(ap build): It takes the options that `ap run` takes with an agent's name, and any other argument is bad usage.
// spec(ap build): **What it keeps.** The executable keeps its approval, its persisted state, its runs' logs, transcripts, and pending changes, and an uncompressed copy of each layer in the local store, and makes the store if there is none.
// spec(ap build): Once its run ends, the executable leaves no file outside the local store, apart from what the run wrote to a share or a recording.
// spec(Grants): Images that weren't built from a local Agentfile (pulled or exported) have no build context.
// spec(Grants): Persisted state lives in the local store under the image's digest, never under a local agent's name, so such an image never sees a local agent's sign-in.
// spec(Grants): `ap reset` also takes a digest, so you can delete an old version's state.
#[test]
fn an_exported_agent_runs_with_no_ap_no_store_and_no_network() {
    let scratch = Scratch::new("export", os::put, TIMEOUT);
    fs::create_dir_all(scratch.root.join("notes/shared")).unwrap();
    let lines = "WORKDIR ~\nPERSIST home\nSHARE ./shared ~/shared rw\n";
    let digest = &export(&scratch, "notes", lines, "--exe");
    assert!(store::is_digest(digest), "{digest}");
    let exe = scratch.root.join("out/notes");
    // The same kind of ELF file as the `ap` that wrote it.
    let header = |path: &Path| {
        let mut header = [0; 20];
        let mut file = fs::File::open(path).unwrap();
        file.read_exact(&mut header).unwrap();
        header
    };
    assert_eq!(header(&exe), header(&guest_binary::ap()));

    let machine = Machine::new(&scratch, "other", &exe);
    fs::create_dir(machine.here.join("shared")).unwrap();
    for args in [
        &["notes"][..],
        &["ps"],
        &["--version"],
        &["--nope"],
        &["-t", "name"],
        &["-i", "-i"],
    ] {
        let output = machine.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(text(&output.stderr).starts_with("usage: "), "{output:?}");
    }
    assert!(!machine.store().exists());

    // The question shows the digest that the build printed, and the share
    // from where the export starts.
    let asked = machine.approve();
    assert!(asked.contains(&format!("image {digest} asks")), "{asked}");
    let shared = machine.here.join("shared");
    assert!(
        asked.contains(&format!("PATH {}", shared.display())),
        "{asked}"
    );
    let steps = "put kept first\nput shared/made by the run\ntext a word from the model";
    machine.ran(&[&machine.approved(), "-p", steps]);
    assert_eq!(
        fs::read_to_string(shared.join("made")).unwrap(),
        "by the run\n"
    );
    let layers = machine.layers();
    let built = Agents::new(scratch.home.join(".local/share/ap"))
        .get("notes")
        .unwrap()
        .unwrap();
    assert!(!layers.is_empty());
    assert!((built.layers.iter()).all(|layer| layers.contains_key(&layer.digest)));
    assert_eq!(
        fs::read_dir(machine.store().join("zstd-layers"))
            .unwrap()
            .count(),
        0
    );
    let state = machine.store().join("state").join(digest);
    assert!(state.exists());
    let [first] = &machine.runs(digest)[..] else {
        panic!("not one run")
    };
    let said = |command: &str, run: &str| {
        let output = machine.ap.ap(&[command, run]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        text(&output.stdout)
    };
    assert!(said("logs", first).starts_with("{\"arguments\":"));
    let traced = said("trace", first);
    assert!(traced.contains("a word from the model"), "{traced}");

    // The second run has the approval, the home, and the layers. The share
    // from the command line needs no approval, and is where the harness starts.
    let typed = machine.ap.root.join("typed");
    fs::create_dir(&typed).unwrap();
    fs::write(typed.join("here"), "").unwrap();
    let steps = "await /home/agent/kept\nawait here\nput pending theirs";
    machine.ran(&["--share", typed.to_str().unwrap(), "--prompt", steps]);
    assert_eq!(machine.layers(), layers);
    // What it wrote to that share is a pending change.
    let runs = machine.runs(digest);
    let second = runs.iter().find(|run| *run != first).unwrap();
    let changed = said("diff", second);
    assert!(changed.contains("pending"), "{changed}");
    assert!(!typed.join("pending").exists());
    said("discard", second);

    // Nothing is left but the store, and what the run wrote to the share.
    let none: [PathBuf; 0] = [];
    assert_eq!(files(&machine.ap.home, &machine.store()), none);
    assert_eq!(files(&machine.ap.runtime, Path::new("")), none);
    assert_eq!(files(&machine.here, Path::new("")), [shared.join("made")]);

    let reset = machine.ap.ap(&["reset", digest]);
    assert_eq!(reset.status.code(), Some(0), "{reset:?}");
    assert!(!state.exists());
}

#[test]
fn a_freed_layer_stays_for_an_active_export_and_is_back_for_the_next() {
    let scratch = Scratch::new("export-freed", os::put, TIMEOUT);
    export(&scratch, "notes", "", "--exe=notes.run");
    let machine = Machine::new(&scratch, "other", &scratch.root.join("out/notes.run"));
    machine.approve();
    let wait = "await /home/agent/go";
    let mut command = machine.command(&[&machine.approved(), "-p", wait]);
    let mut active = Run::start(&machine.ap, &mut command);
    let layers = machine.layers();
    assert!(!layers.is_empty());

    // Removing any agent frees each layer that no agent in the store has.
    let other = Agent {
        name: "other".to_owned(),
        edition: DEFAULT_EDITION,
        directory: "/work/other".to_owned(),
        directory_id: None,
        agentfile: "/work/other/Agentfile".to_owned(),
        layers: Vec::new(),
        sealed: Vec::new(),
        kinds: Vec::new(),
        declared: Vec::new(),
    };
    Agents::new(machine.store()).record(&other, false).unwrap();
    let removed = machine.ap.ap(&["rm", "other"]);
    assert_eq!(removed.status.code(), Some(0), "{removed:?}");
    assert_eq!(machine.layers(), BTreeMap::new());

    // The active run reads what its guest hasn't read before. Its init is the
    // `ap` that was installed, without what the export added to it.
    let exec = |script: &str| {
        let output = (machine.ap).ap(&["exec", &active.name, "sh", "-c", script]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        text(&output.stdout)
    };
    assert_eq!(
        exec(
            "cat /usr/bin/* /usr/lib/* 2>&1 > /dev/null | grep -v 'Is a directory\\|ermission denied'; echo read"
        ),
        "read\n"
    );
    let init = exec("sha256sum < /usr/local/bin/xdg-open");
    assert_eq!(init, format!("{}  -\n", sha256(&guest_binary::ap())));
    exec("touch /home/agent/go");
    let ended = active.process.0.wait().unwrap();
    assert_eq!(ended.code(), Some(STATUS));

    machine.ran(&["-p", "hi"]);
    let back: Vec<String> = machine.layers().into_keys().collect();
    assert_eq!(back, Vec::from_iter(layers.into_keys()));
}

// spec(ap build): When an executable that was cut short still starts, or its run reads a part that was changed, the run fails with exit status 125, and says that the export is damaged.
// spec(ap build): The local store is `$XDG_DATA_HOME/ap`, or `~/.local/share/ap` when that variable isn't an absolute path.
#[test]
fn a_damaged_export_says_so() {
    let scratch = Scratch::new("export-damaged", os::put, TIMEOUT);
    export(&scratch, "notes", "", "--exe=notes.run");
    let exe = scratch.root.join("out/notes.run");
    let size = fs::metadata(&exe).unwrap().len();
    let ap = fs::metadata(guest_binary::ap()).unwrap().len();

    // What a start finds before it reads its arguments, or makes a store.
    let cut = |size: u64| {
        move |file: &Path| {
            let size = format!("--size={size}");
            let status = Command::new("truncate").arg(size).arg(file).status();
            assert!(status.unwrap().success());
        }
    };
    let machine = Machine::new(&scratch, "start", &exe);
    let damage: [&dyn Fn(&Path); 5] = [
        &cut(size - 1),
        &cut(size / 2),
        &cut(ap),
        // The end of the `ap`, which no process loads, and the index.
        &|file| change(file, ap - 1),
        &|file| change(file, ap + 5),
    ];
    for damage in damage {
        copy(&exe, &machine.exe);
        damage(&machine.exe);
        machine.damaged(machine.command(&["--nope"]));
    }
    assert!(!machine.store().exists());

    // The end of the last layer, before the 9 bytes that hold the level it was
    // compressed at, which no run reads.
    let machine = Machine::new(&scratch, "layer", &exe);
    machine.approve();
    change(&machine.exe, size - 10);
    let approved = &machine.approved();
    let data = machine.ap.root.join("data");
    let mut there = machine.command(&[approved, "-p", "hi"]);
    there.env("XDG_DATA_HOME", &data);
    machine.damaged(there);
    assert!(data.join("ap/plain-layers").exists());
    assert!(!machine.store().exists());
    let mut here = machine.command(&[approved, "-p", "hi"]);
    here.env("XDG_DATA_HOME", "data");
    machine.damaged(here);
    assert!(machine.store().exists());
    let built = Agents::new(scratch.home.join(".local/share/ap"));
    let last = built.get("notes").unwrap().unwrap().layers.pop().unwrap();
    assert!(!machine.layers().contains_key(&last.digest));

    // The kernel, which follows the index.
    let machine = Machine::new(&scratch, "kernel", &exe);
    machine.approve();
    let start = &fs::read(kernel::vmlinux()).unwrap()[..64];
    let whole = fs::read(&exe).unwrap();
    let at = (whole[ap as usize..]
        .windows(start.len())
        .position(|piece| piece == start))
    .unwrap();
    change(&machine.exe, ap + at as u64 + 100_000);
    machine.damaged(machine.command(&[&machine.approved(), "-p", "hi"]));
}

// spec(ap build): `--exe=<path>` writes it to `<path>` instead, which resolves against your current directory, with no `~` expansion.
// spec(ap build): An executable that an earlier `ap build --exe` wrote there is replaced.
// spec(ap build): A build that fails or is killed leaves what was there, and a killed one can leave an unfinished file beside it, whose name starts with a dot.
// spec(ap build): When only the export fails, the agent stays built.
#[test]
fn an_export_is_replaced_whole_or_not_at_all() {
    let scratch = Scratch::new("export-replaced", os::put, TIMEOUT);
    let dir = scratch.root.join("out/~");
    fs::create_dir_all(&dir).unwrap();
    let exe = "--exe=~/notes.run";
    let first = export(&scratch, "notes", "", exe);
    let path = dir.join("notes.run");
    // It is an export under any name, such as one that an `ap` starts a part
    // of itself with, or that a guest runs to open a URL.
    for name in [
        "ap",
        "ap-network",
        "ap-run-process",
        "ap-session",
        "xdg-open",
    ] {
        let mut named = Command::new(&path);
        let output = named.arg0(name).arg("--nope").env_clear().output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let usage = text(&output.stderr);
        assert!(usage.starts_with(&format!("usage: {name} ")), "{usage}");
    }
    let was = |path: &Path| (fs::metadata(path).unwrap().ino(), sha256(path));
    let before = was(&path);

    // Each of these builds the changed agent, and stops midway in its export,
    // once the file has 2 or 4 MiB: the first is killed by `SIGXFSZ`, and the
    // second gets an error from its write.
    let changed = "ENV ADDED later\n";
    fs::write(scratch.root.join("notes/Agentfile"), agentfile(changed)).unwrap();
    for (trap, killed) in [("", true), ("trap '' XFSZ; ", false)] {
        let build = exporting(&scratch, "notes", exe);
        let args: Vec<_> = build.get_args().collect();
        // The limit is for `ap` alone, after `timeout` and its arguments.
        let (guard, ap) = args.split_at(3);
        let script = format!("ulimit -c 0; ulimit -f 4096; {trap}exec \"$@\"");
        let output = Command::new("timeout")
            .args(guard)
            .args(["sh", "-c", &script, "sh"])
            .args(ap)
            .current_dir(scratch.root.join("out"))
            .env_clear()
            .env("HOME", &scratch.home)
            .output()
            .unwrap();
        match killed {
            // `timeout` ends as its command did, or says how in its status.
            true => assert!(
                output.status.signal() == Some(libc::SIGXFSZ)
                    || output.status.code() == Some(128 + libc::SIGXFSZ),
                "{output:?}"
            ),
            false => assert_eq!(output.status.code(), Some(1), "{output:?}"),
        }
        assert_eq!(was(&path), before);
        // The killed one left its unfinished file, and the other none.
        let mut beside = files(&dir, Path::new(""));
        beside.retain(|beside| *beside != path);
        let [left] = &beside[..] else {
            panic!("{beside:?}")
        };
        let name = left.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".notes.run."), "{name}");
        let agents = Agents::new(scratch.home.join(".local/share/ap"));
        let built = agents.get("notes").unwrap().unwrap();
        let added = |declared: &store::Declared| declared.arguments == ["ADDED later"];
        assert!(built.declared.iter().any(added), "{:?}", built.declared);
    }

    let second = export(&scratch, "notes", changed, exe);
    assert_ne!(first, second);
    assert_ne!(was(&path), before);
}
