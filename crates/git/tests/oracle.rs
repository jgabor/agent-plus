//! What `crates/git` reads, checked against the `git` on the host. Each test
//! builds a repository with `git`, and every object and ref in it must read
//! the same from the crate and from `git cat-file`, `git rev-parse`, and
//! `git for-each-ref`, whether the object is loose or packed. The index must
//! read as `git ls-files` lists it.
//!
//! Needs git 2.50.0 or later, the oldest these tests agree with. Git 2.49
//! still lists the refs in a `packed-refs` file whose header reads `# pack-refs
//! with:sorted`, which the crate refuses. The gate reads this line, and stops
//! before any check when the `git` on `PATH` is older.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use git::{ByPath, Content, Error, Id, Kind, Object, Reader, Refs, Repository, Target, TreeEntry};

mod plant;

use plant::reftable::{plant_reftable, reftable};
use plant::{
    delta_header, entry_header, holding, plant_pack, ref_delta, ref_record, symbolic_record, whole,
};

/// A new, empty directory that only the test that names it uses. Tests run
/// at once, so two that shared one would each see the other's objects.
fn scratch(name: &str) -> PathBuf {
    static NAMES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let new = NAMES.lock().unwrap().insert(name.to_string());
    assert!(new, "the scratch directory {name} is used twice");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("git")
        .join(name);
    if let Err(e) = fs::remove_dir_all(&dir)
        && e.kind() != ErrorKind::NotFound
    {
        panic!("{}: {e}", dir.display());
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// `git` in `root`, reading no configuration but the repository's own. It
/// packs nothing on its own, as it otherwise can in the background after a
/// commit.
fn git(root: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "maintenance.auto")
        .env("GIT_CONFIG_VALUE_0", "false");
    git
}

fn output(root: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = git(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

/// Runs `git`, and returns its stdout. It must succeed.
fn run(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = output(root, args, b"");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn text(root: &Path, args: &[&str]) -> String {
    String::from_utf8(run(root, args)).unwrap()
}

fn init(name: &str) -> PathBuf {
    let root = scratch(name);
    run(&root, &["init", "-q", "-b", "main"]);
    root
}

fn commit(root: &Path, file: &str, contents: &[u8]) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
    run(root, &["add", "-A"]);
    run(root, &["commit", "-q", "-m", file]);
}

fn id(hex: &str) -> Id {
    Id::from_hex(hex.trim()).unwrap_or_else(|| panic!("not an id: {hex:?}"))
}

/// The start of the object `id` must be the start of `object`, up to each of a
/// few lengths.
fn assert_starts_match(repo: &Repository, id: &Id, object: &Object) {
    let whole = object.data.len();
    for len in [0, 1, whole / 3, whole.saturating_sub(1), whole, whole + 1] {
        let start = repo.object_start(id, len).unwrap().unwrap();
        assert_eq!(start.kind, object.kind, "{id}");
        assert!(
            start.data == object.data[..len.min(whole)],
            "the first {len} bytes of {id}"
        );
    }
}

/// Every object in the repository, and in its alternates, must read as `git
/// cat-file` reads it, and so must its start.
fn assert_objects_match(root: &Path) -> usize {
    let repo = Repository::at(root.join(".git")).with_alternates();
    let list = text(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype)",
        ],
    );
    let mut count = 0;
    for line in list.lines() {
        let (hex, kind) = line.split_once(' ').unwrap();
        let object = repo
            .object(&id(hex))
            .unwrap()
            .unwrap_or_else(|| panic!("{hex} is missing"));
        assert_eq!(object.kind.to_string(), kind, "the type of {hex}");
        let found = repo.kind(&id(hex)).unwrap().map(|kind| kind.to_string());
        assert_eq!(found.as_deref(), Some(kind), "the type of {hex}");
        assert!(repo.contains(&id(hex)).unwrap(), "{hex}");
        assert_starts_match(&repo, &id(hex), &object);
        assert_eq!(
            object.data,
            run(root, &["cat-file", kind, hex]),
            "the contents of {hex}"
        );
        count += 1;
    }
    count
}

/// Every ref must read as `git for-each-ref` and `git rev-parse` read it.
fn assert_refs_match(root: &Path) {
    let repo = Repository::at(root.join(".git"));
    // Git lists every ref, and the crate those under `refs/`.
    let listed = text(root, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let expected: String = listed
        .split_inclusive('\n')
        .filter(|line| line.starts_with("refs/"))
        .collect();
    let mut actual = String::new();
    for (name, _) in repo.refs().unwrap() {
        let id = repo.resolve(&name).unwrap().unwrap();
        actual.push_str(&format!("{name} {id}\n"));
    }
    assert_eq!(actual, expected);
    for name in expected.lines().map(|l| l.split_once(' ').unwrap().0) {
        let hex = text(root, &["rev-parse", "--verify", name]);
        assert_eq!(repo.resolve(name).unwrap(), Some(id(&hex)), "{name}");
    }
    let head = text(root, &["rev-parse", "--verify", "HEAD"]);
    assert_eq!(repo.resolve("HEAD").unwrap(), Some(id(&head)), "HEAD");
}

/// A repository of loose objects of every kind: an empty, a binary, and a
/// large blob, trees, commits, and tags, one of them of another tag.
fn every_kind(name: &str) -> PathBuf {
    let root = init(name);
    commit(&root, "empty", b"");
    let binary: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
    commit(&root, "dir/binary", &binary);
    // Large enough that zlib writes it in many blocks.
    let large: Vec<u8> = (0..2_000_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    commit(&root, "dir/sub/large", &large);
    run(&root, &["tag", "-a", "-m", "annotated", "v1"]);
    run(
        &root,
        &["tag", "-a", "-m", "a tag of a tag", "v1-again", "v1"],
    );
    root
}

/// Each object in the repository, by name, type, and contents, as `git
/// cat-file` reads it.
fn listed_objects(root: &Path) -> Vec<(String, Kind, Vec<u8>)> {
    let list = text(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype)",
        ],
    );
    list.lines()
        .map(|line| {
            let (hex, kind) = line.split_once(' ').unwrap();
            let data = run(root, &["cat-file", kind, hex]);
            let kind = match kind {
                "commit" => Kind::Commit,
                "tree" => Kind::Tree,
                "blob" => Kind::Blob,
                "tag" => Kind::Tag,
                other => panic!("{other} isn't a type"),
            };
            (hex.to_string(), kind, data)
        })
        .collect()
}

#[test]
fn every_kind_of_loose_object_reads_as_git_reads_it() {
    let root = every_kind("kinds");
    let tree_count = text(&root, &["count-objects", "-v"]);
    assert!(tree_count.contains("in-pack: 0"), "{tree_count}");
    let count = assert_objects_match(&root);
    // 3 blobs, 6 trees, 3 commits, and 2 tags.
    assert_eq!(count, 14);
}

#[test]
fn an_object_written_with_a_compression_level_reads_the_same() {
    for level in ["0", "1", "9"] {
        let root = init(&format!("level-{level}"));
        run(&root, &["config", "core.compression", level]);
        commit(&root, "file", &b"some text that compresses\n".repeat(500));
        assert_objects_match(&root);
    }
}

#[test]
fn an_object_that_is_not_loose_is_missing() {
    let root = init("missing");
    commit(&root, "file", b"one\n");
    let repo = Repository::at(root.join(".git"));
    let absent = id("0123456789abcdef0123456789abcdef01234567");
    assert!(repo.loose_object(&absent).unwrap().is_none());
    assert!(repo.kind(&absent).unwrap().is_none());
    run(&root, &["gc", "-q", "--prune=now"]);
    let head = text(&root, &["rev-parse", "HEAD"]);
    assert!(repo.loose_object(&id(&head)).unwrap().is_none());
}

/// From #1928: a clone that borrows its objects has them in its alternate,
/// loose or packed, and its own beside them. A repository that isn't to follow
/// its alternates has only its own.
#[test]
fn a_clone_that_borrows_its_objects_has_them_as_git_does() {
    let source = init("borrowed-source");
    commit(&source, "packed", b"packed\n");
    run(&source, &["repack", "-adq"]);
    commit(&source, "loose", b"loose\n");
    for (n, borrow) in [&["--shared"][..], &["--no-local", "--reference=."]]
        .into_iter()
        .enumerate()
    {
        let clone = scratch(&format!("borrowed-{n}"));
        let at = clone.to_str().unwrap();
        run(&source, &[&["clone", "-q"], borrow, &[".", at]].concat());
        assert_all_packed(&clone);
        let borrowed = ["HEAD", "HEAD^{tree}", "HEAD:loose", "HEAD~:packed"];
        let borrowed = borrowed.map(|name| id(&text(&clone, &["rev-parse", name])));
        // 2 commits, 2 trees, and 2 blobs.
        assert_eq!(assert_objects_match(&clone), 6);

        commit(&clone, "own", b"own\n");

        assert_eq!(assert_objects_match(&clone), 9);
        assert_eq!(assert_commits_match(&clone), 3);
        let repo = Repository::at(clone.join(".git")).with_alternates();
        // Git writes no object that an alternate holds.
        let object = repo.object(&borrowed[2]).unwrap().unwrap();
        assert_eq!(repo.write(&object).unwrap(), borrowed[2]);
        let alone = Repository::at(clone.join(".git"));
        for id in borrowed {
            assert!(alone.object(&id).unwrap().is_none());
            assert!(alone.kind(&id).unwrap().is_none());
            assert!(!alone.contains(&id).unwrap());
        }
        assert_eq!(alone.commits().unwrap().len(), 1);
    }
}

/// Each way to name an alternate, and a name that git skips, finds the
/// objects that git finds.
#[test]
fn alternates_are_found_where_git_finds_them() {
    let root = init("alternates");
    let git_dir = root.join(".git");
    // An object of its own in each, by which it is known.
    let names = ["plain", "a b", "quo\"te", "line\nbreak", "\u{e9}", "#hash"];
    let stores = names.map(|name| {
        let store = root.join("stores").join(name);
        run(&root, &["init", "-q", "--bare", store.to_str().unwrap()]);
        let written = output(&store, &["hash-object", "-w", "--stdin"], name.as_bytes());
        (
            store.join("objects"),
            id(&String::from_utf8(written.stdout).unwrap()),
        )
    });
    fs::write(root.join("stores/file"), "").unwrap();
    std::os::unix::fs::symlink("plain/objects", root.join("stores/link")).unwrap();
    // The absolute path of the directory that holds them all.
    let all = root.join("stores").to_str().unwrap().to_owned();
    let cases = [
        "",
        "\n\n",
        "{all}/plain/objects",
        "{all}/plain/objects\n{all}/a b/objects\n",
        "{all}/plain/objects///\n",
        "{all}/plain/objects \n",
        "{all}/plain/objects\r\n",
        "{all}/link\n",
        "{all}/plain\n",
        "{all}/file\n{all}/plain/objects\n",
        "{all}/missing/objects\n\n{all}/plain/objects\n",
        "# {all}/plain/objects\n{all}/a b/objects\n",
        " # no comment\n{all}/a b/objects\n",
        "{all}/#hash/objects\n",
        "../../stores/plain/objects\n",
        "../../stores/#hash/objects\n",
        "../objects\n../../stores/plain/objects\n",
        "\"{all}/plain/objects\"\n{all}/a b/objects\n",
        "\"../../stores/a b/objects\"",
        "\"{all}/quo\\\"te/objects\"\n",
        "{all}/quo\"te/objects\n",
        "\"{all}/line\\nbreak/objects\"\n",
        "\"{all}/line\nbreak/objects\"\n",
        "\"{all}/line\\012break/objects\"\n",
        "{all}/line\nbreak/objects\n",
        "\"{all}/\\303\\251/objects\"\n",
        "{all}/\u{e9}/objects\n",
        // Quoted wrongly, so each is read as it stands.
        "\"{all}/plain/objects\n{all}/a b/objects\n",
        "\"{all}/plain\\q/objects\"\n{all}/a b/objects\n",
        "\"{all}/plain\\400/objects\"\n{all}/a b/objects\n",
        "\"{all}/plain\\08/objects\"\n{all}/a b/objects\n",
        "\"\\",
        // What follows a closing quote isn't part of its path.
        "\"{all}/plain/objects\"x{all}/a b/objects\n",
        "\"{all}/plain/objects\"x\n{all}/a b/objects\n",
    ];
    let mut found = 0;
    for case in cases {
        let listed = case.replace("{all}", &all);
        fs::write(git_dir.join("objects/info/alternates"), &listed).unwrap();
        found += assert_same_stores(&root, &stores, &listed);
    }
    assert_eq!(found, 31);

    // One that names the next, which ends where git stops following them.
    // Each names the first too, which is followed only once.
    let chain: Vec<_> = (0..8)
        .map(|n| {
            let store = root.join("chain").join(n.to_string());
            run(&root, &["init", "-q", "--bare", store.to_str().unwrap()]);
            let text = n.to_string();
            let written = output(&store, &["hash-object", "-w", "--stdin"], text.as_bytes());
            let next = format!("../../0/objects\n../../{}/objects\n", n + 1);
            fs::write(store.join("objects/info/alternates"), next).unwrap();
            let id = id(&String::from_utf8(written.stdout).unwrap());
            (store.join("objects"), id)
        })
        .collect();
    fs::write(
        git_dir.join("objects/info/alternates"),
        "../../chain/0/objects",
    )
    .unwrap();
    assert_eq!(assert_same_stores(&root, &chain, "a chain"), 6);
}

/// The repository must have the object of each of `stores` that git has.
/// Returns how many those are.
fn assert_same_stores(root: &Path, stores: &[(PathBuf, Id)], case: &str) -> usize {
    let repo = Repository::at(root.join(".git")).with_alternates();
    let mut count = 0;
    for (store, id) in stores {
        let theirs = output(root, &["cat-file", "-e", &id.to_string()], b"");
        let theirs = theirs.status.success();
        let ours = repo.contains(id).unwrap();
        assert_eq!(ours, theirs, "{} by {case:?}", store.display());
        count += usize::from(ours);
    }
    count
}

/// Writes a loose object from raw bytes, as `git` would name it.
fn plant(root: &Path, hex: &str, raw: &[u8]) {
    let path = root.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, miniz_oxide::deflate::compress_to_vec_zlib(raw, 6)).unwrap();
}

