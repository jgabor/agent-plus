//! Host paths, from the host side of SPEC.md's Paths section: how a path from
//! an Agentfile resolves, when it counts as outside the build context, and
//! how it is opened after the check. The guest side is the `agentfile`
//! crate's, and its tests check it.

mod common;

use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use ap::paths::{HostPath, NewFile, directory_id, replace_in, symlinks_beneath};
use common::repo::limit_files;

/// A test's own directory, holding a build context and a home directory.
struct Scratch {
    root: PathBuf,
    context: PathBuf,
    home: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("paths")
            .join(name);
        let _ = store::remove_tree(&root);
        let context = root.join("context");
        let home = root.join("home");
        fs::create_dir_all(&context).unwrap();
        fs::create_dir_all(&home).unwrap();
        // Canonical, so tests can compare with what `resolve` returns.
        let root = root.canonicalize().unwrap();
        Scratch {
            context: root.join("context"),
            home: root.join("home"),
            root,
        }
    }

    fn resolve(&self, text: &str) -> std::io::Result<HostPath> {
        HostPath::resolve(text, &self.context, &self.home)
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn contents(host: &HostPath) -> String {
    let mut text = String::new();
    host.open().unwrap().read_to_string(&mut text).unwrap();
    text
}

// spec(Paths): A relative path resolves against the directory that contains the Agentfile.
#[test]
fn a_relative_path_resolves_against_the_build_context() {
    let s = Scratch::new("relative");
    write(&s.context.join("data/notes.txt"), "notes");
    let host = s.resolve("./data/notes.txt").unwrap();
    assert_eq!(host.path(), s.context.join("data/notes.txt"));
    assert!(!host.outside());
    assert_eq!(s.resolve("data/notes.txt").unwrap().path(), host.path());
    assert_eq!(s.resolve(".").unwrap().path(), s.context);
}

// spec(Paths): `~/` is your home directory on the host.
#[test]
fn a_tilde_path_resolves_under_home() {
    let s = Scratch::new("tilde");
    write(&s.home.join("notes/today.md"), "today");
    let host = s.resolve("~/notes/today.md").unwrap();
    assert_eq!(host.path(), s.home.join("notes/today.md"));
    assert!(host.outside(), "home is outside the build context");
    assert_eq!(contents(&host), "today");
}

// spec(Paths): Before any check, host paths are canonicalized: `.` and `..` are resolved and symlinks are followed, including a symlink you name directly.
#[test]
fn an_absolute_path_is_used_as_is() {
    let s = Scratch::new("absolute");
    let file = s.root.join("elsewhere/output.log");
    write(&file, "log");
    let host = s.resolve(file.to_str().unwrap()).unwrap();
    assert_eq!(host.path(), file);
    assert!(host.outside());

    let inside = s.context.join("inside.txt");
    write(&inside, "in");
    let host = s.resolve(inside.to_str().unwrap()).unwrap();
    assert_eq!(host.path(), inside);
    assert!(!host.outside());
}

// spec(Paths): Before any check, host paths are canonicalized: `.` and `..` are resolved and symlinks are followed, including a symlink you name directly.
#[test]
fn dots_are_resolved_before_the_check() {
    let s = Scratch::new("dots");
    write(&s.context.join("a/file.txt"), "a");
    write(&s.root.join("shared/file.txt"), "shared");

    let host = s.resolve("./a/./b/../file.txt");
    // `a/b` doesn't exist, so `..` can't be resolved through it.
    assert!(host.is_err());
    fs::create_dir_all(s.context.join("a/b")).unwrap();
    let host = s.resolve("./a/./b/../file.txt").unwrap();
    assert_eq!(host.path(), s.context.join("a/file.txt"));
    assert!(!host.outside());

    let host = s.resolve("../shared/file.txt").unwrap();
    assert_eq!(host.path(), s.root.join("shared/file.txt"));
    assert!(host.outside(), "`..` leaves the build context");
}

// spec(Paths): Before any check, host paths are canonicalized: `.` and `..` are resolved and symlinks are followed, including a symlink you name directly.
#[test]
fn symlinks_are_followed_including_one_named_directly() {
    let s = Scratch::new("follow");
    write(&s.context.join("real/file.txt"), "real");
    symlink("real", s.context.join("link")).unwrap();
    symlink("real/file.txt", s.context.join("direct")).unwrap();

    let host = s.resolve("./link/file.txt").unwrap();
    assert_eq!(host.path(), s.context.join("real/file.txt"));
    assert_eq!(contents(&host), "real");

    let host = s.resolve("./direct").unwrap();
    assert_eq!(host.path(), s.context.join("real/file.txt"));
    assert_eq!(contents(&host), "real");
}

// spec(Paths): Before any check, host paths are canonicalized: `.` and `..` are resolved and symlinks are followed, including a symlink you name directly.
#[test]
fn the_build_context_is_canonicalized_too() {
    let s = Scratch::new("context-link");
    write(&s.context.join("file.txt"), "in");
    let alias = s.root.join("alias");
    symlink("context", &alias).unwrap();
    let host = HostPath::resolve("./file.txt", &alias, &s.home).unwrap();
    assert_eq!(host.path(), s.context.join("file.txt"));
    assert!(!host.outside());
}

// spec(Paths): A symlink inside the build context that points outside it counts as outside.
#[test]
fn a_symlink_that_points_outside_counts_as_outside() {
    let s = Scratch::new("escape");
    write(&s.root.join("secret/key"), "key");
    symlink(s.root.join("secret"), s.context.join("inner")).unwrap();
    symlink("../secret/key", s.context.join("key")).unwrap();

    let host = s.resolve("./inner/key").unwrap();
    assert_eq!(host.path(), s.root.join("secret/key"));
    assert!(host.outside());

    let host = s.resolve("./key").unwrap();
    assert_eq!(host.path(), s.root.join("secret/key"));
    assert!(host.outside());
}

#[test]
fn a_sibling_with_a_longer_name_is_outside() {
    let s = Scratch::new("prefix");
    write(&s.root.join("context-other/file.txt"), "x");
    let host = s.resolve("../context-other/file.txt").unwrap();
    assert!(host.outside(), "a shared name prefix isn't containment");
}

#[test]
fn a_missing_path_is_an_error() {
    let s = Scratch::new("missing");
    let error = s.resolve("./nothing").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

// spec(Paths): After the check, `ap` opens the canonical path it checked, refusing symlinks along the way, and reads or shares it only through that open handle.
#[test]
fn the_open_handle_is_the_checked_file() {
    let s = Scratch::new("open");
    write(&s.context.join("data/file.txt"), "checked");
    let host = s.resolve("./data/file.txt").unwrap();
    let mut file = host.open().unwrap();
    // A rename after the open doesn't change what the handle reads.
    fs::rename(s.context.join("data"), s.context.join("moved")).unwrap();
    write(&s.context.join("data/file.txt"), "swapped");
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "checked");

    let dir = s.resolve("./data").unwrap();
    assert!(dir.open().unwrap().metadata().unwrap().is_dir());
}

// spec(Paths): After the check, `ap` opens the canonical path it checked, refusing symlinks along the way, and reads or shares it only through that open handle.
// spec(Paths): If a symlink was swapped in after the check, the build or run fails instead of following it.
#[test]
fn a_directory_swapped_for_a_symlink_after_the_check_fails_the_open() {
    let s = Scratch::new("swap-directory");
    write(&s.context.join("data/file.txt"), "checked");
    write(&s.root.join("secret/file.txt"), "secret");
    let host = s.resolve("./data/file.txt").unwrap();
    assert!(!host.outside());

    fs::rename(s.context.join("data"), s.context.join("moved")).unwrap();
    symlink(s.root.join("secret"), s.context.join("data")).unwrap();
    assert!(host.open().is_err(), "the open must not follow the symlink");
}

// spec(Paths): If a symlink was swapped in after the check, the build or run fails instead of following it.
#[test]
fn a_file_swapped_for_a_symlink_after_the_check_fails_the_open() {
    let s = Scratch::new("swap-file");
    write(&s.context.join("file.txt"), "checked");
    write(&s.root.join("secret"), "secret");
    let host = s.resolve("./file.txt").unwrap();

    fs::remove_file(s.context.join("file.txt")).unwrap();
    symlink(s.root.join("secret"), s.context.join("file.txt")).unwrap();
    assert!(host.open().is_err(), "the open must not follow the symlink");

    let dir = s.resolve(".").unwrap();
    fs::rename(&s.context, s.root.join("old")).unwrap();
    symlink(s.root.join("old"), &s.context).unwrap();
    assert!(dir.open().is_err(), "nor a symlink named directly");
}

#[test]
fn a_tilde_path_with_repeated_slashes_stays_under_home() {
    let s = Scratch::new("tilde-slashes");
    write(&s.home.join("etc/notes"), "home");
    let host = s.resolve("~//etc/notes").unwrap();
    assert_eq!(host.path(), s.home.join("etc/notes"));
}

#[test]
fn a_directory_that_can_be_searched_but_not_listed_can_be_walked() {
    let s = Scratch::new("search-only");
    write(&s.context.join("locked/file.txt"), "inside");
    let locked = s.context.join("locked");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o111)).unwrap();
    let opened = s.resolve("./locked/file.txt").map(|host| contents(&host));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(opened.unwrap(), "inside");
}

