//! What the tests of `ap lint` and `ap check` share: a home, an agent's
//! directory, and the text that a rule reads.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use super::{repo, stderr};

/// The most bytes of a file that `ap lint` reads.
pub const MAX_FILE: usize = 1 << 20;

/// A test's own directory: a home, an empty directory that is the `PATH`,
/// and the agent's directory, `agent`.
pub struct Scratch {
    pub root: PathBuf,
}

impl Scratch {
    pub fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(env!("CARGO_CRATE_NAME"))
            .join(name);
        let _ = fs::remove_dir_all(&root);
        for dir in ["home", "bin", "agent"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Scratch {
            root: root.canonicalize().unwrap(),
        }
    }

    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    pub fn agent(&self) -> PathBuf {
        self.root.join("agent")
    }

    /// Writes each file in `files`, by its path in the agent's directory.
    pub fn write(&self, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = self.agent().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }

    /// `ap` with `args`, in `dir`, with only `HOME` and a `PATH` that holds
    /// nothing in its environment, and nothing on its standard input.
    pub fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ap"));
        command
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", self.root.join("bin"))
            .stdin(Stdio::null());
        command
    }

    pub fn ap_in(&self, dir: &Path, args: &[&str]) -> Output {
        self.command(dir, args).output().unwrap()
    }

    /// `ap` with `args`, in the agent's directory.
    pub fn ap(&self, args: &[&str]) -> Output {
        self.ap_in(&self.agent(), args)
    }

    /// Where the store keeps what you approved.
    pub fn approvals(&self) -> store::Approvals {
        store::Approvals::new(self.home().join(".local/share/ap"))
    }
}

/// The lines `output` printed on standard error.
pub fn lines(output: &Output) -> Vec<String> {
    stderr(output).lines().map(str::to_string).collect()
}

/// The lines `ap` printed on standard error, once it exited with `status`
/// and printed nothing on standard output.
pub fn printed(output: &Output, status: i32) -> Vec<String> {
    assert_eq!(output.status.code(), Some(status), "{}", stderr(output));
    assert!(output.stdout.is_empty(), "{output:?}");
    lines(output)
}

/// The name of a directory that holds an ESC and a right-to-left override,
/// and how a message shows it, with the space and the backslash as they are.
pub const HIDDEN: (&str, &str) = ("a \\\x1b[8m\u{202e}b", r"a \\u{1b}[8m\u{202e}b");

/// Checks that `ap` with `args` and the directory [`HIDDEN`] shows the
/// directory escaped in each error that stops it from reading the Agentfile
/// there. It returns the directory, with an Agentfile that has an error.
pub fn unreadable_in_hidden(scratch: &Scratch, args: &[&str]) -> PathBuf {
    let (name, shown) = HIDDEN;
    let args = [args, &[name]].concat();
    let failed = || printed(&scratch.ap_in(&scratch.root, &args), 1);
    let dir = scratch.root.join(name);
    assert_eq!(failed(), [format!("ap: {shown} isn't a directory")]);
    fs::create_dir(&dir).unwrap();
    assert_eq!(failed(), [format!("ap: no Agentfile in {shown}")]);
    fs::write(dir.join("Agentfile"), b"\xff").unwrap();
    assert_eq!(
        failed(),
        [format!("ap: {shown}/Agentfile isn't UTF-8 text")]
    );
    fs::write(dir.join("Agentfile"), "AGENT claude\nBOGUS x\n").unwrap();
    let errors = failed();
    let [error] = &errors[..] else {
        panic!("{errors:?}");
    };
    assert!(
        error.starts_with(&format!("{shown}/Agentfile:2: ")),
        "{error:?}"
    );
    dir
}