/// Both `git cat-file` and the crate must refuse the object.
fn assert_both_refuse(root: &Path, hex: &str) {
    let out = output(root, &["cat-file", "-p", hex], b"");
    assert!(!out.status.success(), "git read {hex}");
    let repo = Repository::at(root.join(".git"));
    match repo.loose_object(&id(hex)) {
        Err(Error::Corrupt(_)) => {}
        other => panic!("{hex}: {other:?}"),
    }
}

#[test]
fn a_loose_object_git_refuses_is_refused() {
    let root = init("corrupt");
    let cases: &[&[u8]] = &[
        b"blob\0four",
        b"blob x\0four",
        b"blob 4",
        b"kite 4\0four",
        b"blob 99999999999999999999999\0four",
        b"blob 04\0four",
    ];
    for (n, raw) in cases.iter().enumerate() {
        let hex = format!("{n:02}{}", "e".repeat(38));
        plant(&root, &hex, raw);
        assert_both_refuse(&root, &hex);
    }
    // Not zlib at all.
    let hex = "f".repeat(40);
    let path = root.join(".git/objects/ff").join(&hex[2..]);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"plain text").unwrap();
    assert_both_refuse(&root, &hex);
}

/// The name `git` gives a loose object whose uncompressed bytes are `raw`.
fn name_of(raw: &[u8]) -> String {
    let mut child = Command::new("sha1sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(raw).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout).unwrap()[..40].to_string()
}

#[test]
fn a_loose_object_whose_size_disagrees_with_its_header_is_refused() {
    // `git cat-file` reads these leniently, so `git fsck` is the oracle.
    // Each is named by its hash, so fsck can object only to its contents.
    for (n, raw) in [&b"blob 3\0four"[..], b"blob 5\0four"]
        .into_iter()
        .enumerate()
    {
        let root = init(&format!("size-{n}"));
        let hex = name_of(raw);
        plant(&root, &hex, raw);
        let out = output(&root, &["fsck", "--strict"], b"");
        assert!(!out.status.success(), "git fsck accepts {raw:?}");
        let repo = Repository::at(root.join(".git"));
        assert!(
            matches!(repo.loose_object(&id(&hex)), Err(Error::Corrupt(_))),
            "{raw:?}"
        );
    }
}

#[test]
fn a_planted_object_git_accepts_reads_as_git_reads_it() {
    let root = init("planted");
    let raw = b"blob 4\0four";
    let hex = name_of(raw);
    plant(&root, &hex, raw);
    run(&root, &["fsck", "--strict"]);
    let repo = Repository::at(root.join(".git"));
    let object = repo.loose_object(&id(&hex)).unwrap().unwrap();
    assert_eq!(object.kind, Kind::Blob);
    assert_eq!(object.data, run(&root, &["cat-file", "blob", &hex]));
}

#[test]
fn loose_and_packed_refs_read_as_git_reads_them() {
    let root = init("refs");
    commit(&root, "a", b"a\n");
    run(&root, &["branch", "packed-only"]);
    run(&root, &["branch", "nested/deeper/name"]);
    run(&root, &["tag", "light"]);
    run(&root, &["tag", "-a", "-m", "m", "heavy"]);
    run(&root, &["pack-refs", "--all"]);
    // A loose ref overrides the packed one with the same name.
    commit(&root, "b", b"b\n");
    run(&root, &["branch", "-f", "packed-only", "HEAD~1"]);
    run(&root, &["branch", "loose-only"]);
    run(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    run(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    run(
        &root,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    assert!(root.join(".git/packed-refs").exists());
    assert_refs_match(&root);

    let repo = Repository::at(root.join(".git"));
    assert_eq!(
        repo.find_ref("HEAD").unwrap(),
        Some(Target::Symbolic("refs/heads/main".into()))
    );
    assert_eq!(
        repo.find_ref("refs/heads/alias").unwrap(),
        Some(Target::Symbolic("refs/heads/main".into()))
    );
    assert_eq!(repo.find_ref("refs/heads/nothing").unwrap(), None);
    assert_eq!(repo.resolve("refs/heads/nothing").unwrap(), None);
}

#[test]
fn a_detached_head_reads_as_git_reads_it() {
    let root = init("detached");
    commit(&root, "a", b"a\n");
    commit(&root, "b", b"b\n");
    run(&root, &["checkout", "-q", "--detach", "HEAD~1"]);
    assert_refs_match(&root);
    let repo = Repository::at(root.join(".git"));
    assert!(matches!(
        repo.find_ref("HEAD").unwrap(),
        Some(Target::Object(_))
    ));
}

#[test]
fn a_repository_with_every_ref_packed_reads_as_git_reads_it() {
    let root = init("all-packed");
    commit(&root, "a", b"a\n");
    run(&root, &["tag", "-a", "-m", "m", "t"]);
    run(&root, &["branch", "other"]);
    run(&root, &["pack-refs", "--all"]);
    assert!(!root.join(".git/refs/heads/main").exists());
    assert_refs_match(&root);
}

#[test]
fn a_repository_with_no_commits_has_no_refs() {
    let root = init("empty");
    let repo = Repository::at(root.join(".git"));
    assert_eq!(repo.refs().unwrap(), Vec::new());
    assert_eq!(repo.resolve("HEAD").unwrap(), None);
    let out = output(&root, &["rev-parse", "--verify", "-q", "HEAD"], b"");
    assert!(!out.status.success());
}

#[test]
fn a_name_git_would_refuse_is_refused() {
    let root = init("refused-names");
    commit(&root, "a", b"a\n");
    let repo = Repository::at(root.join(".git"));
    for name in [
        "refs/heads/../../config",
        "refs/heads/./main",
        "refs/heads//main",
        "refs/heads/main/",
        "refs/heads/.hidden",
        "refs/heads/x.lock",
        "refs/heads/a..b",
        "refs/heads/a b",
        "refs/heads/a~b",
        "refs/heads/a@{b",
        "refs",
        "config",
        "/etc/passwd",
    ] {
        let out = output(&root, &["check-ref-format", name], b"");
        let git_refuses = !out.status.success() || !name.starts_with("refs/");
        assert!(git_refuses, "git accepts {name}");
        assert!(
            matches!(repo.find_ref(name), Err(Error::Corrupt(_))),
            "{name}"
        );
    }
    // A symbolic ref may not point outside `refs/` either.
    fs::write(root.join(".git/refs/heads/escape"), "ref: ../../config\n").unwrap();
    assert!(matches!(
        repo.resolve("refs/heads/escape"),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn a_cycle_of_symbolic_refs_is_refused() {
    let root = init("cycle");
    commit(&root, "a", b"a\n");
    fs::write(root.join(".git/refs/heads/one"), "ref: refs/heads/two\n").unwrap();
    fs::write(root.join(".git/refs/heads/two"), "ref: refs/heads/one\n").unwrap();
    let out = output(
        &root,
        &["rev-parse", "--verify", "-q", "refs/heads/one"],
        b"",
    );
    assert!(!out.status.success());
    let repo = Repository::at(root.join(".git"));
    assert!(matches!(
        repo.resolve("refs/heads/one"),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn a_loose_ref_reads_only_as_git_reads_it() {
    let root = init("loose-ref");
    commit(&root, "a", b"a\n");
    let head = text(&root, &["rev-parse", "HEAD"]);
    let head = head.trim();
    for (n, contents) in [
        head.as_bytes().to_vec(),
        format!("{head} trailing words\n").into_bytes(),
        format!("{head}x\n").into_bytes(),
        format!("{}\n", &head[..39]).into_bytes(),
        format!("{head}\x0c\n").into_bytes(),
        format!("{head}\r\n").into_bytes(),
        [head.as_bytes(), b" \xff\n"].concat(),
        b"ref:refs/heads/main".to_vec(),
        b"ref: refs/heads/main \n".to_vec(),
        b"ref: refs/heads/main\x0c\n".to_vec(),
        b"ref:\trefs/heads/main\r\n".to_vec(),
        b"not a ref\n".to_vec(),
        [head.as_bytes(), b"\0garbage\n"].concat(),
        b"ref: refs/heads/main\0garbage\n".to_vec(),
        b"ref: refs/heads/main\n\0".to_vec(),
        b"ref: refs/heads/main \0x".to_vec(),
        format!("{}\n", "0".repeat(40)).into_bytes(),
    ]
    .iter()
    .enumerate()
    {
        let name = format!("refs/heads/case{n}");
        fs::write(root.join(".git").join(&name), contents).unwrap();
        assert_resolves_as_git(&root, &name);
    }
}

/// `name` must resolve as `git rev-parse --verify` resolves it, and a name
/// git refuses must be refused.
fn assert_resolves_as_git(root: &Path, name: &str) {
    let out = output(root, &["rev-parse", "--verify", "-q", name], b"");
    let ours = Repository::at(root.join(".git")).resolve(name);
    if out.status.success() {
        let theirs = id(&String::from_utf8(out.stdout).unwrap());
        assert_eq!(ours.unwrap(), Some(theirs), "{name}");
    } else {
        assert!(matches!(ours, Err(Error::Corrupt(_))), "{name}: {ours:?}");
    }
}

#[test]
fn a_ref_below_a_ref_file_is_missing() {
    let root = init("below");
    commit(&root, "a", b"a\n");
    let out = output(
        &root,
        &["rev-parse", "--verify", "-q", "refs/heads/main/x"],
        b"",
    );
    assert!(!out.status.success());
    let repo = Repository::at(root.join(".git"));
    assert_eq!(repo.find_ref("refs/heads/main/x").unwrap(), None);
    fs::write(
        root.join(".git/refs/heads/alias"),
        "ref: refs/heads/main/x\n",
    )
    .unwrap();
    assert_eq!(repo.resolve("refs/heads/alias").unwrap(), None);
}

/// From #3992: a `HEAD` that names a branch with a name too long for the host,
/// so no file can hold it, names no commit yet.
#[test]
fn a_head_that_names_a_branch_too_long_for_the_host_has_no_commit() {
    let root = init("long-name");
    commit(&root, "a", b"a\n");
    let head = format!("ref: refs/heads/{}\n", "b".repeat(300));
    fs::write(root.join(".git/HEAD"), head).unwrap();
    let out = output(&root, &["rev-parse", "--verify", "-q", "HEAD"], b"");
    assert!(!out.status.success());
    let repo = Repository::at(root.join(".git"));
    assert_eq!(repo.resolve("HEAD").unwrap(), None);
}

/// From #3992: a ref whose file has a path too long to open in one call still
/// reads, and one beside it that isn't there is missing. Git can't open
/// either.
#[cfg(target_os = "linux")]
#[test]
fn a_ref_with_a_path_too_long_for_one_call_reads() {
    let root = init("long-path");
    commit(&root, "a", b"a\n");
    let main = fs::read(root.join(".git/refs/heads/main")).unwrap();
    // Each half opens in one call, so the lower one is made, with the ref in
    // it, before it moves into place.
    let half = |name: &str| vec![name.repeat(200); 11].join("/");
    let heads = root.join(".git/refs/heads");
    fs::create_dir_all(heads.join(half("a"))).unwrap();
    fs::create_dir_all(heads.join(half("b"))).unwrap();
    fs::write(heads.join(half("b")).join("held"), &main).unwrap();
    std::os::unix::fs::symlink("refs/heads/main", heads.join(half("b")).join("link")).unwrap();
    let first = "b".repeat(200);
    fs::rename(heads.join(&first), heads.join(half("a")).join(&first)).unwrap();
    let below = format!("refs/heads/{}/{}", half("a"), half("b"));

    let repo = Repository::at(root.join(".git"));
    let commit = Some(id(std::str::from_utf8(&main).unwrap()));
    for (name, expected) in [
        ("held".to_string(), commit),
        ("link".to_string(), commit),
        ("none".to_string(), None),
        ("held/none".to_string(), None),
        (format!("held/{}/{}", half("c"), half("c")), None),
        ("n".repeat(300), None),
        ("n".repeat(5000), None),
    ] {
        fs::write(root.join(".git/HEAD"), format!("ref: {below}/{name}\n")).unwrap();
        assert_eq!(repo.resolve("HEAD").unwrap(), expected, "{name}");
    }
}

#[test]
fn a_symlinked_ref_reads_as_git_reads_it() {
    let root = init("symlink");
    commit(&root, "a", b"a\n");
    run(
        &root,
        &[
            "-c",
            "core.preferSymlinkRefs=true",
            "symbolic-ref",
            "refs/heads/link",
            "refs/heads/main",
        ],
    );
    assert!(root.join(".git/refs/heads/link").is_symlink());
    let repo = Repository::at(root.join(".git"));
    assert_eq!(
        repo.find_ref("refs/heads/link").unwrap(),
        Some(Target::Symbolic("refs/heads/main".into()))
    );
    assert_resolves_as_git(&root, "refs/heads/link");
    // `git for-each-ref` lists no symlink.
    assert_refs_match(&root);
}

#[test]
fn a_symbolic_ref_keeps_whitespace_that_is_not_ascii() {
    let root = init("nbsp");
    commit(&root, "a", b"a\n");
    run(&root, &["branch", "utf"]);
    commit(&root, "b", b"b\n");
    run(&root, &["branch", "utf\u{a0}"]);
    fs::write(
        root.join(".git/refs/heads/alias"),
        "ref: refs/heads/utf\u{a0}\n",
    )
    .unwrap();
    assert_resolves_as_git(&root, "refs/heads/alias");
}

#[test]
fn a_chain_of_symbolic_refs_is_followed_as_far_as_git_follows_it() {
    for length in 1..=6 {
        let root = init(&format!("chain-{length}"));
        commit(&root, "a", b"a\n");
        let mut next = "refs/heads/main".to_string();
        for n in 0..length {
            let name = format!("refs/heads/link{n}");
            fs::write(root.join(".git").join(&name), format!("ref: {next}\n")).unwrap();
            next = name;
        }
        assert_resolves_as_git(&root, &next);
    }
}

#[test]
fn a_packed_refs_file_git_refuses_is_refused() {
    let root = init("bad-packed");
    commit(&root, "a", b"a\n");
    run(&root, &["pack-refs", "--all"]);
    let good = fs::read_to_string(root.join(".git/packed-refs")).unwrap();
    let hex = text(&root, &["rev-parse", "HEAD"]);
    let hex = hex.trim();
    for contents in [
        good.trim_end().to_string(),
        format!("^{hex}\n{good}"),
        format!("{good}^{hex}\n^{hex}\n"),
        format!("{good}{hex}refs/heads/x\n"),
        format!("# bogus header\n{hex} refs/heads/main\n"),
        format!("# pack-refs with:sorted\n{hex} refs/heads/main\n"),
        format!("{good}{hex} refs/heads/z@{{b\n"),
        format!("{good}{hex} refs/heads/z b\n"),
        format!("{good}{hex} refs\t/z\n"),
        format!("{good}{hex} refs/../z\n"),
        format!("{good}{hex} refs/heads/../z\n"),
        format!("{good}{hex} ZEBRA\n"),
        // One whitespace byte after the id, which may be a newline.
        format!("{good}{hex}\trefs/heads/z\n"),
        format!("{good}{hex}\nrefs/heads/z\n"),
        // Without `sorted`, git takes every line to be a whole record.
        format!("{hex}\nrefs/heads/z\n"),
        format!("{hex} refs/heads/main\n"),
        format!("{hex} refs/heads/main\n"),
    ] {
        fs::write(root.join(".git/packed-refs"), &contents).unwrap();
        // With a `sorted` header, `git rev-parse` reads only the lines it
        // needs. The crate reads the whole file, as `git for-each-ref` does.
        let out = output(&root, &["for-each-ref"], b"");
        let repo = Repository::at(root.join(".git"));
        if out.status.success() {
            assert_refs_match(&root);
        } else {
            assert!(matches!(repo.refs(), Err(Error::Corrupt(_))), "{contents}");
            let main = repo.resolve("refs/heads/main");
            assert!(matches!(main, Err(Error::Corrupt(_))), "{contents}");
        }
    }
}

#[test]
fn a_broken_loose_ref_is_left_out_as_git_leaves_it_out() {
    let root = init("broken");
    commit(&root, "a", b"a\n");
    run(&root, &["branch", "other"]);
    fs::write(root.join(".git/refs/heads/broken"), "not a ref\n").unwrap();
    assert_refs_match(&root);
    // A broken loose ref hides the packed one it would override.
    run(&root, &["tag", "packed"]);
    run(&root, &["pack-refs", "--all"]);
    fs::write(root.join(".git/refs/tags/packed"), "not a ref\n").unwrap();
    assert_refs_match(&root);
    // A symbolic ref to nothing, or in a cycle, is left out too.
    run(
        &root,
        &["symbolic-ref", "refs/tags/dangling", "refs/tags/missing"],
    );
    fs::write(root.join(".git/refs/heads/one"), "ref: refs/heads/two\n").unwrap();
    fs::write(root.join(".git/refs/heads/two"), "ref: refs/heads/one\n").unwrap();
    assert_refs_match(&root);
    // So is a ref to the null id, and a symbolic ref to it.
    let null = format!("{}\n", "0".repeat(40));
    fs::write(root.join(".git/refs/heads/null"), null).unwrap();
    run(
        &root,
        &["symbolic-ref", "refs/heads/to-null", "refs/heads/null"],
    );
    assert_refs_match(&root);
}

#[test]
fn stored_refs_name_what_leads_nowhere_and_refuse_a_broken_one() {
    let root = init("stored");
    commit(&root, "a", b"a\n");
    run(&root, &["tag", "packed"]);
    run(&root, &["pack-refs", "--all"]);
    for (name, target) in [("one", "two"), ("two", "one"), ("gone", "missing")] {
        let target = format!("ref: refs/heads/{target}\n");
        fs::write(root.join(".git/refs/heads").join(name), target).unwrap();
    }
    let repo = Repository::at(root.join(".git"));
    let head = Target::Object(id(&text(&root, &["rev-parse", "HEAD"])));
    let symbolic = |name: &str| Target::Symbolic(format!("refs/heads/{name}"));
    let expected = [
        ("refs/heads/gone", symbolic("missing")),
        ("refs/heads/main", head.clone()),
        ("refs/heads/one", symbolic("two")),
        ("refs/heads/two", symbolic("one")),
        ("refs/tags/packed", head),
    ];
    let expected = expected.map(|(name, target)| (name.to_string(), target));
    assert_eq!(repo.stored_refs().unwrap(), BTreeMap::from(expected));
    for broken in ["", "not a ref\n"] {
        fs::write(root.join(".git/refs/heads/broken"), broken).unwrap();
        assert!(matches!(repo.stored_refs(), Err(Error::Corrupt(_))));
    }
}

/// APFS refuses a file name that isn't UTF-8, so only Linux has such a
/// loose ref.
#[cfg(target_os = "linux")]
#[test]
fn a_ref_whose_name_is_not_utf8_leaves_the_others_readable() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let root = init("not-utf8");
    commit(&root, "a", b"a\n");
    let name = OsStr::from_bytes(b"refs/tags/x\xff");
    let status = git(&root)
        .arg("update-ref")
        .arg(name)
        .arg("HEAD")
        .status()
        .unwrap();
    assert!(status.success());
    let repo = Repository::at(root.join(".git"));
    let names = |repo: &Repository| -> Vec<String> {
        repo.refs()
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    assert_eq!(names(&repo), ["refs/heads/main"]);
    run(&root, &["pack-refs", "--all"]);
    assert_eq!(names(&repo), ["refs/heads/main"]);
    assert_resolves_as_git(&root, "refs/heads/main");
}

/// A repository whose history gives `git` much to delta: a file that grows
/// a line at a time, a binary file that changes in place, and tags.
fn history(name: &str) -> PathBuf {
    let root = init(name);
    let mut text = String::new();
    let mut binary: Vec<u8> = (0..20_000u32).map(|i| (i * 7 % 251) as u8).collect();
    for n in 0..60 {
        text.push_str(&format!("line {n} of a file that grows\n"));
        binary[n * 300] ^= 0xff;
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("dir/text"), &text).unwrap();
        fs::write(root.join("binary"), &binary).unwrap();
        run(&root, &["add", "-A"]);
        run(
            &root,
            &["commit", "-q", "-m", &format!("commit {n}\n\n{text}")],
        );
    }
    run(&root, &["tag", "-a", "-m", "annotated", "v1"]);
    root
}

/// The longest delta chain in the repository's packs.
fn longest_chain(root: &Path) -> usize {
    let mut longest = 0;
    for entry in fs::read_dir(root.join(".git/objects/pack")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "idx") {
            let listing = text(root, &["verify-pack", "-v", path.to_str().unwrap()]);
            for line in listing.lines() {
                if let Some(rest) = line.strip_prefix("chain length = ") {
                    longest = longest.max(rest.split(':').next().unwrap().parse().unwrap());
                }
            }
        }
    }
    longest
}

fn assert_all_packed(root: &Path) {
    let counts = text(root, &["count-objects", "-v"]);
    assert!(counts.starts_with("count: 0\n"), "{counts}");
}

/// The commits that the repository lists must be the ones `git cat-file`
/// lists. Returns how many there are.
fn assert_commits_match(root: &Path) -> usize {
    let format = "--batch-check=%(objectname) %(objecttype)";
    let list = text(root, &["cat-file", "--batch-all-objects", format]);
    let theirs: BTreeSet<Id> = (list.lines())
        .filter_map(|line| line.strip_suffix(" commit").map(id))
        .collect();
    let repo = Repository::at(root.join(".git")).with_alternates();
    let ours = repo.commits().unwrap();
    assert_eq!(ours, theirs);
    ours.len()
}

#[test]
fn every_commit_is_listed_as_git_lists_it() {
    let root = history("commits");
    // Commits with long messages that differ a little, which git deltas.
    assert_eq!(assert_commits_match(&root), 60);
    run(
        &root,
        &["commit-tree", "HEAD^{tree}", "-m", "no ref names it"],
    );
    assert_eq!(assert_commits_match(&root), 61);
    run(&root, &["repack", "-qadf", "--depth=50", "--window=50"]);
    assert_eq!(assert_commits_match(&root), 61);
    run(&root, &["repack", "-qadfk", "--depth=50", "--window=50"]);
    assert!(longest_chain(&root) > 5);
    commit(&root, "loose", b"loose");
    assert_eq!(assert_commits_match(&root), 62);
    run(&root, &["repack", "-qd"]);
    assert_eq!(assert_commits_match(&root), 62);

    let empty = init("no-commits");
    assert_eq!(assert_commits_match(&empty), 0);
    let missing = Repository::at(empty.join("nothing"));
    assert_eq!(missing.commits().unwrap(), BTreeSet::new());
}

#[test]
fn a_loose_object_that_can_t_be_read_fails_the_list_of_commits() {
    let root = init("bad-commits");
    commit(&root, "a", b"a");
    plant(&root, &"a".repeat(40), b"");
    let refused = Repository::at(root.join(".git")).commits();
    assert!(matches!(refused, Err(Error::Corrupt(_))), "{refused:?}");
}

/// A delta's base can be an entry that the index doesn't name. A pack can
/// hold far more of those than its index is long.
#[test]
fn a_pack_with_more_entries_than_its_index_names_fails_the_list_of_commits() {
    let offset_delta = |back: usize| {
        let mut entry = plant::entry_header(6, 0);
        entry.push(u8::try_from(back).unwrap());
        assert!(back < 0x80);
        entry.extend(miniz_oxide::deflate::compress_to_vec_zlib(b"", 6));
        entry
    };
    let ids = ["a", "b"].map(|digit| id(&digit.repeat(40)));
    let commit = plant::whole(1, b"commit");
    let unnamed = offset_delta(commit.len());
    let first = [commit.clone(), unnamed.clone()].concat();
    let root = init("unnamed-entries");
    let commits = |base: usize| {
        let entries = [(ids[0], first.clone()), (ids[1], offset_delta(base))];
        plant::plant_pack(&root, &entries);
        Repository::at(root.join(".git")).commits()
    };
    assert_eq!(commits(first.len()).unwrap(), BTreeSet::from(ids));
    let refused = commits(unnamed.len());
    assert!(matches!(refused, Err(Error::Corrupt(_))), "{refused:?}");
}

/// The entries of the repository's index must be the ones `git ls-files`
/// lists. Returns how many there are.
fn assert_index_matches(root: &Path) -> usize {
    let list = run(root, &["ls-files", "-s", "-z"]);
    let theirs: Vec<String> = (list.split(|&b| b == 0))
        .filter(|line| !line.is_empty())
        .map(|line| line.escape_ascii().to_string())
        .collect();
    let contents = fs::read(root.join(".git/index")).unwrap();
    let ours: Vec<String> = (git::index(&contents, usize::MAX).unwrap().iter())
        .map(|entry| {
            let line = format!("{:06o} {} {}\t", entry.mode, entry.id, entry.stage);
            let mut line = line.into_bytes();
            line.extend(&entry.path);
            line.escape_ascii().to_string()
        })
        .collect();
    assert_eq!(ours, theirs);
    // Cut anywhere, it is refused, or has the same entries.
    for end in 0..contents.len() {
        if let Ok(entries) = git::index(&contents[..end], usize::MAX) {
            assert_eq!(entries.len(), ours.len(), "{end}");
        }
    }
    ours.len()
}

#[test]
fn an_index_of_each_version_reads_as_git_reads_it() {
    let root = init("index");
    // Paths of each length, so that their padding is of each length too.
    for len in 1..=20 {
        fs::write(root.join("a".repeat(len)), "a").unwrap();
    }
    fs::create_dir_all(root.join("dir/deep")).unwrap();
    for name in ["dir/one", "dir/deep/two", "dir/deep/two.c", "\u{e9}", "z"] {
        fs::write(root.join(name), name).unwrap();
    }
    // One longer than the length in its flags can say.
    let long = vec!["d".repeat(250); 14].join("/");
    let blob = text(&root, &["hash-object", "-w", "z"]);
    let submodule = format!("160000,{},sub", "1".repeat(40));
    let link = format!("120000,{},{long}/link", blob.trim());
    let tool = format!("100755,{},tool", blob.trim());
    for info in [&submodule, &link, &tool] {
        run(&root, &["update-index", "--add", "--cacheinfo", info]);
    }
    run(&root, &["add", "a", "aa", "dir", "z", "\u{e9}"]);
    run(&root, &["add", &"a".repeat(3), &"a".repeat(20)]);
    for len in 4..20 {
        run(&root, &["add", &"a".repeat(len)]);
    }
    for version in ["2", "4", "3"] {
        run(&root, &["update-index", "--index-version", version]);
        assert_eq!(assert_index_matches(&root), 28);
        // Only version 3 or 4 can say these, in two more bytes of flags.
        fs::write(root.join("later"), "later").unwrap();
        run(&root, &["add", "-N", "later"]);
        run(&root, &["update-index", "--skip-worktree", "z"]);
        assert_eq!(assert_index_matches(&root), 29);
        run(&root, &["update-index", "--no-skip-worktree", "z"]);
        run(&root, &["rm", "-q", "--cached", "later"]);
    }
}

// A small index of version 4 can say far more than it holds.
// spec(REPO): | The agent's files that hold its refs, its index, and its files that say what git ignores, and then the paths in its index, with each path counted in full | 512 MiB for each of the two |
#[test]
fn an_index_whose_paths_are_longer_than_the_limit_is_refused() {
    let root = init("index-limit");
    let dir = "d".repeat(200);
    fs::create_dir(root.join(&dir)).unwrap();
    for n in 10..60 {
        fs::write(root.join(&dir).join(n.to_string()), "").unwrap();
    }
    run(&root, &["add", "."]);
    for version in ["2", "4"] {
        run(&root, &["update-index", "--index-version", version]);
        let contents = fs::read(root.join(".git/index")).unwrap();
        let all = 50 * (dir.len() + "/10".len());
        assert_eq!(contents.len() < all, version == "4");
        assert_eq!(git::index(&contents, all).unwrap().len(), 50);
        let refused = git::index(&contents, all - 1);
        assert!(matches!(refused, Err(Error::Corrupt(_))), "{version}");
    }
}

#[test]
fn an_index_with_a_conflict_reads_as_git_reads_it() {
    let root = init("index-conflict");
    commit(&root, "file", b"base\n");
    run(&root, &["checkout", "-q", "-b", "other"]);
    commit(&root, "file", b"other\n");
    run(&root, &["checkout", "-q", "main"]);
    commit(&root, "file", b"main\n");
    assert!(!output(&root, &["merge", "other"], b"").status.success());
    assert_eq!(assert_index_matches(&root), 3);
}

#[test]
fn an_index_that_keeps_entries_elsewhere_is_refused() {
    let root = init("index-split");
    commit(&root, "file", b"file\n");
    let index = |root: &Path| git::index(&fs::read(root.join(".git/index")).unwrap(), usize::MAX);
    assert_eq!(index(&root).unwrap().len(), 1);
    run(&root, &["update-index", "--split-index"]);
    assert!(matches!(index(&root), Err(Error::Corrupt(_))));
    run(&root, &["update-index", "--no-split-index"]);
    assert_eq!(index(&root).unwrap().len(), 1);

    commit(&root, "in/a", b"a\n");
    commit(&root, "out/b", b"b\n");
    run(
        &root,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "in"],
    );
    assert!(matches!(index(&root), Err(Error::Corrupt(_))));

    let contents = fs::read(root.join(".git/index")).unwrap();
    for (at, byte) in [(0, b'X'), (7, 1), (7, 5), (11, 0xff)] {
        let mut changed = contents.clone();
        changed[at] = byte;
        assert!(
            matches!(git::index(&changed, usize::MAX), Err(Error::Corrupt(_))),
            "{at}"
        );
    }
}

#[test]
fn every_object_in_a_pack_reads_as_git_reads_it() {
    // `gc --aggressive` searches more bases, and finds shorter chains. One
    // thread keeps each chain whole: with more, git splits the objects
    // between threads where the scheduler says, and a chain breaks there.
    for (name, args, deep) in [
        (
            "offset-deltas",
            &["-c", "pack.threads=1", "repack", "-adf"][..],
            20,
        ),
        (
            "ref-deltas",
            &[
                "-c",
                "pack.threads=1",
                "-c",
                "repack.useDeltaBaseOffset=false",
                "repack",
                "-adf",
            ],
            20,
        ),
        (
            "aggressive",
            &[
                "-c",
                "pack.threads=1",
                "gc",
                "-q",
                "--aggressive",
                "--prune=now",
            ],
            5,
        ),
    ] {
        let root = history(name);
        run(&root, args);
        assert_all_packed(&root);
        let chain = longest_chain(&root);
        assert!(chain >= deep, "{name}: the longest chain is {chain}");
        // 60 commits, 120 trees, 120 blobs, and a tag.
        assert_eq!(assert_objects_match(&root), 301, "{name}");
    }
}

#[test]
fn a_loose_and_a_packed_object_with_the_same_id_read_the_same() {
    let root = history("both");
    // Without `-d`, the loose objects stay beside the pack.
    run(&root, &["repack", "-a"]);
    let repo = Repository::at(root.join(".git"));
    let list = text(
        &root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    );
    for hex in list.lines() {
        let loose = repo.loose_object(&id(hex)).unwrap().unwrap();
        let packed = repo.packed_object(&id(hex)).unwrap().unwrap();
        assert_eq!(loose, packed, "{hex}");
    }
}

#[test]
fn an_object_in_no_pack_is_missing() {
    let root = history("no-pack");
    run(&root, &["repack", "-adf"]);
    let repo = Repository::at(root.join(".git"));
    let absent = id("0123456789abcdef0123456789abcdef01234567");
    assert!(repo.packed_object(&absent).unwrap().is_none());
    assert!(repo.object(&absent).unwrap().is_none());
    let empty = Repository::at(init("no-pack-at-all").join(".git"));
    assert!(empty.packed_object(&absent).unwrap().is_none());
}

/// The repository's only pack and its index.
fn only_pack(root: &Path) -> (PathBuf, PathBuf) {
    let mut found = Vec::new();
    for entry in fs::read_dir(root.join(".git/objects/pack")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "pack") {
            found.push(path);
        }
    }
    assert_eq!(found.len(), 1, "{found:?}");
    let pack = found.pop().unwrap();
    let idx = pack.with_extension("idx");
    // Git writes both read-only.
    for path in [&idx, &pack] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    (idx, pack)
}

#[test]
fn an_index_with_64_bit_offsets_reads_as_git_reads_it() {
    let root = history("large-offsets");
    run(&root, &["repack", "-adf"]);
    let (idx, pack) = only_pack(&root);
    let small = fs::metadata(&idx).unwrap().len();
    fs::remove_file(&idx).unwrap();
    // Every offset past 0x40 goes in the table of 64-bit offsets.
    run(
        &root,
        &[
            "index-pack",
            "--index-version=2,0x40",
            pack.to_str().unwrap(),
        ],
    );
    let large = fs::metadata(&idx).unwrap().len();
    assert_eq!(large - small, 8 * 300, "one 64-bit offset for all but one");
    assert_eq!(assert_objects_match(&root), 301);
}

/// Every object `git` lists, read from a fresh `Repository`.
fn read_all(root: &Path, ids: &[Id]) -> Vec<Result<Option<git::Object>, Error>> {
    let repo = Repository::at(root.join(".git"));
    ids.iter().map(|id| repo.packed_object(id)).collect()
}

fn listed_ids(root: &Path) -> Vec<Id> {
    let list = text(
        root,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    );
    list.lines().map(id).collect()
}

#[test]
fn a_truncated_pack_or_index_is_refused() {
    let root = init("truncated");
    commit(&root, "a", &b"some text\n".repeat(20));
    commit(&root, "a", &b"some text\n".repeat(21));
    run(&root, &["repack", "-adf"]);
    let ids = listed_ids(&root);
    let (idx, pack) = only_pack(&root);
    for path in [idx, pack] {
        let whole = fs::read(&path).unwrap();
        for len in 0..whole.len() {
            fs::write(&path, &whole[..len]).unwrap();
            for read in read_all(&root, &ids) {
                assert!(
                    matches!(read, Err(Error::Corrupt(_))),
                    "{path:?} cut to {len}: {read:?}"
                );
            }
        }
        fs::write(&path, &whole).unwrap();
    }
}

/// What `repo` says of the object named `id`, which a pack it found holds,
/// when it reads the object, and when it reads only its type.
fn refused(repo: &Repository, id: &Id) -> [String; 2] {
    let reads = [
        repo.packed_object(id).map(|_| ()),
        repo.kind(id).map(|_| ()),
    ];
    reads.map(|read| match read {
        Err(Error::Corrupt(why)) => why,
        other => panic!("{other:?}"),
    })
}

/// From #1845: a pack's file is open only while an object is read from it,
/// so git can pack its objects again, and remove it, once its index is
/// read. The object is then read from the new pack, but only the first
/// time, so that an agent can't keep the read going.
#[test]
fn an_object_git_packs_again_since_the_packs_were_found_still_reads() {
    let root = init("packed-again");
    commit(&root, "a", b"one\n");
    run(&root, &["repack", "-adf"]);
    let ids = listed_ids(&root);
    let (_, first) = only_pack(&root);
    let repo = Repository::at(root.join(".git"));
    let objects: Vec<_> = (ids.iter())
        .map(|id| repo.packed_object(id).unwrap().unwrap())
        .collect();
    let repack = |contents: &[u8]| {
        commit(&root, "a", contents);
        run(&root, &["repack", "-adf"]);
        only_pack(&root).1
    };
    let second = repack(b"two\n");
    assert!(second != first && !first.exists());
    for (id, object) in ids.iter().zip(&objects) {
        assert_eq!(repo.packed_object(id).unwrap().as_ref(), Some(object));
        assert_eq!(repo.kind(id).unwrap(), Some(object.kind));
    }
    repack(b"three\n");
    assert!(!second.exists());
    let why = format!("{} is gone", second.display());
    assert_eq!(refused(&repo, &ids[0]), [why.clone(), why]);
}

/// Git removes a pack's index first, so an object that isn't in the indexes
/// that are left can be in a new pack. One that is in none is missing, and
/// isn't refused because an index is gone.
#[test]
fn an_object_is_looked_for_again_once_an_index_is_gone() {
    let root = init("index-gone");
    commit(&root, "a", b"one\n");
    run(&root, &["repack", "-adf"]);
    let ids = listed_ids(&root);
    let absent = id(&"a".repeat(40));
    let found = || {
        let repo = Repository::at(root.join(".git"));
        assert!(!repo.contains(&absent).unwrap());
        repo
    };
    let repos = [found(), found(), found()];
    let (first, _) = only_pack(&root);
    commit(&root, "a", b"two\n");
    run(&root, &["repack", "-adf"]);
    assert!(!first.exists());
    for id in &ids {
        assert!(repos[0].contains(id).unwrap());
        assert!(repos[1].pack(&BTreeSet::from([*id]), u64::MAX).is_ok());
    }
    // Each name starts as one in the index that is gone does.
    for id in &ids {
        let mut absent = *id;
        absent.0[19] ^= 1;
        assert!(!repos[2].contains(&absent).unwrap());
        assert!(repos[2].packed_object(&absent).unwrap().is_none());
        assert!(repos[2].kind(&absent).unwrap().is_none());
    }
}

/// Waits until a change to the directory of the packs would show in its times,
/// which before Linux 6.13 are only as fine as the kernel's tick.
fn wait_to_change_packs(root: &Path) {
    let changed = |path: &Path| {
        let metadata = fs::metadata(path).unwrap();
        (metadata.ctime(), metadata.ctime_nsec())
    };
    let last = changed(&root.join(".git/objects/pack"));
    let probe = root.join(".git/probe");
    while {
        fs::write(&probe, "a").unwrap();
        changed(&probe) <= last
    } {}
}

/// From #2719: git can write a loose object to a pack, and remove its file,
/// once the packs are found. An object that was never there, which is looked
/// for first, doesn't use up the one time that they are found again.
#[test]
fn an_object_git_packs_since_the_packs_were_found_still_reads() {
    let root = init("packed-since");
    let absent = id(&"a".repeat(40));
    let pack = |contents: &[u8]| {
        commit(&root, "a", contents);
        let head = id(&text(&root, &["rev-parse", "HEAD"]));
        let loose = Repository::at(root.join(".git")).loose_object(&head);
        run(&root, &["repack", "-d"]);
        assert_all_packed(&root);
        (head, loose.unwrap().unwrap())
    };
    let (first, object) = pack(b"one\n");
    let found = || {
        let repo = Repository::at(root.join(".git"));
        assert_eq!(repo.object(&first).unwrap().as_ref(), Some(&object));
        assert!(repo.object(&absent).unwrap().is_none());
        assert!(!repo.contains(&absent).unwrap());
        repo
    };
    let repos = [found(), found(), found()];
    wait_to_change_packs(&root);
    let (second, object) = pack(b"two\n");
    assert_eq!(repos[0].object(&second).unwrap().as_ref(), Some(&object));
    assert_eq!(repos[1].kind(&second).unwrap(), Some(Kind::Commit));
    assert!(repos[2].contains(&second).unwrap());
    // They are found again only once, so an agent that keeps writing packs
    // can't keep the read going.
    let (third, _) = pack(b"three\n");
    for repo in &repos {
        assert!(repo.object(&absent).unwrap().is_none());
        assert!(repo.object(&third).unwrap().is_none());
        assert_eq!(repo.object(&second).unwrap().as_ref(), Some(&object));
    }
}

/// Reads by path, and has git pack everything again, in a pack of another
/// name, right after each of the first `races` lists of the packs.
struct Racing {
    root: PathBuf,
    races: usize,
    lists: AtomicUsize,
}

impl Reader for Racing {
    fn open(&self, path: &Path) -> io::Result<fs::File> {
        ByPath.open(path)
    }

    fn names(&self, path: &Path) -> io::Result<Vec<OsString>> {
        let names = ByPath.names(path);
        if self.lists.fetch_add(1, Ordering::Relaxed) < self.races {
            // There are more objects each time, so the contents are new.
            let objects = listed_ids(&self.root).len();
            commit(&self.root, "a", objects.to_string().as_bytes());
            run(&self.root, &["repack", "-adf"]);
        }
        names
    }

    fn link(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        ByPath.link(path)
    }
}

/// An agent can fill the directory of the packs with files that no limit
/// counts, so lookups that find nothing list it only once each time it
/// changes.
#[test]
fn packs_are_listed_again_only_once_they_change() {
    let root = init("listed-once");
    commit(&root, "a", b"one\n");
    run(&root, &["repack", "-d"]);
    let reader = Arc::new(Racing {
        root: root.clone(),
        races: 0,
        lists: AtomicUsize::new(0),
    });
    let repo = Repository::at(root.join(".git")).read_by(reader.clone());
    for lists in [1, 2] {
        for digit in ["a", "b", "c"] {
            assert!(repo.object(&id(&digit.repeat(40))).unwrap().is_none());
        }
        assert_eq!(reader.lists.load(Ordering::Relaxed), lists);
        wait_to_change_packs(&root);
        fs::write(root.join(".git/objects/pack/tmp"), "").unwrap();
    }
}

/// A pack can be gone between the list of the packs and the read of its
/// index. What it held is looked for once more, and never called missing.
#[test]
fn an_object_whose_pack_is_gone_once_it_is_listed_is_not_missing() {
    for (n, races) in [1, usize::MAX].into_iter().enumerate() {
        let root = init(&format!("listed-gone-{n}"));
        commit(&root, "a", b"one\n");
        run(&root, &["repack", "-adf"]);
        let packed = listed_ids(&root)[0];
        let absent = id(&"a".repeat(40));
        let repo = || {
            Repository::at(root.join(".git")).read_by(Arc::new(Racing {
                root: root.clone(),
                races,
                lists: AtomicUsize::new(0),
            }))
        };
        assert!(matches!(repo().commits(), Err(Error::Corrupt(_))));
        for id in [packed, absent] {
            let read = repo().contains(&id);
            match races {
                1 => assert_eq!(read.unwrap(), id == packed),
                _ => match read {
                    Err(Error::Corrupt(why)) => assert!(why.ends_with(".idx is gone"), "{why}"),
                    other => panic!("{other:?}"),
                },
            }
        }
    }
}

/// An index is open only while it is searched, so another can take its place.
/// It is read only while it is the one that was checked when it was found.
#[test]
fn an_index_that_changed_since_it_was_found_is_refused() {
    let root = init("index-changed");
    commit(&root, "a", b"one\n");
    run(&root, &["repack", "-adf"]);
    let ids = listed_ids(&root);
    let (idx, _) = only_pack(&root);
    let whole = fs::read(&idx).unwrap();
    let longer = [&whole[..], &[0; 8]].concat();
    let mut other = whole.clone();
    // The first byte of the pack's checksum.
    other[whole.len() - 40] ^= 1;
    for changed in [&whole[..whole.len() - 1], &longer, &other] {
        fs::write(&idx, &whole).unwrap();
        let repo = Repository::at(root.join(".git"));
        repo.packed_object(&ids[0]).unwrap().unwrap();
        fs::write(&idx, changed).unwrap();
        let why = format!("{} changed while it was read", idx.display());
        assert_eq!(refused(&repo, &ids[0]), [why.clone(), why]);
        // Nothing to look for in it, so it isn't opened.
        assert!(repo.pack(&BTreeSet::new(), u64::MAX).unwrap().is_some());
    }
}

/// A pack that is gone, with no other that holds its objects, or cut short
/// since its index was read, is refused.
#[test]
fn a_pack_lost_or_changed_since_its_index_was_read_is_refused() {
    let root = init("pack-lost");
    commit(&root, "a", b"one\n");
    run(&root, &["repack", "-adf"]);
    let ids = listed_ids(&root);
    let (_, pack) = only_pack(&root);
    let whole = fs::read(&pack).unwrap();
    let repo = Repository::at(root.join(".git"));
    repo.packed_object(&ids[0]).unwrap().unwrap();
    fs::write(&pack, &whole[..whole.len() - 1]).unwrap();
    let why = format!("{} doesn't match its index", pack.display());
    assert_eq!(refused(&repo, &ids[0]), [why.clone(), why]);
    fs::remove_file(&pack).unwrap();
    let why = format!("{} is gone", pack.display());
    assert_eq!(refused(&repo, &ids[0]), [why.clone(), why]);
}

#[test]
fn a_changed_byte_in_a_pack_or_index_reads_as_git_reads_it_or_is_refused() {
    let root = init("flipped");
    commit(&root, "a", &b"some text\n".repeat(20));
    commit(&root, "a", &b"some text\n".repeat(21));
    run(&root, &["repack", "-adf"]);
    let ids = listed_ids(&root);
    let good = read_all(&root, &ids);
    let (idx, pack) = only_pack(&root);
    for path in [idx, pack] {
        let whole = fs::read(&path).unwrap();
        for at in 0..whole.len() {
            let mut changed = whole.clone();
            changed[at] ^= 0x41;
            fs::write(&path, &changed).unwrap();
            for ((id, read), good) in ids.iter().zip(read_all(&root, &ids)).zip(&good) {
                match read {
                    Err(Error::Corrupt(_)) | Ok(None) => {}
                    Ok(Some(object)) if Some(&object) == good.as_ref().unwrap().as_ref() => {}
                    // Git reads what it can't tell was changed, and so must
                    // the crate.
                    Ok(Some(object)) => {
                        let hex = id.to_string();
                        let kind = object.kind.to_string();
                        assert_eq!(
                            object.data,
                            run(&root, &["cat-file", &kind, &hex]),
                            "{path:?} changed at {at}: {hex}"
                        );
                    }
                    Err(error) => panic!("{path:?} changed at {at}: {error}"),
                }
            }
        }
        fs::write(&path, &whole).unwrap();
    }
}

#[test]
fn a_planted_delta_reads_as_git_reads_it() {
    let base = id(&"a".repeat(40));
    let target = id(&"b".repeat(40));
    let small = b"hello world".to_vec();
    // One byte more than the largest copy.
    let large: Vec<u8> = (0..=0x10000u32).map(|i| (i % 251) as u8).collect();
    let cases: Vec<(&[u8], Vec<u8>)> = vec![
        // Copy all 11 bytes of the base, then insert 3.
        (
            &small,
            [delta_header(11, 14), vec![0x90, 11, 3], b"!!!".to_vec()].concat(),
        ),
        // A copy of size 0 means 0x10000.
        (
            &large,
            [delta_header(0x10001, 0x10000), vec![0x80]].concat(),
        ),
        // That is more than a small base holds.
        (&small, [delta_header(11, 12), vec![0x80, 1, b'x']].concat()),
        // A copy past the end of the base.
        (&small, [delta_header(11, 11), vec![0x91, 1, 11]].concat()),
        // An insert past the end of the delta.
        (&small, [delta_header(11, 3), vec![3, b'x']].concat()),
        // The reserved opcode.
        (&small, [delta_header(11, 1), vec![0, 1, b'x']].concat()),
        // The wrong size of base.
        (&small, [delta_header(10, 1), vec![1, b'x']].concat()),
        // The wrong size of a base that it copies from.
        (&small, [delta_header(12, 1), vec![0x90, 1]].concat()),
        // A result shorter or longer than the header says.
        (&small, [delta_header(11, 2), vec![1, b'x']].concat()),
        (&small, [delta_header(11, 1), vec![2, b'x', b'y']].concat()),
        // Sizes in far more bytes than they need.
        (
            &small,
            [
                &[0x80 | 11][..],
                &[0x80; 70],
                &[0, 0x81],
                &[0x80; 70],
                &[0, 1, b'x'],
            ]
            .concat(),
        ),
        // Shorter than any delta git takes.
        (&small, delta_header(0, 0)),
    ];
    for (n, (data, delta)) in cases.iter().enumerate() {
        let root = init(&format!("delta-{n}"));
        plant_pack(
            &root,
            &[(base, whole(3, data)), (target, ref_delta(&base, delta))],
        );
        let hex = target.to_string();
        let theirs = output(&root, &["cat-file", "blob", &hex], b"");
        let repo = Repository::at(root.join(".git"));
        match repo.object(&target) {
            Ok(Some(object)) => {
                assert_starts_match(&repo, &target, &object);
                assert!(theirs.status.success(), "{n}: git refuses {delta:?}");
                assert_eq!(object.kind, Kind::Blob, "{n}");
                assert_eq!(object.data, theirs.stdout, "{n}");
            }
            Err(Error::Corrupt(_)) => {
                assert!(!theirs.status.success(), "{n}: git reads {delta:?}");
            }
            other => panic!("{n}: {other:?}"),
        }
    }
}

/// The first `len` bytes of a delta come from anywhere in its base, in any
/// order, and more than once, so each length here needs other parts of both
/// bases.
#[test]
fn the_start_of_a_chain_of_deltas_is_the_start_of_what_git_reads() {
    let copy = |start: u32, len: u32| {
        let (start, len) = (start.to_le_bytes(), len.to_le_bytes());
        [&[0xff][..], &start, &len[..3]].concat()
    };
    let insert = |text: &[u8]| [&[text.len() as u8][..], text].concat();
    let base: Vec<u8> = (0..200_000u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let first = [
        delta_header(200_000, 90_113),
        copy(150_000, 10),
        insert(b"abc"),
        copy(100, 90_000),
        copy(149_990, 95),
        copy(5, 5),
    ]
    .concat();
    let second = [
        delta_header(90_113, 71_016),
        copy(90_000, 113),
        copy(8, 10),
        insert(b"in between"),
        copy(9, 3),
        copy(0, 70_000),
        copy(12, 880),
    ]
    .concat();
    let root = init("start");
    let ids = ["a", "b", "c"].map(|digit| id(&digit.repeat(40)));
    plant_pack(
        &root,
        &[
            (ids[0], whole(3, &base)),
            (ids[1], ref_delta(&ids[0], &first)),
            (ids[2], ref_delta(&ids[1], &second)),
        ],
    );
    let repo = Repository::at(root.join(".git"));
    for (id, step) in [(ids[1], 8_191), (ids[2], 1_021)] {
        let theirs = run(&root, &["cat-file", "blob", &id.to_string()]);
        for len in (0..200).chain((200..theirs.len() + step).step_by(step)) {
            let start = repo.object_start(&id, len).unwrap().unwrap();
            assert_eq!(start.kind, Kind::Blob);
            let expected = &theirs[..len.min(theirs.len())];
            assert!(start.data == expected, "the first {len} bytes of {id}");
        }
    }
}

/// The base that a delta names can be a delta itself, which must make as many
/// bytes as the other says its base has.
#[test]
fn a_start_from_a_delta_of_another_size_than_its_base_is_refused() {
    let ids = ["a", "b", "c"].map(|digit| id(&digit.repeat(40)));
    let copy = |base, result: u8| {
        let delta = [delta_header(base, usize::from(result)), vec![0x90, result]];
        delta.concat()
    };
    for (says, fits) in [(5, true), (4, false), (6, false)] {
        let root = init(&format!("sizes-{says}"));
        plant_pack(
            &root,
            &[
                (ids[0], whole(3, b"hello world")),
                (ids[1], ref_delta(&ids[0], &copy(11, 5))),
                (ids[2], ref_delta(&ids[1], &copy(says, 2))),
            ],
        );
        let start = Repository::at(root.join(".git")).object_start(&ids[2], 2);
        match fits {
            true => assert_eq!(start.unwrap().unwrap().data, b"he"),
            false => assert!(matches!(start, Err(Error::Corrupt(_))), "{start:?}"),
        }
    }
}

/// What the start of an object needs must be there. What is past it isn't
/// read, so nothing says that it is wrong.
#[test]
fn a_start_that_a_planted_delta_doesn_t_make_is_refused() {
    let base = id(&"a".repeat(40));
    let target = id(&"b".repeat(40));
    let cases: [(&[u8], &[u8], usize); 7] = [
        // A copy that ends past the base, or an insert past the delta.
        (&delta_header(11, 12), &[1, b'x', 0x90, 12], 1),
        (&delta_header(11, 4), &[1, b'x', 3, b'x'], 1),
        // The reserved opcode, and nothing where an opcode has to be.
        (&delta_header(11, 2), &[1, b'x', 0, 1, b'x'], 1),
        (&delta_header(11, 2), &[1, b'x'], 1),
        // A copy with no length after its opcode.
        (&delta_header(11, 2), &[1, b'x', 0x90], 1),
        // Another size of base than the one it copies from.
        (&delta_header(12, 2), &[1, b'x', 0x90, 1], 1),
        (&delta_header(10, 2), &[1, b'x', 0x90, 1], 1),
    ];
    for (n, (header, rest, fits)) in cases.iter().enumerate() {
        let root = init(&format!("bad-start-{n}"));
        let delta = [*header, *rest].concat();
        plant_pack(
            &root,
            &[
                (base, whole(3, b"hello world")),
                (target, ref_delta(&base, &delta)),
            ],
        );
        let repo = Repository::at(root.join(".git"));
        let start = repo.object_start(&target, *fits).unwrap().unwrap();
        assert_eq!(start.data, b"x", "{n}");
        let past = repo.object_start(&target, fits + 1);
        assert!(matches!(past, Err(Error::Corrupt(_))), "{n}: {past:?}");
    }
}

#[test]
fn a_planted_entry_git_refuses_is_refused() {
    let one = id(&"a".repeat(40));
    let two = id(&"b".repeat(40));
    let delta = [delta_header(1, 1), vec![1, b'x']].concat();
    let cases: Vec<Vec<(Id, Vec<u8>)>> = vec![
        // Types 0 and 5 name no object.
        vec![(one, whole(0, b"x"))],
        vec![(one, whole(5, b"x"))],
        // A size larger than the data.
        vec![(
            one,
            [entry_header(3, 2), whole(3, b"x")[1..].to_vec()].concat(),
        )],
        // A size in more bytes than git reads: 4 bits, and 8 groups of 7.
        vec![(
            one,
            [
                vec![0xb1],
                vec![0x80; 8],
                vec![0],
                whole(3, b"x")[1..].to_vec(),
            ]
            .concat(),
        )],
        // A base in no pack.
        vec![(one, ref_delta(&two, &delta))],
        // Two deltas, each the other's base.
        vec![
            (one, ref_delta(&two, &delta)),
            (two, ref_delta(&one, &delta)),
        ],
        // An offset delta whose base is before the pack.
        vec![(one, [entry_header(6, delta.len()), vec![0x7f]].concat())],
    ];
    for (n, entries) in cases.iter().enumerate() {
        let root = init(&format!("entry-{n}"));
        plant_pack(&root, entries);
        let repo = Repository::at(root.join(".git"));
        for ours in [repo.object(&one), repo.object_start(&one, 2)] {
            assert!(matches!(ours, Err(Error::Corrupt(_))), "{n}: {ours:?}");
        }
        // A cycle of deltas is left to the crate alone.
        if n != 5 {
            let theirs = output(&root, &["cat-file", "-p", &one.to_string()], b"");
            assert!(!theirs.status.success(), "{n}: git reads it");
        }
    }
}

#[test]
fn an_index_with_more_64_bit_offsets_than_objects_is_refused() {
    let one = id(&"a".repeat(40));
    let two = id(&"b".repeat(40));
    // Git takes at most one 64-bit offset fewer than there are objects.
    for (n, entries, reads) in [
        (0, vec![(one, whole(3, b"x"))], false),
        (1, vec![(one, whole(3, b"x")), (two, whole(3, b"y"))], true),
    ] {
        let root = init(&format!("extra-offset-{n}"));
        plant_pack(&root, &entries);
        let idx = root.join(".git/objects/pack/pack-planted.idx");
        let mut bytes = fs::read(&idx).unwrap();
        let trailer = bytes.len() - 40;
        bytes.splice(trailer..trailer, [0; 8]);
        fs::write(&idx, bytes).unwrap();
        let theirs = output(&root, &["cat-file", "blob", &one.to_string()], b"");
        assert_eq!(theirs.status.success(), reads, "{n}: git");
        let ours = Repository::at(root.join(".git")).object(&one);
        match ours {
            Ok(Some(object)) if reads => assert_eq!(object.data, theirs.stdout),
            Err(Error::Corrupt(_)) if !reads => {}
            other => panic!("{n}: {other:?}"),
        }
    }
}

#[test]
fn every_kind_of_object_is_named_as_git_hash_object_names_it() {
    let root = every_kind("names");
    let objects = listed_objects(&root);
    // 3 blobs, 6 trees, 3 commits, and 2 tags.
    assert_eq!(objects.len(), 14);
    let empty = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    assert!(objects.iter().any(|(hex, ..)| hex == empty));
    assert!(objects.iter().any(|(_, _, data)| data.len() == 2_000_000));
    for (hex, kind, data) in objects {
        let kind_name = kind.to_string();
        let args = ["hash-object", "-t", &kind_name, "--stdin"];
        let out = output(&root, &args, &data);
        assert!(out.status.success(), "git hash-object {hex}");
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), hex);
        let object = git::Object { kind, data };
        assert_eq!(object.id().to_string(), hex, "the name of a {kind_name}");
    }
}

/// A higher level takes far longer on some contents. The header of a zlib
/// stream says how hard its writer tried.
#[test]
fn a_written_object_is_compressed_at_the_level_git_writes_it() {
    let data = b"some text that compresses\n".repeat(500);
    let theirs = init("level-theirs");
    let hex = output(&theirs, &["hash-object", "-w", "--stdin"], &data).stdout;
    let hex = String::from_utf8(hex).unwrap().trim().to_owned();
    let ours = init("level-ours");
    let object = git::Object {
        kind: Kind::Blob,
        data,
    };
    let written = Repository::at(ours.join(".git")).write(&object).unwrap();
    assert_eq!(written.to_string(), hex);
    let header = |root: &Path| {
        let path = root.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
        fs::read(path).unwrap()[..2].to_vec()
    };
    assert_eq!(header(&ours), header(&theirs));
}

#[test]
fn every_written_object_reads_as_git_reads_it_and_passes_fsck() {
    let source = every_kind("source");
    let root = init("written");
    let repo = Repository::at(root.join(".git"));
    let objects = listed_objects(&source);
    for (hex, kind, data) in &objects {
        let object = git::Object {
            kind: *kind,
            data: data.clone(),
        };
        assert_eq!(repo.write(&object).unwrap().to_string(), *hex);
    }
    for (hex, kind, _) in &objects {
        assert_eq!(
            text(&root, &["cat-file", "-t", hex]).trim(),
            kind.to_string(),
            "the type of {hex}"
        );
        assert_eq!(
            run(&root, &["cat-file", "-p", hex]),
            run(&source, &["cat-file", "-p", hex]),
            "the contents of {hex}"
        );
    }
    // Every file is an object, so no temporary file was left behind.
    let mut files = 0;
    for dir in fs::read_dir(root.join(".git/objects")).unwrap() {
        let dir = dir.unwrap();
        let name = dir.file_name().into_string().unwrap();
        if name == "info" || name == "pack" {
            continue;
        }
        for file in fs::read_dir(dir.path()).unwrap() {
            let file = file.unwrap().file_name().into_string().unwrap();
            let hex = format!("{name}{file}");
            assert!(objects.iter().any(|(h, ..)| *h == hex), "{hex}");
            files += 1;
        }
    }
    assert_eq!(files, objects.len());
    // Point refs at the commit and the tags, so fsck walks every object.
    for name in ["refs/heads/main", "refs/tags/v1", "refs/tags/v1-again"] {
        let hex = text(&source, &["rev-parse", name]);
        run(&root, &["update-ref", name, hex.trim()]);
    }
    let out = output(&root, &["fsck", "--strict", "--full", "--no-dangling"], b"");
    assert!(
        out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
        "git fsck: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn writing_an_object_that_exists_leaves_its_file_as_it_was() {
    use std::os::unix::fs::MetadataExt;
    let root = init("exists");
    // Git compresses at level 0 here, and the crate wouldn't.
    run(&root, &["config", "core.compression", "0"]);
    let data = b"some text that compresses\n".repeat(50);
    commit(&root, "file", &data);
    let hex = text(&root, &["rev-parse", "HEAD:file"]);
    let hex = hex.trim();
    let path = root.join(".git/objects").join(&hex[..2]).join(&hex[2..]);
    let before = fs::metadata(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let repo = Repository::at(root.join(".git"));
    let object = git::Object {
        kind: Kind::Blob,
        data,
    };
    assert_eq!(repo.write(&object).unwrap().to_string(), hex);
    let after = fs::metadata(&path).unwrap();
    assert!(fs::read(&path).unwrap() == bytes, "the file changed");
    assert_eq!(after.ino(), before.ino());
    assert_eq!(after.mtime_nsec(), before.mtime_nsec());
    for file in fs::read_dir(path.parent().unwrap()).unwrap() {
        let name = file.unwrap().file_name().into_string().unwrap();
        assert!(
            name.len() == 38 && Id::from_hex(&format!("00{name}")).is_some(),
            "{name}"
        );
    }
}

#[test]
fn writing_an_object_that_is_packed_writes_no_loose_object() {
    let root = init("packed-exists");
    commit(&root, "file", b"packed\n");
    run(&root, &["gc", "-q", "--prune=now"]);
    let hex = text(&root, &["rev-parse", "HEAD:file"]);
    let object = git::Object {
        kind: Kind::Blob,
        data: b"packed\n".to_vec(),
    };
    let repo = Repository::at(root.join(".git"));
    assert_eq!(repo.write(&object).unwrap().to_string(), hex.trim());
    assert!(repo.loose_object(&object.id()).unwrap().is_none());
}

/// Every commit's tree and parents, every tree's entries, and every tag's
/// object must read as `git` reads them, and the repository must have each
/// object, loose or packed, and no other.
fn assert_links_match(root: &Path) {
    let repo = Repository::at(root.join(".git"));
    for (hex, kind, _) in listed_objects(root) {
        let object = repo.object(&id(&hex)).unwrap().unwrap();
        assert!(repo.contains(&id(&hex)).unwrap(), "{hex}");
        assert_eq!(
            repo.kind(&id(&hex)).unwrap(),
            Some(kind),
            "the type of {hex}"
        );
        match kind {
            Kind::Commit => {
                let commit = object.commit().unwrap();
                let tree = text(root, &["rev-parse", &format!("{hex}^{{tree}}")]);
                assert_eq!(commit.tree, id(&tree), "the tree of {hex}");
                let parents = text(root, &["rev-list", "--parents", "-n1", &hex]);
                let parents: Vec<Id> = parents.split_whitespace().skip(1).map(id).collect();
                assert_eq!(commit.parents, parents, "the parents of {hex}");
            }
            Kind::Tree => {
                let mut listed = String::new();
                for entry in object.entries().unwrap() {
                    let kind = match entry.mode {
                        0o40000 => "tree",
                        0o160000 => "commit",
                        _ => "blob",
                    };
                    listed.push_str(&format!("{:06o} {kind} {}\t", entry.mode, entry.id));
                    listed.push_str(std::str::from_utf8(&entry.name).unwrap());
                    listed.push('\n');
                }
                assert_eq!(listed, text(root, &["ls-tree", "--full-tree", &hex]));
            }
            Kind::Tag | Kind::Blob => {
                assert!(object.commit().is_err());
                assert!(object.entries().is_err());
            }
        }
    }
    let absent = id("0123456789abcdef0123456789abcdef01234567");
    assert!(!repo.contains(&absent).unwrap());
}

#[test]
fn commits_and_trees_link_as_git_reads_them() {
    let root = every_kind("links");
    // A merge, an executable, a symlink, and a submodule's commit.
    run(&root, &["checkout", "-q", "-b", "side", "HEAD~1"]);
    commit(&root, "side", b"side\n");
    run(&root, &["checkout", "-q", "main"]);
    run(&root, &["merge", "-q", "--no-edit", "side"]);
    fs::write(root.join("run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("run.sh", root.join("link")).unwrap();
    let head = text(&root, &["rev-parse", "HEAD"]);
    run(
        &root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},vendor", head.trim()),
        ],
    );
    run(&root, &["add", "run.sh", "link"]);
    run(&root, &["commit", "-q", "-m", "kinds"]);
    assert_links_match(&root);
    run(&root, &["gc", "-q", "--prune=now"]);
    assert_all_packed(&root);
    assert_links_match(&root);
}

/// A tree the crate makes, from entries in any order, is the one `git
/// mktree` makes, a commit of it is the one `git commit-tree` makes, and
/// `git fsck --strict` accepts both.
#[test]
fn trees_and_commits_made_are_the_ones_git_makes() {
    let root = init("made");
    let repo = Repository::at(root.join(".git"));
    let blob = |data: &[u8]| {
        let object = Object {
            kind: Kind::Blob,
            data: data.to_vec(),
        };
        repo.write(&object).unwrap()
    };
    let (file, script, link) = (blob(b"a\n"), blob(b"#!/bin/sh\n"), blob(b"a"));
    let inner = Object::tree(vec![TreeEntry {
        mode: 0o100644,
        name: b"x".to_vec(),
        id: file,
    }]);
    let inner = repo.write(&inner).unwrap();
    // `a.b` sorts before the tree `a`, which sorts as `a/`, and `a-` before
    // both.
    let entries = [
        (0o40000, "a", inner),
        (0o100755, "run", script),
        (0o120000, "link", link),
        (0o100644, "a.b", file),
        (0o100644, "a-", file),
        (0o160000, "vendor", Id([0x11; 20])),
    ];
    let listing: String = (entries.iter())
        .map(|(mode, name, id)| {
            let kind = match *mode {
                0o40000 => "tree",
                0o160000 => "commit",
                _ => "blob",
            };
            format!("{mode:06o} {kind} {id}\t{name}\n")
        })
        .collect();
    let tree = Object::tree(
        (entries.iter())
            .map(|&(mode, name, id)| TreeEntry {
                mode,
                name: name.as_bytes().to_vec(),
                id,
            })
            .collect(),
    );
    let made = output(&root, &["mktree", "--missing"], listing.as_bytes());
    assert!(made.status.success());
    assert_eq!(tree.id(), id(&String::from_utf8(made.stdout).unwrap()));
    // `vendor` names a commit that isn't there, which only a submodule's
    // commit may.
    let tree = Object::tree(
        tree.entries()
            .unwrap()
            .into_iter()
            .filter(|e| e.name != b"vendor")
            .collect(),
    );
    let tree = repo.write(&tree).unwrap();
    let parent = text(&root, &["commit-tree", "-m", "first", &tree.to_string()]);
    let parent = id(&parent);
    let identity = "Agent+ <ap@localhost>";
    let commit = Object::new_commit(tree, &[parent], identity, 1_790_000_000, "Made\n");
    let written = repo.write(&commit).unwrap();
    let expected = git(&root)
        .args(["commit-tree", "-p", &parent.to_string(), "-m", "Made"])
        .arg(tree.to_string())
        .env("GIT_AUTHOR_NAME", "Agent+")
        .env("GIT_AUTHOR_EMAIL", "ap@localhost")
        .env("GIT_AUTHOR_DATE", "@1790000000 +0000")
        .env("GIT_COMMITTER_NAME", "Agent+")
        .env("GIT_COMMITTER_EMAIL", "ap@localhost")
        .env("GIT_COMMITTER_DATE", "@1790000000 +0000")
        .output()
        .unwrap();
    assert_eq!(written, id(&String::from_utf8(expected.stdout).unwrap()));
    let root_commit = Object::new_commit(tree, &[], identity, 0, "Root\n");
    let root_commit = repo.write(&root_commit).unwrap();
    run(
        &root,
        &["update-ref", "refs/heads/made", &written.to_string()],
    );
    run(
        &root,
        &["update-ref", "refs/heads/root", &root_commit.to_string()],
    );
    assert_eq!(
        text(&root, &["log", "-1", "--format=%an <%ae> %at %s", "root"]),
        "Agent+ <ap@localhost> 0 Root\n"
    );
    run(&root, &["fsck", "--strict", "--no-dangling"]);
}

/// A repository that keeps its refs in reftable, with one commit.
fn init_reftable(name: &str) -> PathBuf {
    let root = scratch(name);
    run(
        &root,
        &["init", "-q", "-b", "main", "--ref-format=reftable"],
    );
    commit(&root, "a", b"a\n");
    root
}

/// Runs `git` as [`run`] does, but it merges no tables on its own.
fn run_stacking(root: &Path, args: &[&str]) {
    let mut git = git(root);
    git.env("GIT_TEST_REFTABLE_AUTOCOMPACTION", "false");
    assert!(git.args(args).status().unwrap().success(), "git {args:?}");
}

/// The tables of the repository at `root`, oldest first.
fn reftables(root: &Path) -> Vec<PathBuf> {
    let dir = root.join(".git/reftable");
    let list = fs::read_to_string(dir.join("tables.list")).unwrap();
    list.lines().map(|name| dir.join(name)).collect()
}

#[test]
fn refs_in_reftable_read_as_git_reads_them() {
    let root = init_reftable("reftable");
    assert_refs_match(&root);
    run(&root, &["tag", "light"]);
    run(&root, &["tag", "-a", "-m", "m", "heavy"]);
    run(&root, &["branch", "nested/deeper/name"]);
    run(&root, &["branch", "gone"]);
    run(&root, &["pack-refs", "--all"]);
    assert_eq!(reftables(&root).len(), 1);
    assert_refs_match(&root);

    // A later table changes a ref, deletes one, and adds others.
    commit(&root, "b", b"b\n");
    run_stacking(&root, &["branch", "-q", "-D", "gone"]);
    for (name, target) in [
        ("refs/remotes/origin/HEAD", "refs/heads/main"),
        ("refs/heads/alias", "refs/tags/heavy"),
        ("refs/heads/dangling", "refs/heads/nothing"),
    ] {
        run_stacking(&root, &["symbolic-ref", name, target]);
    }
    assert!(reftables(&root).len() > 3);
    assert_refs_match(&root);
    let repo = Repository::at(root.join(".git"));
    for (name, target) in [
        ("HEAD", Some("refs/heads/main")),
        ("refs/heads/alias", Some("refs/tags/heavy")),
        ("refs/heads/gone", None),
        ("refs/heads/ma", None),
        ("refs/heads/main2", None),
    ] {
        let target = target.map(|target| Target::Symbolic(target.into()));
        assert_eq!(repo.find_ref(name).unwrap(), target, "{name}");
    }
    assert!(matches!(
        repo.find_ref("refs/heads/.invalid"),
        Err(Error::Corrupt(_))
    ));

    run(&root, &["checkout", "-q", "--detach", "HEAD~1"]);
    assert_refs_match(&root);
    assert!(matches!(
        repo.find_ref("HEAD").unwrap(),
        Some(Target::Object(_))
    ));
}

#[test]
fn a_reftable_with_no_commits_has_no_refs() {
    let root = scratch("reftable-empty");
    run(&root, &["init", "-q", "--ref-format=reftable"]);
    let repo = Repository::at(root.join(".git"));
    assert_eq!(repo.refs().unwrap(), Vec::new());
    assert_eq!(repo.resolve("HEAD").unwrap(), None);
    assert!(matches!(
        repo.find_ref("HEAD").unwrap(),
        Some(Target::Symbolic(_))
    ));
}

/// Enough refs that a table has many blocks, an index, and reflogs.
#[test]
fn a_reftable_of_many_blocks_reads_as_git_reads_it() {
    for block in ["512", "4096", "65536"] {
        let root = init_reftable(&format!("reftable-blocks-{block}"));
        run(&root, &["config", "reftable.blockSize", block]);
        run(&root, &["config", "core.logAllRefUpdates", "always"]);
        let head = text(&root, &["rev-parse", "HEAD"]);
        run(&root, &["tag", "-a", "-m", "m", "heavy"]);
        let tag = text(&root, &["rev-parse", "heavy"]);
        let mut updates = String::new();
        for n in 0..2000 {
            let (kind, id) = match n % 5 {
                0 => ("tags", &tag),
                _ => ("heads", &head),
            };
            updates.push_str(&format!("update refs/{kind}/topic-{n} {id}"));
        }
        let out = output(&root, &["update-ref", "--stdin"], updates.as_bytes());
        assert!(out.status.success(), "{out:?}");
        assert_listed(&root);
        run(&root, &["pack-refs", "--all"]);
        assert_eq!(reftables(&root).len(), 1);
        assert_listed(&root);
    }
}

/// Refs must be listed as `git for-each-ref` lists them. Unlike
/// [`assert_refs_match`], this starts git once, however many there are.
fn assert_listed(root: &Path) {
    let repo = Repository::at(root.join(".git"));
    let expected = text(root, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let mut actual = String::new();
    for (name, target) in repo.refs().unwrap() {
        let Target::Object(id) = target else {
            panic!("{name} is symbolic");
        };
        actual.push_str(&format!("{name} {id}\n"));
    }
    assert!(actual == expected, "{}", root.display());
    assert!(actual.lines().count() > 2000);
    let (last, id) = expected
        .trim_end()
        .rsplit_once('\n')
        .unwrap()
        .1
        .split_once(' ')
        .unwrap();
    assert_eq!(repo.resolve(last).unwrap(), Some(self::id(id)));
}

#[test]
fn refs_migrated_to_and_from_reftable_read_as_git_reads_them() {
    let root = init("migrated");
    commit(&root, "a", b"a\n");
    run(&root, &["tag", "t"]);
    run(&root, &["pack-refs", "--all"]);
    run(&root, &["branch", "loose"]);
    for format in ["reftable", "files"] {
        run(
            &root,
            &["refs", "migrate", &format!("--ref-format={format}")],
        );
        assert_eq!(root.join(".git/reftable").exists(), format == "reftable");
        assert_refs_match(&root);
    }
}

#[test]
fn a_reftable_git_wouldn_t_write_is_refused() {
    let root = init_reftable("reftable-bad");
    run(&root, &["pack-refs", "--all"]);
    let table = reftables(&root).remove(0);
    let good = fs::read(&table).unwrap();
    let repo = Repository::at(root.join(".git"));
    let main = repo.resolve("refs/heads/main").unwrap();
    assert!(main.is_some());
    let refused = |why: &str| {
        let found = repo.resolve("refs/heads/main");
        assert!(matches!(found, Err(Error::Corrupt(_))), "{why}: {found:?}");
        assert!(matches!(repo.refs(), Err(Error::Corrupt(_))), "{why}");
        let out = output(&root, &["rev-parse", "--verify", "-q", "HEAD"], b"");
        assert!(!out.status.success(), "git reads {why}");
    };
    fs::set_permissions(&table, fs::Permissions::from_mode(0o644)).unwrap();
    // The magic, the version, a size the footer doesn't repeat, the type of
    // the first block, and its length.
    for (at, byte) in [(0, b'r'), (4, 3), (6, 0x20), (24, b'x'), (25, 0xff)] {
        let mut bad = good.clone();
        bad[at] = byte;
        fs::write(&table, bad).unwrap();
        refused(&format!("{byte:#x} at {at}"));
    }
    for len in [0, 23, 24, 91, good.len() - 1] {
        fs::write(&table, &good[..len]).unwrap();
        refused(&format!("{len} bytes"));
    }
    fs::remove_file(&table).unwrap();
    refused("a missing table");
    fs::write(&table, &good).unwrap();
    assert_eq!(repo.resolve("refs/heads/main").unwrap(), main);

    // Git reads these, but never writes them: a table outside the
    // directory, and a table twice.
    let list = root.join(".git/reftable/tables.list");
    let name = fs::read_to_string(&list).unwrap();
    for listed in [format!("../reftable/{name}"), format!("{name}{name}")] {
        fs::write(&list, &listed).unwrap();
        let found = repo.resolve("refs/heads/main");
        assert!(matches!(found, Err(Error::Corrupt(_))), "{listed}");
    }
    // With no list, git says there are no refs.
    fs::remove_file(&list).unwrap();
    let found = repo.resolve("refs/heads/main");
    assert!(matches!(found, Err(Error::Corrupt(_))), "{found:?}");
}

/// Git merges its tables into a new one and removes them after the list
/// was read, so the list is read again, but only while it changes.
#[test]
fn tables_git_replaces_while_they_are_read_are_read_again() {
    let root = init_reftable("reftable-replaced");
    run_stacking(&root, &["branch", "other"]);
    assert!(reftables(&root).len() > 1);
    let lists = Cell::new(0);
    let open = |path: &str| {
        let at = root.join(".git").join(path);
        let contents = fs::read(&at).ok();
        if path == "reftable/tables.list" {
            lists.set(lists.get() + 1);
            if lists.get() == 1 {
                run(&root, &["pack-refs", "--all"]);
            }
        }
        Ok(contents.map(Content::File))
    };
    let refs = Refs::open(&open, usize::MAX).unwrap();
    let head = id(&text(&root, &["rev-parse", "HEAD"]));
    assert_eq!(refs.resolve("HEAD").unwrap(), Some(head));
    assert_eq!(lists.get(), 2);

    // A list that stays the same is read twice, and one that never stops
    // changing a few times.
    for (changes, reads) in [(false, 2), (true, 5)] {
        lists.set(0);
        let open = |path: &str| {
            Ok(match path {
                "HEAD" => Some(Content::File(b"ref: refs/heads/.invalid\n".to_vec())),
                "reftable/tables.list" => {
                    lists.set(lists.get() + 1);
                    let n = if changes { lists.get() } else { 0 };
                    Some(Content::File(format!("{n}.ref\n").into_bytes()))
                }
                _ => None,
            })
        };
        let opened = Refs::open(&open, usize::MAX).map(|_| ());
        assert!(matches!(opened, Err(Error::Corrupt(_))), "{opened:?}");
        assert_eq!(lists.get(), reads);
    }
}

/// How the crate reads a planted reftable, next to how git does.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Verdict {
    /// Both read the same refs.
    Read,
    /// The crate refuses it, and git does too, or says nothing and lists
    /// only the refs before what it can't read.
    Refused,
    /// The crate refuses it, and git reads it, but never writes it.
    Stricter,
}

#[test]
fn a_planted_reftable_reads_as_git_reads_it() {
    use Verdict::{Read, Refused, Stricter};
    let root = init_reftable("reftable-planted");
    let a = id(&text(&root, &["rev-parse", "HEAD"])).0;
    let b = id(&text(&root, &["rev-parse", "HEAD^{tree}"])).0;
    let head = symbolic_record("HEAD", "refs/heads/m");
    let main = ref_record(0, "refs/heads/m", 1, &a);
    let two = [&main[..], &ref_record(11, "n", 2, &[a, b].concat())].concat();
    let later = ref_record(0, "refs/heads/z", 1, &b);
    let one = |records: Vec<u8>| vec![reftable(0, false, &[records])];
    let after = |record: Vec<u8>| one([&main[..], &record].concat());
    let with = |record: Vec<u8>| vec![one(two.clone()).remove(0), one(record).remove(0)];
    let gone = ref_record(0, "refs/heads/m", 0, &[]);
    let blocks = [head.clone(), two.clone(), later.clone()];
    // The same table, with `bytes` at `at`.
    let patched = |at: usize, bytes: &[u8]| {
        let mut table = one(two.clone()).remove(0);
        table[at..at + bytes.len()].copy_from_slice(bytes);
        vec![table]
    };
    let restarts = 24 + 4 + two.len() + 3;
    let cases = [
        ("no tables", vec![], Read),
        ("no blocks", vec![reftable(0, false, &[])], Read),
        (
            "blocks that aren't padded",
            vec![reftable(0, false, &blocks)],
            Read,
        ),
        ("padded blocks", vec![reftable(256, true, &blocks)], Read),
        (
            "blocks shorter than they say",
            vec![reftable(256, false, &blocks)],
            Read,
        ),
        (
            "a block longer than they say",
            vec![reftable(40, false, &blocks)],
            Refused,
        ),
        (
            "a ref changed",
            with(ref_record(0, "refs/heads/m", 1, &b)),
            Read,
        ),
        ("a ref deleted", with(gone.clone()), Read),
        (
            "a ref made again",
            [with(gone), one(main.clone())].concat(),
            Read,
        ),
        (
            "a symbolic ref",
            with(symbolic_record("refs/heads/s", "refs/heads/n")),
            Read,
        ),
        (
            "one to nothing",
            with(symbolic_record("refs/heads/s", "refs/heads/x")),
            Read,
        ),
        (
            "one to itself",
            with(symbolic_record("refs/heads/s", "refs/heads/s")),
            Read,
        ),
        (
            "one to a bad name",
            with(symbolic_record("refs/heads/s", "refs/../x")),
            Read,
        ),
        (
            "the null id",
            with(ref_record(0, "refs/heads/s", 1, &[0; 20])),
            Read,
        ),
        (
            "a name outside refs/",
            with(ref_record(0, "OTHER", 1, &a)),
            Read,
        ),
        (
            "a bad name",
            with(ref_record(0, "refs/heads/s t", 1, &a)),
            Read,
        ),
        (
            "a dangerous name",
            with(ref_record(0, "refs/../s", 1, &a)),
            Refused,
        ),
        (
            "one deleted",
            with(ref_record(0, "refs/../s", 0, &[])),
            Read,
        ),
        (
            "a type that isn't one",
            after(ref_record(11, "n", 4, &a)),
            Refused,
        ),
        (
            "a short id",
            after(ref_record(11, "n", 1, &a[..19])),
            Refused,
        ),
        (
            "a short peeled id",
            after(ref_record(11, "n", 2, &[a, b].concat()[..39])),
            Refused,
        ),
        (
            "a short target",
            after(ref_record(11, "n", 3, b"\x05refs")),
            Refused,
        ),
        ("a name past the block", after(vec![0, 0x7f, b'r']), Refused),
        ("a number past the block", after(vec![0x80]), Refused),
        (
            "a number too large",
            after([vec![0xff; 10], vec![0]].concat()),
            Refused,
        ),
        (
            "more shared than there is",
            after(ref_record(13, "n", 1, &a)),
            Refused,
        ),
        ("a block of nothing", one(Vec::new()), Refused),
        ("no name", one(ref_record(0, "", 1, &a)), Refused),
        (
            "shared with no name",
            one(ref_record(1, "x", 1, &a)),
            Refused,
        ),
        (
            "shared with the last block",
            vec![reftable(
                0,
                false,
                &[main.clone(), ref_record(11, "n", 1, &a)],
            )],
            Refused,
        ),
        (
            "too many restarts",
            patched(restarts, &[0xff, 0xff]),
            Refused,
        ),
        ("a length too short", patched(25, &[0, 0, 29]), Refused),
        (
            "a length too long",
            patched(25, &[0xff, 0xff, 0xff]),
            Refused,
        ),
        (
            "names out of order",
            after(ref_record(11, "a", 1, &b)),
            Stricter,
        ),
        ("a name twice", after(ref_record(12, "", 1, &b)), Stricter),
        (
            "a name with a NUL",
            after(ref_record(11, "n\0o", 1, &b)),
            Stricter,
        ),
    ];
    for (name, tables, verdict) in cases {
        plant_reftable(&root, &tables);
        let format = "--format=%(refname) %(objectname)";
        let theirs = output(&root, &["for-each-ref", format], b"");
        let repo = Repository::at(root.join(".git"));
        let ours = repo.refs().map(|refs| {
            let lines = refs.into_iter().map(|(name, _)| {
                let id = repo.resolve(&name).unwrap().unwrap();
                format!("{name} {id}\n")
            });
            lines.collect::<String>()
        });
        let listed = String::from_utf8(theirs.stdout).unwrap();
        let found = match ours {
            Ok(ours) => {
                assert!(theirs.status.success(), "{name}: git refuses it");
                assert_eq!(ours, listed, "{name}");
                Read
            }
            // The malformed ones hold at most one ref that can be read.
            Err(Error::Corrupt(_)) if listed.lines().count() > 1 => Stricter,
            Err(Error::Corrupt(_)) => Refused,
            Err(error) => panic!("{name}: {error}"),
        };
        assert_eq!(found, verdict, "{name}");
    }
}

/// The pack of the objects that `revs` reaches, which `root` has, in a new
/// bare repository beside `root`, whose `main` is `head`. `git index-pack`
/// must write the same index of it. The pack is the same whether or not the
/// repository holds the objects it read last.
fn assert_packs(root: &Path, name: &str, revs: &str) -> (PathBuf, BTreeSet<Id>) {
    let list = text(root, &["rev-list", "--objects", "--no-object-names", revs]);
    let ids: BTreeSet<Id> = list.lines().map(id).collect();
    let repo = holding(root.join(".git"));
    let packed = repo.pack(&ids, u64::MAX).unwrap().unwrap();
    let unheld = Repository::at(root.join(".git")).pack(&ids, u64::MAX);
    assert!(packed.pack == unheld.unwrap().unwrap().pack);

    let to = scratch(name);
    run(&to, &["init", "-q", "-b", "main"]);
    let packs = to.join(".git/objects/pack");
    let path = packs.join(format!("pack-{}.pack", packed.checksum));
    fs::write(&path, &packed.pack).unwrap();
    run(
        &to,
        &["index-pack", "-o", "theirs.idx", path.to_str().unwrap()],
    );
    assert!(packed.index == fs::read(to.join("theirs.idx")).unwrap());
    fs::write(path.with_extension("idx"), &packed.index).unwrap();
    let held = listed_ids(&to);
    assert_eq!(held.into_iter().collect::<BTreeSet<_>>(), ids);

    let most = packed.pack.len() as u64;
    assert!(repo.pack(&ids, most - 20).unwrap().is_some());
    assert!(repo.pack(&ids, most - 21).unwrap().is_none());
    (to, ids)
}

/// A pack holds the objects it is asked for and no other, whether they are
/// loose, packed, or deltas against one that stays behind, and keeps the
/// deltas it can. `git index-pack` and `git fsck` are the oracles.
#[test]
fn a_pack_of_part_of_a_repository_is_one_that_git_takes() {
    let root = history("packed-part");
    let (loose, all) = assert_packs(&root, "packed-loose", "HEAD");
    assert_eq!(longest_chain(&loose), 0);

    run(&root, &["repack", "-q", "-a", "-d", "-f", "--depth=20"]);
    assert_all_packed(&root);
    commit(&root, "loose", b"a loose file\n");
    let (packed, again) = assert_packs(&root, "packed-deltas", "HEAD");
    assert!(again.len() > all.len());
    assert!(longest_chain(&packed) > 1);
    // Git deltas the older of two versions against the newer, so the base of
    // some of these stays behind.
    let (older, part) = assert_packs(&root, "packed-older", "HEAD~20");
    assert!(part.len() < all.len());

    for (repo, rev) in [(&packed, "HEAD"), (&older, "HEAD~20")] {
        let head = text(&root, &["rev-parse", rev]);
        run(repo, &["update-ref", "refs/heads/main", head.trim()]);
        run(repo, &["fsck", "--strict", "--no-dangling"]);
        assert_objects_match(repo);
    }
}

/// An object that the repository doesn't have is an error, and so is one
/// that doesn't hold what its name says, loose or packed.
#[test]
fn a_pack_of_an_object_that_is_missing_or_not_what_it_says_is_refused() {
    let root = init("packed-wrong");
    let repo = || Repository::at(root.join(".git"));
    let pack = |id: Id| repo().pack(&BTreeSet::from([id]), u64::MAX).map(|_| ());
    let refused = |id: Id, why: &str| match pack(id) {
        Err(Error::Corrupt(message)) => assert!(message.contains(why), "{message}"),
        other => panic!("{other:?}"),
    };
    let [absent, loose, packed] = [[1; 20], [2; 20], [3; 20]].map(Id);
    refused(absent, "has no object");
    plant(&root, &loose.to_string(), b"blob 1\0a");
    refused(loose, "doesn't hold what its name says");
    plant_pack(&root, &[(packed, whole(3, b"a"))]);
    refused(packed, "doesn't hold what its name says");
}

/// The index of a tree is the one `git read-tree` writes, byte for byte.
#[test]
fn the_index_of_a_tree_is_the_one_git_writes() {
    let root = init("tree-index");
    let long = "n".repeat(200);
    for path in [
        "a",
        "a-",
        "a.b",
        "a0",
        "dir/one",
        "dir/two/three",
        "dir-x/y",
        "dir.d/z",
        "zz/a/b/c",
        // Git keeps the trees of these in the order of their lengths.
        "bbb/x",
        "cc/x",
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), path).unwrap();
    }
    // A path longer than the 12 bits an entry has for its length.
    let deep = [long.as_str(); 21].join("/");
    let blob = output(&root, &["hash-object", "-w", "--stdin"], b"deep\n").stdout;
    let blob = String::from_utf8(blob).unwrap();
    fs::set_permissions(root.join("a0"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("a", root.join("link")).unwrap();
    run(&root, &["add", "-A"]);
    for (mode, id, path) in [
        ("100644", blob.trim(), deep.as_str()),
        ("160000", &"1".repeat(40), "vendor/lib"),
    ] {
        let info = format!("{mode},{id},{path}");
        run(&root, &["update-index", "--add", "--cacheinfo", &info]);
    }
    let tree = text(&root, &["write-tree"]);
    let empty = output(&root, &["mktree"], b"").stdout;
    for tree in [tree, String::from_utf8(empty).unwrap()] {
        run(&root, &["read-tree", "--index-output=theirs", tree.trim()]);
        let ours = Repository::at(root.join(".git")).tree_index(&id(&tree));
        assert!(
            ours.unwrap() == fs::read(root.join("theirs")).unwrap(),
            "{tree}"
        );
    }
}

/// A tree with a name twice, or out of order, has no index.
#[test]
fn the_index_of_a_tree_out_of_order_is_refused() {
    let root = init("tree-disorder");
    let repo = Repository::at(root.join(".git"));
    let blob = Object {
        kind: Kind::Blob,
        data: Vec::new(),
    };
    let blob = repo.write(&blob).unwrap();
    for names in [["b", "a"], ["a", "a"]] {
        let mut data = Vec::new();
        for name in names {
            data.extend(format!("100644 {name}\0").bytes());
            data.extend(blob.0);
        }
        let kind = Kind::Tree;
        let tree = repo.write(&Object { kind, data }).unwrap();
        let index = repo.tree_index(&tree);
        assert!(matches!(index, Err(Error::Corrupt(_))), "{names:?}");
    }
}