#[test]
fn a_file_swapped_for_a_fifo_after_the_check_does_not_hang_the_open() {
    let s = Scratch::new("swap-fifo");
    write(&s.context.join("file.txt"), "checked");
    let host = s.resolve("./file.txt").unwrap();
    fs::remove_file(s.context.join("file.txt")).unwrap();
    let path = std::ffi::CString::new(s.context.join("file.txt").as_os_str().as_bytes()).unwrap();
    // SAFETY: the path is a valid C string.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);

    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(host.open().map(|_| ()));
    });
    let opened = receiver.recv_timeout(std::time::Duration::from_secs(5));
    assert!(
        opened.is_ok(),
        "the open must return, not wait for a writer"
    );
}

// spec(SHARE): A symlink inside the share appears to the guest as a symlink and is resolved inside the guest, never on your host, so it can't reach host files outside the share.
#[test]
fn a_new_file_is_made_in_the_directory_that_was_checked() {
    let scratch = Scratch::new("new-file");
    let [out, old, other] = ["out", "old", "other"].map(|name| scratch.root.join(name));
    fs::create_dir(&out).unwrap();
    fs::create_dir(&other).unwrap();
    // Making a file takes no permission to list its directory.
    fs::set_permissions(&out, fs::Permissions::from_mode(0o300)).unwrap();
    let file = NewFile::check(&out.join("new")).unwrap();
    fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!out.join("new").exists());

    fs::rename(&out, &old).unwrap();
    symlink(&other, &out).unwrap();
    file.create().unwrap();
    assert!(old.join("new").is_file());
    assert_eq!(fs::read_dir(&other).unwrap().count(), 0);

    // Whatever is there by now is kept, even a symlink to nothing.
    let refused = |file: &NewFile| file.create().unwrap_err().kind();
    assert_eq!(refused(&file), ErrorKind::AlreadyExists);
    fs::remove_file(old.join("new")).unwrap();
    symlink(other.join("new"), old.join("new")).unwrap();
    assert_eq!(refused(&file), ErrorKind::AlreadyExists);
    assert!(!other.join("new").exists());
}