/// Checks that `ap` shows the directory [`HIDDEN`] in `root` escaped in each
/// error that stops it from reading an Agentfile that links to a file there.
/// `ap` runs one command in the directory that it is given, which holds the
/// link. It returns that directory, and the path of the file as errors show it.
pub fn unreadable_by_link(root: &Path, ap: impl Fn(&Path) -> Output) -> (PathBuf, String) {
    let (name, shown) = HIDDEN;
    let shown = format!("{}/{shown}", root.display());
    let (link, dir) = (root.join("linked"), root.join(name));
    let failed = || printed(&ap(&link), 1);
    fs::create_dir(&link).unwrap();
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("notes"), "AGENT claude\nOS minimal\n").unwrap();
    symlink(format!("../{name}/notes"), link.join("Agentfile")).unwrap();
    assert_eq!(
        failed(),
        [format!(
            "ap: Agentfile links to {shown}/notes, but {shown} has no Agentfile that leads there, so copy it instead"
        )]
    );
    symlink("notes", dir.join("Agentfile")).unwrap();
    fs::write(dir.join("Agentfile.lock"), "NOPE\n").unwrap();
    let errors = failed();
    let [error] = &errors[..] else {
        panic!("{errors:?}");
    };
    assert!(
        error.starts_with(&format!("{shown}/Agentfile.lock:1: ")),
        "{error:?}"
    );
    assert!(!error.contains(['\x1b', '\u{202e}']), "{error:?}");
    fs::write(dir.join("notes"), b"\xff").unwrap();
    assert_eq!(failed(), [format!("ap: {shown}/notes isn't UTF-8 text")]);
    (link, format!("{shown}/notes"))
}

/// `count` lines, each different, that start with `word`.
pub fn numbered(word: &str, count: usize) -> String {
    (1..=count).map(|n| format!("{word} {n}.\n")).collect()
}

/// A paragraph of `words` words on one line, none of them in a paragraph
/// with another `seed`.
pub fn paragraph(seed: &str, words: usize) -> String {
    let words: Vec<String> = (1..=words).map(|n| format!("{seed}{n}")).collect();
    words.join(" ")
}

/// A `SKILL.md` for the skill `name`, with `body` after its front matter,
/// which takes 4 lines.
pub fn skill_md(name: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: Does {name} things.\n---\n{body}")
}

/// `text`, filled out with `#` to `size` bytes.
pub fn padded(mut text: String, size: usize) -> String {
    text.push_str(&"#".repeat(size - text.len()));
    text
}

/// Every file under `dir`, by its path, with its bytes, and every directory,
/// with none.
pub fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(dir) = left.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            if kind.is_dir() {
                found.insert(path.clone(), None);
                left.push(path);
            } else if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                found.insert(path, Some(target.into_os_string().into_encoded_bytes()));
            } else {
                found.insert(path.clone(), Some(fs::read(&path).unwrap()));
            }
        }
    }
    found
}

/// Commits each of `versions` in turn to a new repository, each a list of
/// files by path, and keeps the repository in the download cache under the
/// home of `scratch` as `ap build` keeps a fetch of the first commit from
/// `url`, with your git credentials if `credentials`. It returns the
/// commits.
pub fn cached(
    scratch: &Scratch,
    url: &str,
    versions: &[&[(&str, &str)]],
    credentials: bool,
) -> Vec<String> {
    let work = scratch
        .root
        .join("work")
        .join(store::sha256(url.as_bytes()));
    fs::create_dir_all(&work).unwrap();
    repo::run(&work, &["init", "-q"]);
    let mut commits = Vec::new();
    for version in versions {
        for (path, text) in *version {
            let file = work.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        repo::run(&work, &["add", "."]);
        repo::run(&work, &["commit", "-q", "-m", "version"]);
        commits.push(repo::run(&work, &["rev-parse", "HEAD"]));
    }
    let mut name = commits[0].clone();
    if credentials {
        name = format!("{name}.{}", store::sha256(url.as_bytes()));
    }
    let cache = scratch.home().join(".cache/ap/git");
    fs::create_dir_all(&cache).unwrap();
    let work = work.to_str().unwrap();
    repo::run(
        &cache,
        &["clone", "-q", "--bare", "--no-local", work, &name],
    );
    commits
}
