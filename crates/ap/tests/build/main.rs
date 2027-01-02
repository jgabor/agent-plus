//! `ap build`, from SPEC.md's Build section: the agent's name, its layers and
//! the store, the errors it reports, and what it records. What a layer holds
//! is `ap::add`'s, and its tests check it.

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/modes.rs"]
mod modes;
#[path = "../common/outputs.rs"]
mod outputs;
#[path = "../common/terminal.rs"]
mod terminal;

mod antigravity_plugins;
mod command;
mod credentials;
mod errors;
mod export;
mod harness;
mod hooks;
mod hosts;
mod layers;
mod lockfile;
mod mcp;
mod model;
mod opencode_plugins;
mod permissions;
mod plugins;
mod remote_plugins;
mod repo;
mod seal;
mod secrets;
mod skills;
mod tools;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

use agentfile::Os;
use ap::fetch::Arch;
use ap::lock::Files;
use common::git_server::Access;
use store::{Agent, Agents, Declared, Layers};

/// A test's own directory, with a home directory and a project in it.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
}

impl Scratch {
    /// Makes the directory `name`, in place of any that an earlier run left.
    ///
    /// No two calls in a run may share a name, even one after the other. The
    /// file system that a boat.dev sandbox starts on breaks a directory made
    /// again while something still has the removed one open (#2633).
    fn new(name: &str) -> Scratch {
        static NAMES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
        let new = NAMES.lock().unwrap().insert(name.to_string());
        assert!(new, "the scratch directory {name} is used twice");
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("build")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        common::seed_os(&home.join(".local/share/ap"));
        let scratch = Scratch {
            root: root.canonicalize().unwrap(),
            home: home.canonicalize().unwrap(),
        };
        // A `git` that reads the test's own system configuration, and never
        // the host's, whose credential helper could keep what a test signs
        // in with. Apple's git reads Xcode's configuration, which names
        // `osxkeychain`, before it, so it starts by emptying the list of
        // credential helpers.
        let git = ["/usr/bin/git", "/bin/git"]
            .into_iter()
            .find(|git| Path::new(git).exists())
            .unwrap();
        let programs = scratch.root.join("bin");
        fs::create_dir_all(&programs).unwrap();
        fs::write(
            programs.join("git"),
            format!(
                "#!/bin/sh\nGIT_CONFIG_SYSTEM={} exec {git} \"$@\"\n",
                scratch.system_config().display()
            ),
        )
        .unwrap();
        fs::set_permissions(
            programs.join("git"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        fs::write(scratch.system_config(), "[credential]\n\thelper =\n").unwrap();
        scratch
    }

    /// The system git configuration that `git` reads in [`Scratch::ap`].
    fn system_config(&self) -> PathBuf {
        self.root.join("system.gitconfig")
    }

    /// `ap`, in `dir`, with only `HOME`, a `PATH` that finds the `git` of
    /// [`Scratch::new`], and `GIT_SSL_CAINFO` in its environment, so that git
    /// trusts the certificate of the tests' git server.
    fn ap_command(&self, dir: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .current_dir(dir)
            .env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("GIT_SSL_CAINFO", common::certificate(&self.root));
        command
    }

    /// Makes the directory `name` with an Agentfile and a lockfile of its
    /// own, in place of any it had, and returns its path.
    fn project(&self, name: &str, agentfile: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        let _ = fs::remove_file(dir.join("Agentfile.lock"));
        self.write_agentfile(&dir, agentfile);
        dir
    }

    /// Writes `agentfile` as the Agentfile in `dir`, and pins the harness it
    /// names, as [`common::pin_harness`] does, so that no build resolves it
    /// over the network. A lockfile that is already there keeps its other
    /// lines.
    fn write_agentfile(&self, dir: &Path, agentfile: &str) {
        let path = dir.join("Agentfile.lock");
        let earlier = fs::read_to_string(&path);
        fs::write(dir.join("Agentfile"), agentfile).unwrap();
        common::pin_harness(&self.home, dir);
        if let Ok(earlier) = earlier {
            let pinned = fs::read_to_string(&path).unwrap();
            let harness = common::locked_harness(&pinned);
            let others = earlier
                .lines()
                .filter(|line| !line.starts_with("LOCK ") && !line.starts_with("HARNESS "));
            let lock: String = (["LOCK 1", harness].into_iter().chain(others))
                .map(|line| format!("{line}\n"))
                .collect();
            fs::write(&path, lock).unwrap();
        }
    }

    /// Runs `ap` in `dir`, as [`Scratch::ap_command`] does. A build
    /// approves exactly the grants its Agentfile asks for, since approval
    /// has tests of its own.
    fn ap(&self, dir: &Path, args: &[&str]) -> Output {
        self.ap_with(dir, args, &[])
    }

    /// Runs `ap` as [`Scratch::ap`] does, with `env` too.
    fn ap_with(&self, dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
        self.ap_granting(dir, args, env, "")
    }

    /// Runs `ap` as [`Scratch::ap_with`] does, and a build approves the
    /// grants in the text form `also` too.
    fn ap_granting(&self, dir: &Path, args: &[&str], env: &[(&str, &Path)], also: &str) -> Output {
        self.command(dir, args, env, also).output().unwrap()
    }

    /// The command that [`Scratch::ap_granting`] runs.
    fn command(&self, dir: &Path, args: &[&str], env: &[(&str, &Path)], also: &str) -> Command {
        let mut args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        if args
            .first()
            .is_some_and(|command| command == "build" || command == "update")
            && let Some(file) = self.approval(dir, &args[1..], also)
        {
            args.push(format!("--approve={}", file.display()));
        }
        let mut command = self.ap_command(dir);
        command.args(args);
        for (name, value) in env {
            command.env(name, value);
        }
        command
    }

    /// Writes the grants that the Agentfile `ap build` would read asks for,
    /// and the grants in `also`, and returns the file, or `None` if they
    /// can't be read.
    fn approval(&self, dir: &Path, args: &[String], also: &str) -> Option<PathBuf> {
        let mut target = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg == "-t" {
                args.next()?;
            } else if !arg.starts_with('-') {
                target = Some(dir.join(arg));
            }
        }
        // A linked Agentfile builds from the directory of the file it links to.
        let agentfile = target
            .unwrap_or_else(|| dir.to_path_buf())
            .join("Agentfile")
            .canonicalize()
            .ok()?;
        let context = agentfile.parent()?;
        let source = fs::read_to_string(&agentfile).ok()?;
        let instructions = agentfile::parse(&source).ok()?;
        let grants = ap::approval::grants(&instructions, |text| {
            ap::paths::HostPath::resolve(text, context, &self.home)
        })
        .ok()?;
        let file = self.root.join("approved-grants");
        fs::write(&file, format!("{grants}{also}")).unwrap();
        Some(file)
    }

    /// Runs `ap build` in `dir`, and fails the test unless it exits 0.
    fn build(&self, dir: &Path, args: &[&str]) -> String {
        let mut all = vec!["build"];
        all.extend_from_slice(args);
        let output = self.ap(dir, &all);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stdout(&output)
    }

    fn store(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    fn agents(&self) -> Agents {
        Agents::new(self.store())
    }

    fn agent(&self, name: &str) -> Agent {
        self.agents().get(name).unwrap().expect("no agent")
    }

    /// The uncompressed image of an agent's last layer, the harness
    /// configuration.
    fn configuration(&self, name: &str) -> Vec<u8> {
        let agent = self.agent(name);
        let last = agent.layers.last().expect("no layers");
        Layers::new(self.store()).get(&last.digest).unwrap()
    }

    /// The download cache.
    fn cache(&self) -> PathBuf {
        self.home.join(".cache/ap")
    }

    /// Builds an agent whose harness the cache holds and that has no remote
    /// source, so the build fetches nothing. Fails the test unless it exits 0
    /// and prints nothing on stderr.
    fn build_offline(&self) {
        let dir = self.project("offline", SIMPLE);
        fs::write(dir.join("data"), "one").unwrap();
        let output = self.ap(&dir, &["build"]);
        assert_eq!(stderr(&output), "");
        assert_eq!(output.status.code(), Some(0));
    }

    /// The layer files in the store, by name.
    fn layer_files(&self) -> Vec<String> {
        match fs::read_dir(self.store().join("zstd-layers")) {
            Ok(entries) => {
                let mut names: Vec<String> = entries
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                names
            }
            Err(_) => Vec::new(),
        }
    }
}

/// The name of each entry of `dir` that starts with a dot, as one that isn't
/// finished does.
fn unfinished(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = (fs::read_dir(dir).into_iter().flatten())
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// What `ap build` said about each layer: `hit` or `built`, by label.
fn layer_lines(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter(|line| !line.starts_with("agent ") && !line.starts_with("host "))
        .map(|line| {
            let (status, label) = line.split_once(' ').unwrap();
            (status.to_string(), label.to_string())
        })
        .collect()
}

/// Whether `image` holds `text` as one run of bytes, which is how an
/// uncompressed EROFS image keeps a small file.
fn holds(image: &[u8], text: &str) -> bool {
    image
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

fn declared(name: &str, arguments: &[&str]) -> Declared {
    Declared {
        name: name.to_string(),
        arguments: arguments.iter().map(|a| a.to_string()).collect(),
    }
}

/// Every file and directory under `root`, with what a write would change.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, u64, i64, i64)> {
    let mut found = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        found.insert(
            path.clone(),
            (meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec()),
        );
        if meta.is_dir() {
            for entry in fs::read_dir(&path).unwrap() {
                stack.push(entry.unwrap().path());
            }
        }
    }
    found
}

/// Each OS tier's name, and the Agentfile line that asks for it. The last has
/// no `OS` line, and takes the default.
const TIERS: [(&str, &str); 4] = [
    ("minimal", "OS minimal"),
    ("standard", "OS standard"),
    ("desktop", "OS desktop"),
    ("default", "# no OS line"),
];

const SIMPLE: &str = "AGENT claude\nOS minimal\nADD ./data\n";

/// A git server for the repositories under `root`, for those `access` lets
/// fetch, whose certificate a scratch's `git` trusts.
fn git_server(root: &Path, access: Access) -> common::git_server::GitServer {
    common::git_server::GitServer::start(root, access, common::tls_config())
}

/// A repository that the tests' git server serves, and the work tree its
/// commits come from. Its first commit has a file, a script, a symlink, a
/// Git LFS pointer, and a submodule, and its second changes the file.
struct Remote {
    server: common::git_server::GitServer,
    work: PathBuf,
    bare: PathBuf,
    url: String,
    /// The commits, oldest first.
    commits: Vec<String>,
}

/// A Git LFS pointer, which `REPO` leaves as it is.
const POINTER: &str = "version https://git-lfs.github.com/spec/v1\n\
     oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
     size 12345\n";

/// Adds a file, a script, a symlink, a Git LFS pointer, and a submodule to
/// the index of the repository `work`.
fn fill_tools(work: &Path) {
    fs::create_dir_all(work.join("bin")).unwrap();
    fs::write(work.join("bin/run.sh"), "#!/bin/sh\necho run\n").unwrap();
    fs::set_permissions(
        work.join("bin/run.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    symlink("bin/run.sh", work.join("run")).unwrap();
    fs::write(work.join("big.bin"), POINTER).unwrap();
    fs::write(
        work.join(".gitattributes"),
        "big.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    fs::write(
        work.join(".gitmodules"),
        "[submodule \"vendor/lib\"]\n\tpath = vendor/lib\n\turl = https://localhost/lib\n",
    )
    .unwrap();
    common::repo::run(work, &["add", "."]);
    let gitlink = "160000,0123456789012345678901234567890123456789,vendor/lib";
    common::repo::run(work, &["update-index", "--add", "--cacheinfo", gitlink]);
}

impl Remote {
    fn new(scratch: &Scratch, name: &str) -> Remote {
        Remote::serve(scratch, name, Access::Public)
    }

    /// A remote whose server lets `access` fetch.
    fn serve(scratch: &Scratch, name: &str, access: Access) -> Remote {
        Remote::serve_at(scratch, &format!("{name}.git"), access, fill_tools)
    }

    /// A remote that its server serves at `path`, to those `access` lets
    /// fetch. Its first commit holds what `fill` adds to the index, and
    /// `README.md`, and its second changes `README.md`.
    fn serve_at(scratch: &Scratch, path: &str, access: Access, fill: impl FnOnce(&Path)) -> Remote {
        let served = scratch.root.join("served");
        let work = scratch.root.join("work").join(path);
        fs::create_dir_all(&work).unwrap();
        common::repo::run(&work, &["init", "-q"]);
        fill(&work);
        let first = common::repo::commit(&work, "README.md", "one\n", "one");
        let second = common::repo::commit(&work, "README.md", "two\n", "two");
        let bare = served.join(path);
        fs::create_dir_all(bare.parent().unwrap()).unwrap();
        let output = common::repo::git(&served)
            .args(["clone", "-q", "--bare"])
            .arg(&work)
            .arg(&bare)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        let server = git_server(&served, access);
        let url = server.url(path);
        Remote {
            server,
            work,
            bare,
            url,
            commits: vec![first, second],
        }
    }

    /// Commits a change to the remote's branch, and returns the commit.
    fn advance(&mut self, data: &str) -> String {
        common::repo::commit(&self.work, "README.md", data, data);
        self.push()
    }

    /// Pushes the work tree's branch to the remote, and returns its commit.
    fn push(&mut self) -> String {
        common::repo::run(
            &self.work,
            &["push", "-q", self.bare.to_str().unwrap(), "main"],
        );
        let commit = common::repo::run(&self.work, &["rev-parse", "HEAD"]);
        self.commits.push(commit.clone());
        commit
    }

    fn head(&self) -> &str {
        self.commits.last().unwrap()
    }
}

/// The image of the layer an agent's line put, by its label.
fn layer_image(scratch: &Scratch, name: &str, label: &str) -> Vec<u8> {
    let agent = scratch.agent(name);
    let layer = (agent.layers.iter())
        .find(|layer| layer.instruction == label)
        .unwrap_or_else(|| panic!("no layer {label} in {:?}", agent.layers));
    Layers::new(scratch.store()).get(&layer.digest).unwrap()
}

/// Writes the repository at `at` in `image` into a directory of the test's
/// own, and returns it.
fn unpacked(scratch: &Scratch, image: &[u8], at: &str) -> PathBuf {
    let dir = scratch
        .root
        .join("unpacked")
        .join(at.trim_start_matches('/'));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    common::erofs::unpack(image, at, &dir);
    dir
}

/// The lines of `Agentfile.lock` in `dir` that lock a source.
fn source_lines(dir: &Path) -> Vec<String> {
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    lock.lines()
        .filter(|line| line.starts_with("SOURCE "))
        .map(str::to_string)
        .collect()
}

/// Runs `ap build` in `dir` with no terminal and no `--approve`, so that it
/// can only use what you approved before.
fn build_unattended(scratch: &Scratch, dir: &Path) -> Output {
    scratch.ap_command(dir).arg("build").output().unwrap()
}

/// Rebuilds the agent in `dir` as [`build_unattended`] does, and fails the
/// test unless every layer is a hit.
#[track_caller]
fn all_hits(scratch: &Scratch, dir: &Path) {
    let output = build_unattended(scratch, dir);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).iter().all(|(status, _)| status == "hit"),
        "{out}"
    );
}

/// The paths in an image under `below`, with what each holds.
fn under(image: &[u8], below: &str) -> BTreeMap<String, common::erofs::Entry> {
    let (found, _) = common::erofs::read_image(image);
    found
        .into_iter()
        .filter_map(|(path, entry)| Some((path.strip_prefix(below)?.to_string(), entry)))
        .collect()
}

/// The file at `path` in the agent's harness configuration layer, if it
/// has one.
fn configured(scratch: &Scratch, name: &str, path: &str) -> Option<String> {
    let image = layer_image(scratch, name, "harness configuration");
    let (found, _) = common::erofs::read_image(&image);
    match found.get(path)? {
        common::erofs::Entry::File(_, data) => Some(String::from_utf8(data.clone()).unwrap()),
        entry => panic!("{path} is {entry:?}"),
    }
}