// spec(MODEL): When a symlink has taken the place of that directory since the build, or of one above it, `ap` neither reads nor writes a lockfile through it, says on standard error that the path changed, and goes on with the run.
#[test]
fn a_file_is_replaced_in_the_directory_that_was_opened() {
    let scratch = Scratch::new("replace-in");
    let [built, old, other] = ["built", "old", "other"].map(|name| scratch.root.join(name));
    for dir in [&built, &other] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("file"), "before").unwrap();
    }
    let file = HostPath::recorded(built.join("file"));
    let (dir, name) = file.open_parent().unwrap();

    // The directory is swapped between the read and the write.
    fs::rename(&built, &old).unwrap();
    symlink(&other, &built).unwrap();
    // A killed process with the same ID left this name.
    let taken = format!(".file.{}.0", std::process::id());
    fs::write(old.join(&taken), "").unwrap();
    replace_in(&dir, &name, b"after").unwrap();
    assert_eq!(fs::read_to_string(old.join("file")).unwrap(), "after");
    assert_eq!(fs::read_to_string(other.join("file")).unwrap(), "before");
    assert_eq!(fs::read_dir(&other).unwrap().count(), 1);

    // A replacement that fails leaves nothing behind.
    fs::create_dir(old.join("dir")).unwrap();
    replace_in(&dir, c"dir", b"after").unwrap_err();
    assert_eq!(fs::read_dir(&old).unwrap().count(), 3);

    // Opened again, the path is refused.
    assert!(file.open_parent().is_err());
}

#[test]
fn a_new_file_needs_a_name_that_nothing_has() {
    let scratch = Scratch::new("new-file-name");
    fs::create_dir(scratch.root.join("dir")).unwrap();
    NewFile::check(&scratch.root.join("dir/new")).unwrap();
    // It fails as making a file by the whole path does, which systems
    // differ on for a slash at the end.
    let whole = |path: &Path| fs::File::options().write(true).create_new(true).open(path);
    for name in ["dir", "none/new", "new/", "/"] {
        let path = scratch.root.join(name);
        let expected = whole(&path).unwrap_err().kind();
        let refused = NewFile::check(&path).err().map(|error| error.kind());
        assert_eq!(refused, Some(expected), "{name}");
    }
    assert!(!scratch.root.join("new").exists());
}

#[test]
fn a_directory_that_is_made_again_has_another_id() {
    let scratch = Scratch::new("directory-id");
    let [first, moved, second] = ["first", "moved", "second"].map(|name| scratch.root.join(name));
    let id = |dir: &Path| directory_id(&fs::File::open(dir).unwrap()).unwrap();
    fs::create_dir(&first).unwrap();
    let made = id(&first);
    fs::rename(&first, &moved).unwrap();
    fs::write(moved.join("file"), "").unwrap();
    assert_eq!(id(&moved), made);
    fs::create_dir(&second).unwrap();
    assert_ne!(id(&second), made);

    // The time comes from the kernel, wherever the standard library reads it.
    #[cfg(target_os = "linux")]
    if let Ok(created) = fs::metadata(&moved).unwrap().created() {
        let time = created.duration_since(std::time::UNIX_EPOCH).unwrap();
        let time = format!(":{}.{:09}", time.as_secs(), time.subsec_nanos());
        assert!(made.ends_with(&time), "{made} {time}");
    }
}

/// The share that the next test looks through.
const NESTED: &str = "PATHS_TEST_NESTED";

/// Not a check of its own: the next test runs it, with a limit of 256 open
/// files.
#[test]
#[ignore = "another test runs this one"]
fn list_nested_symlinks() {
    let share = std::env::var_os(NESTED).expect(NESTED);
    let share = fs::File::open(share).unwrap();
    for path in ["", "m", "m/m", &["m"; 280].join("/")] {
        let mut above = PathBuf::from(path);
        let mut links = Vec::new();
        for _ in above.components().count()..300 {
            links.extend([above.join("a/link"), above.join("z/link")]);
            above.push("m");
        }
        links.push(above.join("link"));
        links.sort();
        let mut found = symlinks_beneath(&share, Path::new(path), |_, _| true).unwrap();
        found.sort();
        assert!(
            found == links,
            "{path:?}: {} of {}",
            found.len(),
            links.len()
        );
    }
}

// From #4113: an agent can nest directories in a share deeper than the limit
// on open files, each beside others that are still to be looked at.
#[test]
fn symlinks_are_found_in_directories_nested_deeper_than_the_limit_on_open_files() {
    let s = Scratch::new("nested");
    let mut above = s.context.clone();
    for _ in 0..300 {
        for beside in ["a", "z"] {
            fs::create_dir_all(above.join(beside)).unwrap();
            symlink("to", above.join(beside).join("link")).unwrap();
        }
        above.push("m");
    }
    fs::create_dir(&above).unwrap();
    symlink("to", above.join("link")).unwrap();

    let mut list = Command::new(std::env::current_exe().unwrap());
    list.args(["--exact", "--ignored", "--nocapture"])
        .arg("list_nested_symlinks")
        .env(NESTED, &s.context);
    limit_files(&mut list, 256);
    let output = list.output().unwrap();

    let said = [output.stdout, output.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    assert!(output.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
}

// From #4130: the walk comes back to a directory whose subdirectory, which it
// is still in, has moved out of the share.
#[test]
fn symlinks_are_found_only_in_the_share_when_a_directory_moves_out_of_it() {
    let s = Scratch::new("moves");
    let deep = ["m"; 100].join("/");
    fs::create_dir_all(s.context.join(&deep)).unwrap();
    symlink("to", s.context.join(&deep).join("link")).unwrap();
    for (dir, link) in [(s.context.join("m/a"), "link"), (s.home.join("a"), "other")] {
        fs::create_dir(&dir).unwrap();
        symlink("to", dir.join(link)).unwrap();
    }

    let share = fs::File::open(&s.context).unwrap();
    let bottom = Path::new(&deep).join("link");
    let found = symlinks_beneath(&share, Path::new(""), |path, _| {
        if path == bottom {
            fs::rename(s.context.join("m/m"), s.home.join("m")).unwrap();
        }
        true
    });
    assert_eq!(found.unwrap(), [bottom, PathBuf::from("m/a/link")]);
}
