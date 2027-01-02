//! The share server's `PERMISSIONS` rules, against the device's own relay in
//! this process: each request is a FUSE request as a guest's kernel would
//! send it, and the rules are ones `ap run` gives a share.
//!
//! Its tests read the whole tree, because they mount file systems, which
//! `confine` can't allow.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use share::{Mode, Names, Root, Rule, Server};
use std::collections::HashMap;
use std::env;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};

/// The mode and mount directory for the helper process that mounts.
const MOUNTS: &str = "AP_SHARE_PERMISSIONS_MOUNTS";

/// `FS_IOC_SETFLAGS` (`_IOW('f', 2, long)`) and `FS_CASEFOLD_FL`, from
/// `<linux/fs.h>`.
const FS_IOC_SETFLAGS: libc::c_long = 0x4008_6602;
const FS_CASEFOLD_FL: libc::c_int = 0x4000_0000;

/// Whether this kernel's `tmpfs` takes `casefold`, as Linux 6.13 and newer
/// do. The release answers, because a mount that fails on a kernel that has
/// the option must still fail the test.
fn tmpfs_has_casefold() -> bool {
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let version = release.split('.').take(2).map(|part| part.parse().unwrap());
    version.collect::<Vec<u32>>() >= vec![6, 13]
}

/// Helper process for tests that mount a `tmpfs` in an unprivileged user and
/// mount namespace. Runs before the test harness so the process has one
/// thread, which `unshare(CLONE_NEWUSER)` requires.
#[used]
#[unsafe(link_section = ".init_array")]
static MOUNTS_PROCESS: extern "C" fn() = mounts_process;

extern "C" fn mounts_process() {
    guest::server_process(MOUNTS, run_mounts);
}

fn mount_tmpfs(mount: &Path, options: &CStr) {
    let target = CString::new(mount.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: all pointers are NUL-terminated C strings that outlive the call.
    let mounted = unsafe {
        libc::mount(
            c"tmpfs".as_ptr(),
            target.as_ptr(),
            c"tmpfs".as_ptr(),
            0,
            options.as_ptr().cast(),
        )
    };
    assert_eq!(mounted, 0, "{}", std::io::Error::last_os_error());
}

fn make_casefold_dir(path: &Path) {
    fs::create_dir(path).unwrap();
    let dir = File::open(path).unwrap();
    let mut flags = FS_CASEFOLD_FL;
    // SAFETY: `FS_IOC_SETFLAGS` reads a `c_int` from `flags`.
    let set = unsafe {
        libc::syscall(
            libc::SYS_ioctl,
            dir.as_raw_fd(),
            FS_IOC_SETFLAGS,
            &raw mut flags,
        )
    };
    assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
}

fn run_mounts(args: String) -> u8 {
    let (mode, mount) = args.split_once('\n').unwrap();
    let mount = Path::new(mount);
    user_namespace(libc::CLONE_NEWNS, (0, 0))().unwrap();
    if mode == "nested" {
        check_nested_mounts(mount);
        return 0;
    }
    mount_tmpfs(mount, c"casefold");
    match mode {
        "confined" => serve_confined_casefold(mount),
        "run" => {
            check_casefold_shares(mount);
            check_changed_casefold_directories(mount);
            check_unlisted_casefold_directories(mount);
            0
        }
        other => panic!("unexpected casefold mode {other}"),
    }
}

fn serve_confined_casefold(mount: &Path) -> u8 {
    let root = mount.join("ci");
    make_casefold_dir(&root);
    fs::write(root.join(".env"), "TOKEN=1").unwrap();
    fs::write(root.join("caf\u{00e9}"), "coffee").unwrap();
    fs::write(root.join("other.txt"), "other").unwrap();
    let rules = [c".env", c"caf\u{00e9}"];
    let rules = rules.map(|path| Rule::read("-read:3", path.to_owned()).unwrap());
    let list = mount.join("rules");
    fs::write(&list, Rule::list(&rules)).unwrap();
    let [list, root] = [&list, &root].map(|path| File::open(path).unwrap().into_raw_fd());
    let args = ["rules", &list.to_string(), "ro", &root.to_string()].map(OsString::from);
    share::main(&args)
}

fn check_casefold_shares(mount: &Path) {
    let root = mount.join("ci");
    make_casefold_dir(&root);
    for dir in [".husky", "secrets", "notes"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for (file, text) in [
        (".env", "TOKEN=1"),
        (".husky/pre-commit", "hook"),
        (".husky/ok", "ok"),
        ("secrets/key", "key"),
        ("notes/a", "a"),
        ("caf\u{00e9}", "coffee"),
        ("other.txt", "other"),
    ] {
        fs::write(root.join(file), text).unwrap();
    }

    // All three share modes (`ro`, `rw`, `cow`) against the case-insensitive root.
    for mode in 0..3 {
        let pending = mount.join(format!("pending-{mode}"));
        let share_root = match mode {
            0 => direct(&root, Mode::ReadOnly),
            1 => direct(&root, Mode::ReadWrite),
            _ => cow_root(&root, &pending),
        };
        let rules = [
            ("-read:3", ".env"),
            ("-read:3", "caf\u{00e9}"),
            ("-read:4", "SECRETS/KEY"),
            ("-write:3", ".husky"),
            ("+write:4", ".HUSKY/ok"),
            ("-write:3", "missing.env"),
            ("-write:4", "build/out"),
            ("+read:3", "notes"),
            ("-read:3", "NOTES"),
        ];
        let mut guest = ruled(share_root, &rules);
        assert_eq!(guest.read_file(".ENV"), Err(EACCES), "mode {mode}");
        assert_eq!(guest.read_file(".e\u{00ad}nv"), Err(EACCES), "mode {mode}");
        // Reusing `.env`'s node by another spelling must not lift its rule.
        let env = guest.walk(".env").unwrap();
        let env_upper = guest.walk(".ENV").unwrap();
        assert_eq!(guest.open(env_upper, 0), Err(EACCES), "mode {mode}");
        assert_eq!(guest.open(env, 0), Err(EACCES), "mode {mode}");
        // Unicode casefolding and NFD/NFC equivalence.
        assert_eq!(guest.read_file("CAF\u{00c9}"), Err(EACCES), "mode {mode}");
        assert_eq!(guest.read_file("cafe\u{0301}"), Err(EACCES), "mode {mode}");
        // An uppercase rule covers the lowercase file on disk.
        assert_eq!(guest.read_file("secrets/key"), Err(EACCES), "mode {mode}");
        // Opposite signs on spellings of the same path tie and deny.
        assert_eq!(guest.read_file("Notes/a"), Err(EACCES), "mode {mode}");
        // Unrelated files stay readable.
        assert_eq!(
            guest.read_file("OTHER.TXT"),
            Ok(b"other".to_vec()),
            "mode {mode}"
        );

        if mode > 0 {
            let husky = guest.walk(".HUSKY").unwrap();
            assert_eq!(
                guest.overwrite(".HUSKY/pre-commit", b"evil"),
                Err(EACCES),
                "mode {mode}"
            );
            assert_eq!(guest.create(husky, b"new", 0), Err(EACCES), "mode {mode}");
            assert_eq!(
                guest.remove(UNLINK, husky, b"PRE-COMMIT"),
                EACCES,
                "mode {mode}"
            );
            assert_eq!(
                guest.rename(1, b".HUSKY", 1, b".hooks", 0),
                EACCES,
                "mode {mode}"
            );
            assert_eq!(guest.rename(1, b".ENV", 1, b"x", 0), EACCES, "mode {mode}");
            assert_eq!(
                guest.rename(1, b"other.txt", 1, b".ENV", 0),
                EACCES,
                "mode {mode}"
            );
            // Non-existent paths still match case-insensitively, including
            // Unicode default-ignorable code points like U+200B.
            assert_eq!(
                guest.create(1, b"MISSING.ENV", 0),
                Err(EACCES),
                "mode {mode}"
            );
            assert_eq!(
                guest.create(1, "missing.\u{200b}env".as_bytes(), 0),
                Err(EACCES),
                "mode {mode}"
            );
            assert_eq!(
                guest.symlink(1, b"BUILD", b"elsewhere"),
                Err(EACCES),
                "mode {mode}"
            );
            assert_eq!(
                guest.symlink(1, "b\u{200b}uild".as_bytes(), b"elsewhere"),
                Err(EACCES),
                "mode {mode}"
            );
            // More specific `+write` rule matches across spellings.
            assert_eq!(guest.overwrite(".husky/OK", b"fine"), Ok(()), "mode {mode}");
        }
        drop(guest);
        assert_eq!(fs::read(root.join(".husky/pre-commit")).unwrap(), b"hook");
        assert!(!root.join("MISSING.ENV").exists());
        assert!(!root.join("missing.\u{200b}env").exists());
        assert!(!root.join("BUILD").exists());
        assert!(!root.join("b\u{200b}uild").exists());
    }

    // Hard-linked files fall back to folded matching so another link's name
    // isn't conflated with the denied path while spellings of it stay denied.
    fs::hard_link(root.join(".env"), root.join("hardlink.txt")).unwrap();
    let mut guest = ruled(direct(&root, Mode::ReadOnly), &[("-read:3", ".env")]);
    assert_eq!(guest.read_file(".ENV"), Err(EACCES));
    assert_eq!(guest.read_file(".\u{200b}env"), Err(EACCES));
    assert_eq!(guest.read_file("hardlink.txt"), Ok(b"TOKEN=1".to_vec()));
    drop(guest);

    // An empty case-insensitive root is detected even without existing entries.
    let empty = mount.join("empty-ci");
    make_casefold_dir(&empty);
    let mut guest = ruled(direct(&empty, Mode::ReadWrite), &[("-write:3", ".env")]);
    assert_eq!(guest.create(1, b".ENV", 0), Err(EACCES));
    assert_eq!(guest.create(1, ".\u{200b}env".as_bytes(), 0), Err(EACCES));
    drop(guest);

    // Rules that spell a directory in different ways are all for it, whether
    // or not it is there.
    let spelled = mount.join("spelled");
    make_casefold_dir(&spelled);
    for there in [false, true] {
        if there {
            fs::create_dir_all(spelled.join("docs/free")).unwrap();
        }
        fs::write(spelled.join("other"), "").unwrap();
        let rules = [
            ("-write:3", "Docs"),
            ("+write:4", "docs/free"),
            ("-write:5", "DOCS/Free/kept"),
        ];
        let mut guest = ruled(direct(&spelled, Mode::ReadWrite), &rules);
        let made = guest.mkdir(1, b"dOCS").map(drop);
        assert_eq!(made, Err(EACCES), "there: {there}");
        if there {
            let docs = guest.walk("dOCS").unwrap();
            assert_eq!(guest.create(docs, b"new", 0), Err(EACCES));
            // The rule for `DOCS/Free/kept` is beneath `docs/free` too.
            assert_eq!(guest.rename(docs, b"FREE", 1, b"moved", 0), EACCES);
            let free = guest.walk("docs/FREE").unwrap();
            assert_eq!(guest.create(free, b"KEPT", 0), Err(EACCES));
            assert_eq!(guest.rename(1, b"other", free, b"new", 0), 0);
        }
    }

    // However few descriptors the server has left, a rule still covers each
    // spelling of its path. This process runs no other test, so it can lower
    // its own limit.
    let scarce = mount.join("scarce");
    make_casefold_dir(&scarce);
    fs::create_dir(scarce.join("secrets")).unwrap();
    fs::write(scarce.join("secrets/key"), "key").unwrap();
    fs::write(scarce.join("other"), "other").unwrap();
    let rules = [("-read:3", "secrets"), ("-write:3", "secrets")];
    let mut guest = ruled(direct(&scarce, Mode::ReadWrite), &rules);
    let secrets = guest.walk("SECRETS").unwrap();
    let key = guest.walk("SECRETS/KEY").unwrap();
    let other = guest.walk("other").unwrap();
    limit_open_files(256, None);
    let mut held: Vec<_> = std::iter::from_fn(|| File::open("/dev/null").ok()).collect();
    for left in 0..8 {
        assert!(guest.open(key, 0).is_err(), "{left} left");
        assert!(guest.opendir(secrets).is_err(), "{left} left");
        let moved = guest.rename(1, b"SECRETS", 1, b"public", 0);
        assert_ne!(moved, 0, "{left} left");
        held.pop();
    }
    assert!(guest.open(other, 0).is_ok());
    drop((guest, held));
    share::raise_descriptor_limit();

    // A rule for a path that isn't there covers each spelling the filesystem
    // would open it by: composed or decomposed, with its marks in any order,
    // and folded in full.
    for (rule, spelling) in [
        ("caf\u{00e9}", "cafe\u{0301}"),
        ("cafe\u{0301}", "CAF\u{00c9}"),
        ("a\u{0323}\u{0307}", "a\u{0307}\u{0323}"),
        ("\u{d55c}", "\u{1112}\u{1161}\u{11ab}"),
        ("\u{00b5}s", "\u{03bc}s"),
        ("\u{0149}", "\u{02bc}N"),
        ("\u{1fb3}", "\u{0391}\u{0399}"),
        ("a\u{0345}\u{0301}", "a\u{03b9}\u{0301}"),
    ] {
        fs::write(empty.join(rule), "").unwrap();
        assert!(empty.join(spelling).exists(), "{spelling:?} isn't {rule:?}");
        fs::remove_file(empty.join(rule)).unwrap();
        fs::write(empty.join("other"), "").unwrap();
        let mut guest = ruled(direct(&empty, Mode::ReadWrite), &[("-write:3", rule)]);
        let name = spelling.as_bytes();
        assert_eq!(guest.create(1, name, 0), Err(EACCES), "{spelling:?}");
        assert_eq!(guest.symlink(1, name, b"x"), Err(EACCES), "{spelling:?}");
        let renamed = guest.rename(1, b"other", 1, name, 0);
        assert_eq!(renamed, EACCES, "{spelling:?}");
        drop(guest);
        assert!(!empty.join(rule).exists(), "{spelling:?}");
    }

    // The filesystem is the oracle: two names it opens as one file fold alike.
    let each = mount.join("each");
    make_casefold_dir(&each);
    let (mut names, mut folds) = (0, HashMap::new());
    for c in (1..0x20000)
        .chain(0x2f800..0x2fa20)
        .chain(0xe0000..0xe1000)
        .filter_map(char::from_u32)
        .filter(|&c| c != '/')
    {
        let name = format!("x{c}");
        let file = File::create(each.join(&name)).unwrap();
        let fold = share::fold_dir(name.as_bytes());
        let first = folds
            .entry(file.metadata().unwrap().ino())
            .or_insert_with(|| fold.clone());
        assert_eq!(*first, fold, "{c:?}");
        names += 1;
    }
    assert!(folds.len() < names, "no two names are one file");

    // A case-insensitive subdirectory inside a case-sensitive root, including
    // beneath an execute-only (0o111) intermediate directory.
    let mixed = mount.join("mixed");
    fs::create_dir(&mixed).unwrap();
    fs::write(mixed.join(".env"), "TOKEN=1").unwrap();
    fs::write(mixed.join(".ENV"), "PUBLIC=2").unwrap();
    make_casefold_dir(&mixed.join("ci"));
    fs::write(mixed.join("ci/key"), "secret").unwrap();
    let blind = mixed.join("blind");
    fs::create_dir(&blind).unwrap();
    make_casefold_dir(&blind.join("ci"));
    fs::write(blind.join("ci/key"), "hidden").unwrap();
    fs::set_permissions(&blind, fs::Permissions::from_mode(0o111)).unwrap();
    let mut guest = ruled(
        direct(&mixed, Mode::ReadOnly),
        &[
            ("-read:3", ".env"),
            ("-read:4", "ci/key"),
            ("-read:5", "blind/ci/key"),
        ],
    );
    assert_eq!(guest.read_file(".env"), Err(EACCES));
    assert_eq!(guest.read_file(".ENV"), Ok(b"PUBLIC=2".to_vec()));
    assert_eq!(guest.read_file("ci/key"), Err(EACCES));
    assert_eq!(guest.read_file("ci/KEY"), Err(EACCES));
    assert_eq!(guest.read_file("blind/ci/key"), Err(EACCES));
    assert_eq!(guest.read_file("blind/ci/KEY"), Err(EACCES));
    drop(guest);
    fs::set_permissions(&blind, fs::Permissions::from_mode(0o700)).unwrap();
}

/// Gives up every capability that this thread has, so that modes bind it, and
/// each thread it starts, as they do a user.
fn drop_capabilities() {
    // `struct __user_cap_header_struct`, and two `struct
    // __user_cap_data_struct`s, as version 3 of capabilities reads them.
    let (header, none) = ([0x2008_0522_u32, 0], [0_u32; 6]);
    // SAFETY: the call reads both arrays, which outlive it.
    let set = unsafe { libc::syscall(libc::SYS_capset, header.as_ptr(), none.as_ptr()) };
    assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
}

/// Casefolded directories that the server's user can go through but not list.
fn check_unlisted_casefold_directories(mount: &Path) {
    drop_capabilities();
    let root = mount.join("unlisted");
    fs::create_dir(&root).unwrap();
    for name in ["shown", "blind"] {
        make_casefold_dir(&root.join(name));
    }
    for file in ["shown/key", "blind/1", "blind/linked", "blind/other"] {
        fs::write(root.join(file), file).unwrap();
    }
    fs::hard_link(root.join("blind/linked"), root.join("second")).unwrap();
    // The filesystem compares a name that isn't UTF-8 byte for byte, so this one
    // doesn't show how the others match.
    let bytes = CString::new(*b"blind/a\xff").unwrap();
    fs::write(root.join(OsStr::from_bytes(bytes.as_bytes())), "").unwrap();
    for name in ["shown", "blind"] {
        let mode = fs::Permissions::from_mode(0o311);
        fs::set_permissions(root.join(name), mode).unwrap();
        let listed = fs::read_dir(root.join(name)).map(drop);
        assert_eq!(listed.unwrap_err().raw_os_error(), Some(libc::EACCES));
    }
    let rules = [
        ("-read:4", "shown/key"),
        ("-write:4", "shown/.env"),
        ("-write:4", "shown/secret"),
        ("-read:4", "blind/1"),
        ("-read:4", "blind/linked"),
        ("-write:4", "blind/.env"),
        ("-write:4", "blind/caf\u{00e9}"),
        ("-write:4", "blind/:0065"),
    ];
    let mut share = with_rules(direct(&root, Mode::ReadWrite), &rules);
    share.rules.push(Rule::read("-read:4", bytes).unwrap());
    let mut guest = Guest::serving(share);
    // The server found `key` there by two spellings, so it takes the directory
    // for what it is, and not for one on vfat.
    let shown = guest.walk("shown").unwrap();
    guest.create(shown, b"se cret", 0).unwrap();
    for (path, spelling) in [
        ("shown/key", "shown/KEY"),
        ("blind/1", "blind/\u{200b}1"),
        ("blind/linked", "blind/LINKED"),
    ] {
        assert!(root.join(spelling).exists(), "{spelling:?} isn't {path:?}");
        assert_eq!(guest.read_file(path), Err(EACCES), "{path:?}");
        assert_eq!(guest.read_file(spelling), Err(EACCES), "{spelling:?}");
    }
    assert_eq!(guest.read_file("blind/OTHER"), Ok(b"blind/other".to_vec()));
    for (directory, path, spelling) in [
        ("shown", ".env", ".ENV"),
        ("shown", ".env", ".e\u{00ad}nv"),
        ("blind", ".env", ".ENV"),
        ("blind", ".env", ".e\u{00ad}nv"),
        ("blind", "caf\u{00e9}", "CAF\u{00c9}"),
        ("blind", "caf\u{00e9}", "cafe\u{0301}"),
        ("blind", ":0065", ":00\u{200b}65"),
    ] {
        let at = guest.walk(directory).unwrap();
        let made = guest.create(at, spelling.as_bytes(), 0).map(drop);
        assert_eq!(made, Err(EACCES), "{spelling:?} in {directory}");
        // The filesystem is the oracle: it opens the two as one file.
        let [path, spelling] = [path, spelling].map(|name| root.join(directory).join(name));
        fs::write(&path, "").unwrap();
        assert!(spelling.exists(), "{spelling:?} isn't {path:?}");
        fs::remove_file(&path).unwrap();
    }
}

/// A guest of the directory `root`, with `rules`. The host does `change` the
/// first `times` that the server has looked up a name in a request, and not yet
/// the one in a rule that it compares with it. The server takes the filesystem
/// for one of the type `magic`, if any.
fn changed(
    root: &Path,
    rules: &[(&str, &str)],
    magic: Option<u32>,
    mut times: usize,
    mut change: impl FnMut() + Send + 'static,
) -> Guest {
    let share = with_rules(direct(root, Mode::ReadWrite), rules);
    Guest::made(move || {
        share::serve_as(move |_| magic);
        let server = Server::new(vec![share]).unwrap();
        share::when_a_rule_compares(Some(Box::new(move || {
            if times > 0 {
                times -= 1;
                change();
            }
        })));
        server
    })
}

/// Replaces the file at `path`, as an editor that saves it does.
fn replace(path: &Path) {
    let new = path.with_extension("new");
    fs::write(&new, "second").unwrap();
    fs::rename(new, path).unwrap();
}

/// A casefolded directory in which the host creates or replaces a file while
/// the server compares its name with a rule's.
fn check_changed_casefold_directories(mount: &Path) {
    let root = mount.join("changed");
    make_casefold_dir(&root);
    let secret = root.join("secret");
    for spelling in ["SECRET", "\u{017f}ecret"] {
        for there in [true, false] {
            let step = format!("{spelling}, there: {there}");
            if there {
                fs::write(&secret, "first").unwrap();
            }
            let path = secret.clone();
            let mut guest = changed(&root, &[("-write:3", "secret")], None, 1, move || {
                replace(&path)
            });
            // Each names one file, so the server compares no other before it.
            let refused = match there {
                true => guest.remove(UNLINK, 1, spelling.as_bytes()),
                false => guest.mkdir(1, spelling.as_bytes()).err().unwrap_or(0),
            };
            assert_eq!(refused, EACCES, "{step}");
            drop(guest);
            assert_eq!(fs::read(&secret).unwrap(), b"second", "{step}");
            fs::remove_file(&secret).unwrap();
        }
    }
}

/// Mounts filesystems of other types beneath a directory that ignores case, in
/// a share on exFAT and in one that is casefolded.
fn check_nested_mounts(mount: &Path) {
    for exfat in [true, false] {
        if !exfat && !tmpfs_has_casefold() {
            eprintln!("skips a casefolded share: tmpfs has no casefold before Linux 6.13");
            continue;
        }
        let base = mount.join(if exfat { "exfat" } else { "casefold" });
        fs::create_dir(&base).unwrap();
        mount_tmpfs(&base, if exfat { c"" } else { c"casefold" });
        let root = base.join("root");
        match exfat {
            true => fs::create_dir(&root).unwrap(),
            false => make_casefold_dir(&root),
        }
        let device = |path: &Path| path.metadata().unwrap().dev();
        let mut served = HashMap::new();
        if exfat {
            served.insert(device(&root), EXFAT);
        }
        for (path, magic) in [
            ("usb", Some(VFAT)),
            ("card", Some(EXFAT)),
            ("exact", None),
            ("exact/usb", Some(VFAT)),
        ] {
            let path = root.join(path);
            fs::create_dir(&path).unwrap();
            mount_tmpfs(&path, c"");
            served.extend(magic.map(|magic| (device(&path), magic)));
        }
        for dir in ["exact/only", "exact/dir"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        let rules = [
            ("-write:3", "secret"),
            ("-write:4", "usb/secret"),
            ("-write:5", "usb/new/secret"),
            ("-write:5", "usb/above/key"),
            ("-write:4", "card/secret"),
            ("-write:4", "exact/secret"),
            ("-write:5", "exact/usb/secret"),
            ("-write:4", "exact/only"),
            ("+write:5", "exact/only/free"),
            // Two rules for one path, which spell a directory above it in two
            // ways.
            ("-write:5", "exact/dir/both"),
            ("+write:6", "EXACT/dir/both"),
        ];
        let share = with_rules(direct(&root, Mode::ReadWrite), &rules);
        let mut guest = Guest::made(move || {
            share::serve_as(move |device| served.get(&device).copied());
            Server::new(vec![share]).unwrap()
        });
        let usb = guest.walk("usb").unwrap();
        guest.mkdir(usb, b"new").unwrap();
        let mut wrong = Vec::new();
        for (path, name, refused) in [
            ("", "se cret", false),
            ("", "secret.", exfat),
            ("", "SECRET", true),
            ("usb", "se cret", true),
            ("usb", "secret.", true),
            ("usb", "SECRET", true),
            ("usb", "other", false),
            ("usb/new", "se cret", true),
            ("card", "se cret", false),
            ("card", "secret.", true),
            ("card", "SECRET", true),
            ("exact", "se cret", false),
            ("exact", "secret.", false),
            ("exact", "SECRET", false),
            ("exact/usb", "se cret", true),
            ("exact/only", "FREE", true),
            ("exact/only", "free.", true),
            ("exact/only", "free", false),
        ] {
            let directory = guest.walk(path).unwrap();
            let made = guest.create(directory, name.as_bytes(), 0).map(drop);
            if made != if refused { Err(EACCES) } else { Ok(()) } {
                wrong.push(format!("{path}/{name}: {made:?}"));
            }
        }
        // Only a share that finds `EXACT` has both rules for what is in `dir`.
        let exact = guest.walk("exact").unwrap();
        for (directory, old, new, refused) in [
            (usb, &b"other"[..], &b"ab ove"[..], true),
            (exact, b"dir", b"moved", exfat),
        ] {
            let moved = guest.rename(directory, old, directory, new, 0);
            if moved != if refused { EACCES } else { 0 } {
                wrong.push(format!("a rename to {}: {moved}", new.escape_ascii()));
            }
        }
        assert!(wrong.is_empty(), "on exFAT: {exfat}, {wrong:#?}");
    }
}

/// A guest of `root`, with `rules`, each a [`Rule::argument`] and a path
/// beneath the root.
fn ruled(root: Root, rules: &[(&str, &str)]) -> Guest {
    Guest::serving(with_rules(root, rules))
}

fn with_rules(mut root: Root, rules: &[(&str, &str)]) -> Root {
    root.rules = (rules.iter())
        .map(|(argument, path)| Rule::read(argument, CString::new(*path).unwrap()).unwrap())
        .collect();
    root
}

fn direct(root: &Path, mode: Mode) -> Root {
    Root::new(OwnedFd::from(File::open(root).unwrap()), mode)
}

/// The share's root in each mode, each made as it is reached: `ro`, `rw`,
/// and copy-on-write, which keeps its changes in a new `pending`.
fn each_mode(tree: &Tree) -> impl Iterator<Item = Root> {
    (0..3).map(|mode| match mode {
        0 => direct(&tree.root, Mode::ReadOnly),
        1 => direct(&tree.root, Mode::ReadWrite),
        _ => cow_root(&tree.root, &tree.base.join("pending")),
    })
}

/// A tree with files a project keeps from its agent.
fn project(label: &str) -> Tree {
    let tree = Tree::new(label);
    let root = &tree.root;
    for dir in ["secrets/inner", ".husky", "docs/locked", "notes"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for (file, text) in [
        (".env", "TOKEN=1"),
        (".envrc", "use nix"),
        ("secrets/key", "key"),
        ("secrets/inner/deep", "deep"),
        (".husky/pre-commit", "hook"),
        ("other.txt", "other"),
        ("notes/a", "a"),
        ("*.env", "star"),
        ("a.env", "a"),
    ] {
        fs::write(root.join(file), text).unwrap();
    }
    symlink("key", root.join("secrets/alias")).unwrap();
    tree
}

fn opendir(guest: &mut Guest, path: &str) -> i32 {
    let node = guest.walk(path).unwrap();
    guest.call(OPENDIR, node, &[0; 8]).0
}

fn readlink(guest: &mut Guest, path: &str) -> i32 {
    let node = guest.walk(path).unwrap();
    guest.call(READLINK, node, &[]).0
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
// spec(PERMISSIONS): By default, everything inside the guest is allowed.
// spec(PERMISSIONS): A rule covers its path and everything under it.
// spec(PERMISSIONS): `read` covers reading or running a file and listing a directory.
// spec(PERMISSIONS): A denied access fails with a permission error.
#[test]
fn a_read_rule_denies_reading_and_listing_its_path_and_everything_beneath() {
    let tree = project("permissions-read");
    for (mode, root) in each_mode(&tree).enumerate() {
        let rules = [("-read:3", ".env"), ("-read:3", "secrets")];
        let mut guest = ruled(root, &rules);
        for path in [".env", "secrets/key", "secrets/inner/deep"] {
            assert_eq!(guest.read_file(path), Err(EACCES), "{path}");
        }
        let env = guest.walk(".env").unwrap();
        // An `ro` share refuses to open it for writing first.
        let refused = if mode == 0 { EROFS } else { EACCES };
        assert_eq!(guest.open(env, O_RDWR), Err(refused));
        assert_eq!(opendir(&mut guest, "secrets"), EACCES);
        assert_eq!(opendir(&mut guest, "secrets/inner"), EACCES);
        assert_eq!(readlink(&mut guest, "secrets/alias"), EACCES);
        // Looking a file up, and reading its attributes, aren't reading it.
        assert_eq!(guest.call(GETATTR, env, &[0; 16]).0, 0);
        // Everything else is allowed, even a name the rule's name starts.
        assert!(guest.list(1).contains(".env"));
        assert_eq!(guest.read_file(".envrc"), Ok(b"use nix".to_vec()));
        assert_eq!(guest.read_file("dir/nested.txt"), Ok(b"nested".to_vec()));
        assert_eq!(readlink(&mut guest, "link"), 0);
        assert_eq!(opendir(&mut guest, "dir"), 0);
    }
}

// spec(PERMISSIONS): `ap`'s filesystem serves those files and enforces the rules on your host, so they hold for every process in the guest, whichever harness runs: the harness, plugin code, and any script the agent starts.
// spec(PERMISSIONS): `write` covers creating, changing, renaming, and removing.
#[test]
fn a_write_rule_denies_creating_changing_renaming_and_removing() {
    let tree = project("permissions-write");
    for root in each_mode(&tree).skip(1) {
        let mut guest = ruled(root, &[("-write:3", ".husky")]);
        let husky = guest.walk(".husky").unwrap();
        let hook = guest.walk(".husky/pre-commit").unwrap();
        let other = guest.walk("other.txt").unwrap();
        for flags in [O_WRONLY, O_RDWR, O_TRUNC, O_APPEND] {
            assert_eq!(guest.open(hook, flags), Err(EACCES), "{flags:o}");
        }
        assert_eq!(guest.setattr(hook, FATTR_SIZE, 0, 0), EACCES);
        assert_eq!(guest.setattr(hook, FATTR_MODE, 0, 0o600), EACCES);
        assert_eq!(guest.create(husky, b"new", 0), Err(EACCES));
        assert_eq!(guest.mkdir(husky, b"dir"), Err(EACCES));
        assert_eq!(guest.symlink(husky, b"link", b"x"), Err(EACCES));
        assert_eq!(guest.link(other, husky, b"linked"), Err(EACCES));
        assert_eq!(guest.remove(UNLINK, husky, b"pre-commit"), EACCES);
        assert_eq!(guest.remove(RMDIR, 1, b".husky"), EACCES);
        assert_eq!(guest.rename(husky, b"pre-commit", 1, b"moved", 0), EACCES);
        assert_eq!(guest.rename(1, b"other.txt", husky, b"in", 0), EACCES);
        assert_eq!(guest.rename(1, b".husky", 1, b".hooks", 0), EACCES);
        // Reading isn't changing.
        assert_eq!(guest.read_file(".husky/pre-commit"), Ok(b"hook".to_vec()));
        // Everywhere else, writes work as they did.
        let (_, handle) = guest.create(1, b"free", 0).unwrap();
        guest.release(handle);
        assert_eq!(guest.overwrite("other.txt", b"changed"), Ok(()));
        assert_eq!(guest.rename(1, b"free", 1, b"freed", 0), 0);
        drop(guest);
        assert_eq!(
            fs::read(tree.root.join(".husky/pre-commit")).unwrap(),
            b"hook"
        );
        let entries = fs::read_dir(tree.root.join(".husky")).unwrap().count();
        assert_eq!(entries, 1);
        assert!(!tree.root.join("moved").exists());
        assert!(!tree.root.join(".hooks").exists());
    }
}

#[test]
fn a_write_rule_keeps_one_file_of_an_rw_share_as_it_was_and_the_file_beside_it_changes() {
    let tree = project("permissions-share");
    fs::write(tree.root.join(".husky/pre-push"), "hook").unwrap();
    let mut guest = ruled(
        direct(&tree.root, Mode::ReadWrite),
        &[("-write:4", ".husky/pre-commit")],
    );
    assert_eq!(guest.overwrite(".husky/pre-commit", b"agent"), Err(EACCES));
    assert_eq!(guest.overwrite(".husky/pre-push", b"agent"), Ok(()));
    let hooks = tree.root.join(".husky");
    assert_eq!(fs::read(hooks.join("pre-commit")).unwrap(), b"hook");
    assert_eq!(fs::read(hooks.join("pre-push")).unwrap(), b"agent");
}

// spec(PERMISSIONS): The most specific rule wins, as in [NETWORK](#network): a longer path beats a shorter one, and two rules for the same path and access with opposite signs resolve to deny.
// spec(PERMISSIONS): A `+` rule only allows again what a broader `-` rule denied.
// spec(Format): Apart from `AGENT`, which comes first, instruction order matters only for text: repeated `SYSTEM` values concatenate in file order.
#[test]
fn the_rule_for_the_longest_path_wins_and_a_tie_denies() {
    for reversed in [false, true] {
        let tree = project(&format!("permissions-specific-{reversed}"));
        // A guest whose rules are in this order, or in the reverse of it.
        let guest = |rules: &[(&'static str, &'static str)]| {
            let mut rules = rules.to_vec();
            if reversed {
                rules.reverse();
            }
            ruled(direct(&tree.root, Mode::ReadWrite), &rules)
        };
        let mut specific = guest(&[
            ("-write:2", ""),
            ("+write:3", "docs"),
            ("-write:4", "docs/locked"),
            ("+read:3", "notes"),
            ("-read:3", "notes"),
        ]);
        let docs = specific.walk("docs").unwrap();
        let locked = specific.walk("docs/locked").unwrap();
        assert_eq!(specific.create(1, b"top", 0), Err(EACCES));
        let (_, handle) = specific.create(docs, b"page", 0).unwrap();
        specific.release(handle);
        assert_eq!(specific.create(locked, b"page", 0), Err(EACCES));
        assert_eq!(specific.read_file("notes/a"), Err(EACCES));
        drop(specific);
        // Two rules that cover the whole share: the one for the longer guest
        // path wins.
        let mut allowed = guest(&[("-write:1", ""), ("+write:2", "")]);
        let (_, handle) = allowed.create(1, b"top", 0).unwrap();
        allowed.release(handle);
        drop(allowed);
        let mut denied = guest(&[("+write:1", ""), ("-write:2", "")]);
        assert_eq!(denied.create(1, b"second", 0), Err(EACCES));
    }
}

// spec(PERMISSIONS): It can't make an `ro` share writable, or open the files that `SHARE` keeps read-only.
#[test]
fn an_allow_rule_opens_nothing_the_share_keeps_read_only() {
    let tree = protected_tree("permissions-allow");
    let mut guest = ruled(direct(&tree.root, Mode::ReadOnly), &[("+write:3", "")]);
    assert_eq!(guest.create(1, b"new", 0), Err(EROFS));
    assert_eq!(guest.overwrite("hello.txt", b"changed"), Err(EROFS));
    drop(guest);
    let rules = [("+write:3", ""), ("+write:4", "Agentfile")];
    let rules = [rules.as_slice(), &[("+write:5", ".git/config")]].concat();
    let mut guest = ruled(direct(&tree.root, Mode::ReadWrite), &rules);
    for path in ["Agentfile", ".git/config"] {
        assert_eq!(guest.overwrite(path, b"agent"), Err(EPERM), "{path}");
        assert_eq!(fs::read(tree.root.join(path)).unwrap(), b"host");
    }
    // Where no `-` rule denied anything, it changes nothing.
    assert_eq!(guest.overwrite("hello.txt", b"changed"), Ok(()));
}

// spec(PERMISSIONS): There are no wildcards.
#[test]
fn a_rule_names_one_path_and_matches_no_pattern() {
    let tree = project("permissions-wildcard");
    let rules = [("-read:3", "*.env"), ("-read:3", "dir/*")];
    let mut guest = ruled(direct(&tree.root, Mode::ReadOnly), &rules);
    assert_eq!(guest.read_file("*.env"), Err(EACCES));
    assert_eq!(guest.read_file("a.env"), Ok(b"a".to_vec()));
    assert_eq!(guest.read_file(".env"), Ok(b"TOKEN=1".to_vec()));
    assert_eq!(guest.read_file("dir/nested.txt"), Ok(b"nested".to_vec()));
}

// spec(PERMISSIONS): A rename or a hard link fails if it is from or to a path that a `read` or a `write` rule denies, or a path above one, and so does creating a symlink at such a path, because a file would otherwise leave its rule behind.
#[test]
fn renaming_or_hard_linking_a_denied_path_fails() {
    let tree = project("permissions-moved");
    for root in each_mode(&tree).skip(1) {
        let mut guest = ruled(root, &[("-read:3", ".env")]);
        let env = guest.walk(".env").unwrap();
        assert_eq!(guest.rename(1, b".env", 1, b"x", 0), EACCES);
        assert_eq!(guest.link(env, 1, b"x"), Err(EACCES));
        assert_eq!(guest.lookup(1, b"x"), Err(ENOENT));
        drop(guest);
        assert_eq!(fs::read(tree.root.join(".env")).unwrap(), b"TOKEN=1");
        assert!(!tree.root.join("x").exists());
    }
}

// spec(PERMISSIONS): A rename or a hard link fails if it is from or to a path that a `read` or a `write` rule denies, or a path above one, and so does creating a symlink at such a path, because a file would otherwise leave its rule behind.
#[test]
fn renaming_a_directory_above_a_denied_path_or_a_symlink_at_or_above_it_fails() {
    let rules = [
        ("-write:4", "secrets/inner"),
        ("-write:4", "build/out"),
        ("-read:3", "cache"),
        ("-write:3", "made/out"),
        ("+write:5", "made/out"),
    ];
    // Each mode that can change the share gets a project of its own.
    for mode in 1..3 {
        let tree = project(&format!("permissions-above-{mode}"));
        let mut guest = ruled(each_mode(&tree).nth(mode).unwrap(), &rules);
        assert_eq!(guest.rename(1, b"secrets", 1, b"s2", 0), EACCES);
        // Neither `build` nor `cache` exists, so a symlink there could lead
        // the denied path anywhere.
        assert_eq!(guest.symlink(1, b"build", b"elsewhere"), Err(EACCES));
        assert_eq!(guest.symlink(1, b"cache", b"elsewhere"), Err(EACCES));
        // Beside the rules, renames and symlinks work as they did, and a
        // file found before a rename can still be opened.
        let secrets = guest.walk("secrets").unwrap();
        let key = guest.walk("secrets/key").unwrap();
        assert_eq!(guest.rename(secrets, b"key", secrets, b"moved", 0), 0);
        let handle = guest.open(key, 0).unwrap();
        guest.release(handle);
        guest.symlink(1, b"latest", b"elsewhere").unwrap();
        // Of two rules for `made/out`, as two guest paths can give, the one
        // for the longer path allows it, so nothing beneath `made` is denied.
        let made = guest.mkdir(1, b"made").unwrap();
        guest.mkdir(made, b"out").unwrap();
        assert_eq!(guest.rename(1, b"made", 1, b"built", 0), 0);
        drop(guest);
        assert_eq!(
            fs::read(tree.root.join("secrets/inner/deep")).unwrap(),
            b"deep"
        );
        assert!(!tree.root.join("s2").exists());
        assert!(fs::symlink_metadata(tree.root.join("build")).is_err());
    }
}

// spec(PERMISSIONS): A rename or a hard link fails if it is from or to a path that a `read` or a `write` rule denies, or a path above one, and so does creating a symlink at such a path, because a file would otherwise leave its rule behind.
#[test]
fn renaming_or_hard_linking_a_file_to_a_denied_path_or_above_one_fails() {
    let rules = [
        ("-read:3", ".env"),
        ("-read:3", "cache"),
        ("-write:4", "build/out"),
    ];
    // Each mode that can change the share gets a project of its own.
    for mode in 1..3 {
        let tree = project(&format!("permissions-onto-{mode}"));
        let mut guest = ruled(each_mode(&tree).nth(mode).unwrap(), &rules);
        let other = guest.walk("other.txt").unwrap();
        // The file could be a symlink, or have a name no rule covers.
        assert_eq!(guest.rename(1, b"other.txt", 1, b".env", 0), EACCES);
        let exchange = guest.rename(1, b"other.txt", 1, b".env", RENAME_EXCHANGE);
        assert_eq!(exchange, EACCES);
        assert_eq!(guest.link(other, 1, b"cache"), Err(EACCES));
        assert_eq!(guest.lookup(1, b"cache"), Err(ENOENT));
        let made = guest.mkdir(1, b"made").unwrap();
        guest.mkdir(made, b"out").unwrap();
        assert_eq!(guest.rename(1, b"made", 1, b"build", 0), EACCES);
        assert_eq!(guest.lookup(1, b"build"), Err(ENOENT));
        // Anywhere else, it works as it did.
        assert_eq!(guest.rename(1, b"made", 1, b"built", 0), 0);
        drop(guest);
        assert_eq!(fs::read(tree.root.join(".env")).unwrap(), b"TOKEN=1");
        assert_eq!(fs::read(tree.root.join("other.txt")).unwrap(), b"other");
        assert!(!tree.root.join("build").exists());
    }
}

// spec(PERMISSIONS): In an `ro` or `rw` share, a change that `SHARE` refuses too fails with the error that `SHARE` gives it.
#[test]
fn a_change_that_an_rw_share_refuses_fails_with_its_error_under_a_rule() {
    let tree = protected_tree("permissions-both");
    let root = &tree.root;
    fs::create_dir(root.join("almost")).unwrap();
    fs::create_dir(root.join("almost/objects")).unwrap();
    fs::write(root.join("almost/HEAD"), "ref").unwrap();
    fs::write(root.join("one"), "one").unwrap();
    fs::hard_link(root.join("one"), root.join("two")).unwrap();
    let rules = [("-read:3", ""), ("-write:3", "")];
    let mut guest = ruled(direct(root, Mode::ReadWrite), &rules);
    let [config, hello, one, dir, git, modules, hooks, almost] = [
        ".git/config",
        "hello.txt",
        "one",
        "dir",
        ".git",
        ".git/modules",
        ".git/hooks",
        "almost",
    ]
    .map(|path| guest.walk(path).unwrap());

    // Opening for a change, and changing in place.
    for node in [config, one] {
        for flags in [O_WRONLY, O_RDWR, O_TRUNC, O_APPEND] {
            assert_eq!(guest.open(node, flags), Err(EPERM), "{flags:o}");
        }
        assert_eq!(guest.setattr(node, FATTR_SIZE, 0, 0), EPERM);
        assert_eq!(guest.setattr(node, FATTR_MODE, 0, 0o600), EPERM);
    }
    assert_eq!(guest.setattr(hello, FATTR_UID, 0, 0), EPERM);
    assert_eq!(guest.setxattr(hello, b"user.a", b"y", 0), ENOSYS);
    // Making an entry.
    assert_eq!(guest.create(dir, b"Agentfile", 0), Err(EPERM));
    assert_eq!(guest.mkdir(dir, b".git"), Err(EPERM));
    assert_eq!(guest.mkdir(almost, b"refs"), Err(EPERM));
    assert_eq!(guest.mknod(dir, b"fifo", S_IFIFO | 0o600, 0), Err(EPERM));
    assert_eq!(guest.symlink(dir, b".git", b"x"), Err(EPERM));
    assert_eq!(guest.symlink(modules, b"evil", b"x"), Err(EPERM));
    assert_eq!(guest.link(hello, hooks, b"post-merge"), Err(EPERM));
    assert_eq!(guest.link(config, dir, b"alias"), Err(EPERM));
    // Removing and renaming one.
    assert_eq!(guest.remove(UNLINK, git, b"config"), EPERM);
    assert_eq!(guest.remove(RMDIR, 1, b".git"), EPERM);
    assert_eq!(guest.rename(git, b"config", dir, b"moved", 0), EPERM);
    assert_eq!(guest.rename(1, b"hello.txt", git, b"config", 0), EPERM);
    let exchange = guest.rename(1, b"hello.txt", 1, b"Agentfile", RENAME_EXCHANGE);
    assert_eq!(exchange, EPERM);
    assert_eq!(guest.rename(1, b"dir", modules, b"evil", 0), EPERM);

    // Reading a file isn't changing it, and what only the rules refuse fails
    // with their error.
    assert_eq!(guest.open(config, 0), Err(EACCES));
    assert_eq!(guest.open(hello, O_WRONLY), Err(EACCES));
    assert_eq!(guest.setattr(hello, FATTR_MODE, 0, 0o600), EACCES);
    assert_eq!(guest.create(dir, b"new", 0), Err(EACCES));
    assert_eq!(guest.mkdir(dir, b"new"), Err(EACCES));
    assert_eq!(guest.symlink(dir, b"new", b"x"), Err(EACCES));
    assert_eq!(guest.link(hello, dir, b"new"), Err(EACCES));
    assert_eq!(guest.remove(UNLINK, 1, b"hello.txt"), EACCES);
    assert_eq!(guest.remove(UNLINK, 1, b"missing"), EACCES);
    assert_eq!(guest.rename(1, b"hello.txt", dir, b"new", 0), EACCES);
    assert_eq!(guest.rename(1, b"missing", dir, b"new", 0), EACCES);
    drop(guest);

    assert_eq!(fs::read(root.join(".git/config")).unwrap(), b"host");
    assert_eq!(fs::read(root.join("one")).unwrap(), b"one");
    assert!(root.join("hello.txt").exists());
    for (dir, entries) in [
        ("dir", 1),
        (".git/modules", 2),
        (".git/hooks", 1),
        ("almost", 2),
    ] {
        let found = fs::read_dir(root.join(dir)).unwrap().count();
        assert_eq!(found, entries, "{dir}");
    }

    // A file share lets no name beside its file change.
    let directory = OwnedFd::from(File::open(root).unwrap());
    let file = Root::file(directory, c"hello.txt".into(), Mode::ReadWrite);
    let mut guest = ruled(file, &[("-write:3", "")]);
    assert_eq!(guest.create(1, b"new", 0), Err(EPERM));
    assert_eq!(guest.remove(UNLINK, 1, b"hello.txt"), EPERM);
    assert_eq!(guest.overwrite("hello.txt", b"agent"), Err(EACCES));
}

// spec(PERMISSIONS): In an `ro` or `rw` share, a change that `SHARE` refuses too fails with the error that `SHARE` gives it.
#[test]
fn a_write_to_an_ro_share_fails_read_only_under_a_write_rule() {
    let tree = project("permissions-ro");
    let rules = [("-write:3", ""), ("-read:3", ".env")];
    let mut guest = ruled(direct(&tree.root, Mode::ReadOnly), &rules);
    assert_eq!(guest.create(1, b"new", 0), Err(EROFS));
    assert_eq!(guest.overwrite("other.txt", b"changed"), Err(EROFS));
    assert_eq!(guest.mkdir(1, b"dir"), Err(EROFS));
    let env = guest.walk(".env").unwrap();
    assert_eq!(guest.open(env, O_RDWR), Err(EROFS));
    assert_eq!(guest.open(env, 0), Err(EACCES));
}

// spec(PERMISSIONS): Paths in a share match the way your host's filesystem does, so on macOS, `-read:.env` also covers `.ENV`.
#[test]
fn a_rule_matches_paths_the_way_the_host_filesystem_does() {
    let tree = project("permissions-case");
    fs::write(tree.root.join(".ENV"), "PUBLIC=2").unwrap();
    for root in each_mode(&tree) {
        let mut guest = ruled(root, &[("-read:3", ".env")]);
        assert_eq!(guest.read_file(".env"), Err(EACCES));
        assert_eq!(guest.read_file(".ENV"), Ok(b"PUBLIC=2".to_vec()));
    }

    if !tmpfs_has_casefold() {
        eprintln!("skips the casefold checks: tmpfs has no casefold before Linux 6.13");
        return;
    }
    let mount = tree.base.join("casefold");
    fs::create_dir(&mount).unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .env(MOUNTS, format!("run\n{}", mount.display()))
        .status()
        .unwrap();
    assert!(status.success(), "casefold check failed: {status}");

    let (mine, theirs) = UnixStream::pair().unwrap();
    let mut server = Command::new(env::current_exe().unwrap())
        .env(MOUNTS, format!("confined\n{}", mount.display()))
        .stdin(OwnedFd::from(theirs))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut guest = Guest::over(OwnedFd::from(mine));
    assert_eq!(guest.read_file(".ENV"), Err(EACCES));
    assert_eq!(guest.read_file(".e\u{00ad}nv"), Err(EACCES));
    assert_eq!(guest.read_file("cafe\u{0301}"), Err(EACCES));
    assert_eq!(guest.read_file("other.txt"), Ok(b"other".to_vec()));
    drop(guest);
    assert!(server.wait().unwrap().success());
}

// spec(PERMISSIONS): On vfat, a `-` rule for a path in ASCII also covers a new name that could open as that path, such as `se cret`, which opens as `secret` too when vfat is mounted with `nonumtail`.
// spec(PERMISSIONS): On exFAT, a rule also covers a new name that is its path with dots after it, such as `secret.` for `secret`, because exFAT cuts those dots off.
// spec(PERMISSIONS): There, a `+` rule covers a new name in another case only where letters in ASCII differ, because each drive says for itself which other letters have two cases.
#[test]
fn a_rule_covers_each_new_name_that_vfat_or_exfat_could_open_as_its_path() {
    // Mounting either takes root, so the server takes the filesystem beneath
    // its first share for it.
    let types = [None, Some(VFAT), Some(EXFAT)];
    for (magic, copy) in types
        .into_iter()
        .flat_map(|magic| [(magic, false), (magic, true)])
    {
        let served = match magic {
            Some(VFAT) => "vfat",
            Some(_) => "exfat",
            None => "itself",
        };
        let tree = Tree::new(&format!("permissions-{served}-{copy}"));
        let root = &tree.root;
        for dir in ["there", "only"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        for file in ["there/secret", "other"] {
            fs::write(root.join(file), file).unwrap();
        }
        let mut share = match copy {
            false => direct(root, Mode::ReadWrite),
            true => cow_root(root, &tree.base.join("pending")),
        };
        share.rules = [
            ("-write:3", c"secret"),
            ("-write:4", c"there/secret"),
            ("-read:4", c"above/key"),
            ("-write:3", c"caf\u{00e9}"),
            ("-write:3", c"only"),
            ("+write:4", c"only/free"),
            ("+write:4", c"only/caf\u{00e9}"),
        ]
        .map(|(rule, path)| Rule::read(rule, path.to_owned()).unwrap())
        .into();
        let mut guest = Guest::made(move || {
            share::serve_as(move |_| magic);
            Server::new(vec![share]).unwrap()
        });
        // exFAT only cuts the dots off the end of a name.
        let refused = |name: &[u8]| match magic {
            Some(VFAT) => EACCES,
            Some(_) if name.ends_with(b".") => EACCES,
            _ => 0,
        };
        let there = guest.walk("there").unwrap();
        let names = ["s:0065cret", "se cret", "secret.", "SECRET.."];
        for (dir, name) in [1, there]
            .into_iter()
            .flat_map(|dir| names.map(|name| (dir, name)))
        {
            let step = format!("{name} in {dir}, served as {served}, copy: {copy}");
            let name = name.as_bytes();
            let refused = refused(name);
            for removes in [UNLINK, RMDIR] {
                let made = match removes {
                    UNLINK => guest.create(dir, name, 0).map(drop),
                    _ => guest.mkdir(dir, name).map(drop),
                };
                assert_eq!(made.err().unwrap_or(0), refused, "{step}");
                assert_eq!(guest.remove(removes, dir, name), refused, "{step}");
            }
            assert_eq!(guest.rename(1, b"other", dir, name, 0), refused, "{step}");
            if refused == 0 {
                assert_eq!(guest.rename(dir, name, 1, b"other", 0), 0, "{step}");
            }
        }
        // A name that opens as no rule's path is free.
        guest.create(1, b"secrets", 0).unwrap();
        // A directory can't bring a file to a path that a rule denies.
        for name in [&b"ab ove"[..], b"above."] {
            let moved = guest.rename(1, b"other", 1, name, 0);
            assert_eq!(moved, refused(name), "served as {served}");
            if moved == 0 {
                assert_eq!(guest.rename(1, name, 1, b"other", 0), 0);
            }
        }
        // A letter outside ASCII can have two cases on both.
        let made = guest.create(1, "CAF\u{00c9}".as_bytes(), 0).map(drop);
        let expected = magic.map_or(Ok(()), |_| Err(EACCES));
        assert_eq!(made, expected, "served as {served}");
        // A `+` rule is only for its path, which has more spellings on exFAT.
        let only = guest.walk("only").unwrap();
        for (name, allowed) in [
            ("fr ee", false),
            ("free.", magic == Some(EXFAT)),
            ("FREE", magic == Some(EXFAT)),
            ("CAF\u{00e9}", magic == Some(EXFAT)),
            // exFAT has each of these as another file, or can.
            ("free\u{200c}", false),
            ("free.\u{200c}", false),
            ("cafe\u{0301}", false),
            ("caf\u{00c9}", false),
        ] {
            let made = guest.create(only, name.as_bytes(), 0).map(drop);
            let expected = if allowed { Ok(()) } else { Err(EACCES) };
            assert_eq!(made, expected, "{name:?} served as {served}");
        }
        guest.create(only, b"free", 0).unwrap();
    }
}

// spec(PERMISSIONS): A rule covers its path and everything under it.
// spec(PERMISSIONS): On exFAT, a rule also covers a new name that is its path with dots after it, such as `secret.` for `secret`, because exFAT cuts those dots off.
// spec(PERMISSIONS): In a directory whose names don't match byte for byte, access to a file also fails while `ap` can't tell whether a rule names it, such as once your user can't go through that directory.
#[test]
fn a_rule_holds_while_you_create_or_replace_the_file_that_it_names() {
    let tree = Tree::new("permissions-changed");
    let root = &tree.root;
    let [secret, dotted, other] = ["secret", "secret.", "other"].map(|name| root.join(name));
    let rules = [("-write:3", "secret")];

    // The filesystem beneath has no one file with both names, as exFAT does, so
    // the host changes each.
    let path = secret.clone();
    let mut guest = changed(root, &rules, Some(EXFAT), 1, move || replace(&path));
    let made = guest.create(1, b"secret.", 0).map(drop);
    assert_eq!(made, Err(EACCES), "you create `secret`");

    fs::write(&dotted, "first").unwrap();
    let (path, first) = (secret.clone(), dotted.clone());
    let mut guest = changed(root, &rules, Some(EXFAT), 1, move || {
        // The server holds the file it looked up, so that the filesystem gives
        // it no other number, and no other file the same one.
        let number = |file: fs::Metadata| (file.dev(), file.ino());
        let looked_up = number(first.metadata().unwrap());
        let mut held = fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|fd| fs::metadata(fd.unwrap().path()).ok());
        assert!(held.any(|file| number(file) == looked_up), "it is closed");
        fs::remove_file(&first).unwrap();
        replace(&path);
    });
    let removed = guest.remove(UNLINK, 1, b"secret.");
    assert_eq!(removed, EACCES, "you replace `secret`");

    // exFAT mounted with `keep_last_dots` can have both files. Each is then its
    // own, and the rule is for one of them.
    fs::write(&dotted, "its own").unwrap();
    let mut guest = changed(root, &rules, Some(EXFAT), 0, || {});
    assert_eq!(guest.remove(UNLINK, 1, b"secret"), EACCES);
    assert_eq!(guest.remove(UNLINK, 1, b"secret."), 0);

    // No rule names this file, which the server can tell once you leave it.
    for (times, expected) in [(2, 0), (usize::MAX, EACCES)] {
        replace(&other);
        let path = other.clone();
        let mut guest = changed(root, &rules, Some(EXFAT), times, move || replace(&path));
        let removed = guest.remove(UNLINK, 1, b"other");
        assert_eq!(removed, expected, "you replace `other` {times} times");
    }
}

// spec(PERMISSIONS): On a drive mounted as `msdos`, which cuts each name to 8 bytes and an extension of 3, a rule also covers a new name that is cut to the same name as its path, such as `secret.txt.x` for `secret.txt`.
// spec(PERMISSIONS): There, a `-` rule also covers such a name with a dot before it, such as `.secret` for `secret`, or without the one that its path has, because with `dotsOK=yes` the two can open as one file.
#[test]
fn a_rule_covers_each_new_name_that_msdos_cuts_to_the_name_of_its_path() {
    for copy in [false, true] {
        let tree = Tree::new(&format!("permissions-msdos-{copy}"));
        // Mounting msdos takes root, so the server takes the filesystem
        // beneath its first share for it. Only an empty directory there ignores
        // case, because in any other one the server sees that names don't.
        let root = tree.root.join("drive");
        fs::create_dir(&root).unwrap();
        let share = match copy {
            false => direct(&root, Mode::ReadWrite),
            true => cow_root(&root, &tree.base.join("pending")),
        };
        let rules = [
            ("-write:3", "secret.txt"),
            ("-write:3", "secretlo"),
            ("-write:3", "longername.json"),
            ("-write:3", ".hidden"),
            ("-read:4", "directory/key"),
        ];
        let share = with_rules(share, &rules);
        let mut guest = Guest::made(move || {
            share::serve_as(|_| Some(MSDOS));
            Server::new(vec![share]).unwrap()
        });
        guest.create(1, b"other", 0).unwrap();
        for (name, refused) in [
            (&b"secret.txt.x"[..], true),
            (b"secret.txtlonger", true),
            (b"SECRET.TXT", true),
            (b"secret.tx", false),
            (b"secret", false),
            (b"secretlonger", true),
            (b"secretlo.", true),
            (b"secretlo..x", true),
            (b"secretlo.x", false),
            (b"secretl", false),
            // The rule's own path is cut too.
            (b"longerna.jso", true),
            (b"longernames.json5", true),
            // Mounted with `dotsOK=yes`, msdos can open either as the other.
            (b".secretlo", true),
            (b"hidden", true),
            // msdos keeps a space, which vfat leaves out of a short name.
            (b"secre tlo", false),
        ] {
            let step = format!("{}, copy: {copy}", name.escape_ascii());
            let refused = if refused { EACCES } else { 0 };
            for removes in [UNLINK, RMDIR] {
                let made = match removes {
                    UNLINK => guest.create(1, name, 0).map(drop),
                    _ => guest.mkdir(1, name).map(drop),
                };
                assert_eq!(made.err().unwrap_or(0), refused, "{step}");
                assert_eq!(guest.remove(removes, 1, name), refused, "{step}");
            }
            assert_eq!(guest.rename(1, b"other", 1, name, 0), refused, "{step}");
            if refused == 0 {
                assert_eq!(guest.rename(1, name, 1, b"other", 0), 0, "{step}");
            }
        }
        // A directory can't bring a file to a path that a rule denies.
        let moved = guest.rename(1, b"other", 1, b"director.y.x", 0);
        assert_eq!(moved, 0, "copy: {copy}");
        let moved = guest.rename(1, b"director.y.x", 1, b"directories", 0);
        assert_eq!(moved, EACCES, "copy: {copy}");
    }
    // A `+` rule is for the one file that its path and such a name both are. A
    // dot before one marks another file.
    let tree = Tree::new("permissions-msdos-only");
    fs::create_dir(tree.root.join("only")).unwrap();
    let rules = [
        ("-write:3", "only"),
        ("+write:4", "only/freeform"),
        ("+write:4", "only/.hidden"),
    ];
    let share = with_rules(direct(&tree.root, Mode::ReadWrite), &rules);
    let mut guest = Guest::made(move || {
        share::serve_as(|_| Some(MSDOS));
        Server::new(vec![share]).unwrap()
    });
    let only = guest.walk("only").unwrap();
    for (name, allowed) in [
        (&b"freeforms"[..], true),
        (b"freeform..x", true),
        (b"freefor", false),
        (b"freeform.x", false),
        (b".freeform", false),
        (b"hidden", false),
        (b".hidden.", true),
    ] {
        let made = guest.create(only, name, 0).map(drop);
        let expected = if allowed { Ok(()) } else { Err(EACCES) };
        assert_eq!(made, expected, "{}", name.escape_ascii());
    }
}

// spec(PERMISSIONS): Paths in a share match the way your host's filesystem does, so on macOS, `-read:.env` also covers `.ENV`.
// spec(PERMISSIONS): On vfat, a `-` rule for a path in ASCII also covers a new name that could open as that path, such as `se cret`, which opens as `secret` too when vfat is mounted with `nonumtail`.
// spec(PERMISSIONS): On exFAT, a rule also covers a new name that is its path with dots after it, such as `secret.` for `secret`, because exFAT cuts those dots off.
#[test]
fn a_rule_matches_names_as_each_mount_beneath_a_directory_that_ignores_case_does() {
    let tree = Tree::new("permissions-nested");
    let status = Command::new(env::current_exe().unwrap())
        .env(MOUNTS, format!("nested\n{}", tree.root.display()))
        .status()
        .unwrap();
    assert!(status.success(), "nested mounts check failed: {status}");
}

/// Lets the user who runs the test go through `directory`, or not.
fn set_searchable(directory: &Path, searchable: bool) {
    let mode = if searchable { 0o700 } else { 0 };
    fs::set_permissions(directory, fs::Permissions::from_mode(mode)).unwrap();
}

// spec(PERMISSIONS): In a directory whose names don't match byte for byte, access to a file also fails while `ap` can't tell whether a rule names it, such as once your user can't go through that directory.
#[test]
fn a_directory_that_can_t_be_searched_refuses_only_what_is_in_it() {
    let tree = Tree::new("permissions-unsearchable");
    let [outer, work] = ["outer", "work"].map(|name| tree.root.join(name));
    let locked = outer.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::create_dir_all(work.join("locked")).unwrap();
    for file in ["other", "outer/free", "outer/locked/key", "outer/locked/a"] {
        fs::write(tree.root.join(file), file).unwrap();
    }
    // No file can have so long a name, so this rule keeps none from opening.
    let long = format!("outer/locked/{}", "n".repeat(300));
    let rules = [
        ("-read:5", "outer/locked/key"),
        ("-read:5", &long),
        ("+write:5", "work/locked/free"),
    ];
    // The server compares names as vfat does in every directory, or only in
    // those that it can't search when it starts.
    for (vfat, mode) in [
        (true, Mode::ReadOnly),
        (true, Mode::ReadWrite),
        (false, Mode::ReadOnly),
        (false, Mode::ReadWrite),
    ] {
        let writes = matches!(mode, Mode::ReadWrite);
        let step = format!("vfat: {vfat}, writes: {writes}");
        set_searchable(&locked, vfat);
        set_searchable(&work.join("locked"), vfat);
        let root = with_rules(direct(&tree.root, mode), &rules);
        let mut guest = Guest::made(move || {
            share::serve_as(move |_| vfat.then_some(VFAT));
            Server::new(vec![root]).unwrap()
        });
        set_searchable(&locked, true);
        let [other, free, key, a] = ["other", "outer/free", "outer/locked/key", "outer/locked/a"]
            .map(|path| guest.walk(path).unwrap());
        assert_eq!(guest.open(key, 0), Err(EACCES), "{step}");
        assert!(guest.open(a, 0).is_ok(), "{step}");
        for closed in [&outer, &locked] {
            set_searchable(closed, false);
            let step = format!("{step}, {}", closed.display());
            assert_eq!(guest.open(key, 0), Err(EACCES), "{step}");
            // The server can't tell that `a` isn't another name of `key`.
            assert_eq!(guest.open(a, 0), Err(EACCES), "{step}");
            assert!(guest.open(other, 0).is_ok(), "{step}");
            if closed == &locked {
                assert!(guest.open(free, 0).is_ok(), "{step}");
            }
            set_searchable(closed, true);
        }
        assert!(guest.open(a, 0).is_ok(), "{step}");
        if writes {
            // No rule denies anything beneath `work`, so it can move,
            // whichever directory in it can't be searched.
            for closed in [&work.join("locked"), &work] {
                set_searchable(closed, false);
                let step = format!("{step}, {}", closed.display());
                assert_eq!(guest.rename(1, b"work", 1, b"moved", 0), 0, "{step}");
                assert_eq!(guest.rename(1, b"moved", 1, b"work", 0), 0, "{step}");
            }
            set_searchable(&work, true);
        }
        set_searchable(&work.join("locked"), true);
    }
}

// spec(PERMISSIONS): In a directory that your user can't go through when the run starts, a `-` rule for a path in ASCII also covers a new name, or a file with more than one hard link, that could open as that path on another filesystem, such as `.ENV` for `.env`.
// spec(PERMISSIONS): There, a `+` rule covers a new name only as its path spells it.
#[test]
fn a_rule_covers_each_case_of_a_new_name_in_a_directory_closed_at_the_start() {
    for closed in [false, true] {
        let tree = Tree::new(&format!("permissions-closed-{closed}"));
        let outer = tree.root.join("outer");
        for dir in ["in", "only"] {
            fs::create_dir_all(outer.join(dir)).unwrap();
        }
        for file in ["kept", "KEPT", "linked", "only-LINKED"] {
            fs::write(outer.join(file), file).unwrap();
        }
        fs::hard_link(outer.join("linked"), outer.join("other")).unwrap();
        fs::hard_link(outer.join("only-LINKED"), outer.join("LINKED")).unwrap();
        set_searchable(&outer, !closed);
        let rules = [
            ("-write:4", "outer/.env"),
            ("-write:4", "outer/kept"),
            ("-write:4", "outer/secret"),
            ("-write:5", "outer/in/.env"),
            ("-write:5", "outer/in/secret"),
            ("-read:4", "outer/linked"),
            ("-write:4", "outer/only"),
            ("+write:5", "outer/only/free"),
        ];
        let mut guest = ruled(direct(&tree.root, Mode::ReadWrite), &rules);
        set_searchable(&outer, true);
        let refused = if closed { Err(EACCES) } else { Ok(()) };
        for path in ["outer", "outer/in"] {
            let directory = guest.walk(path).unwrap();
            let step = format!("{path}, closed: {closed}");
            let mut made = |name| guest.create(directory, name, 0).map(drop);
            assert_eq!(made(b".env"), Err(EACCES), "{step}");
            assert_eq!(made(b".ENV"), refused, "{step}");
            assert_eq!(made(b"se cret"), refused, "{step}");
            // Only msdos opens this one as `secret`.
            assert_eq!(made(b"secret..x"), refused, "{step}");
            assert_eq!(made(b"secrets"), Ok(()), "{step}");
        }
        // A `+` rule is for its own spelling alone.
        let only = guest.walk("outer/only").unwrap();
        assert_eq!(guest.create(only, b"FREE", 0).map(drop), Err(EACCES));
        assert_eq!(guest.create(only, b"free", 0).map(drop), Ok(()));
        // The server can't tell which names a file with hard links has.
        assert_eq!(guest.read_file("outer/linked"), Err(EACCES));
        assert_eq!(guest.read_file("outer/LINKED").map(drop), refused);
        // Two files with one name each are never one.
        assert_eq!(guest.overwrite("outer/kept", b"new"), Err(EACCES));
        assert_eq!(guest.overwrite("outer/KEPT", b"new"), Ok(()));
        drop(guest);

        // The same holds beneath a directory that ignores case.
        set_searchable(&outer, !closed);
        let share = with_rules(direct(&tree.root, Mode::ReadWrite), &rules);
        let mut guest = Guest::made(move || {
            share::serve_as(|_| Some(EXFAT));
            Server::new(vec![share]).unwrap()
        });
        set_searchable(&outer, true);
        let directory = guest.walk("outer").unwrap();
        let made = guest.create(directory, b"sec ret", 0).map(drop);
        assert_eq!(made, refused, "on exFAT, closed: {closed}");
    }
}

// spec(PERMISSIONS): The same holds in a directory that your user can go through but not list when the run starts, unless the filesystem's type, or what a rule names there, shows whether case matters.
// spec(PERMISSIONS): `ap` treats a directory beneath one of these, on the same filesystem, as it treats that one.
// spec(PERMISSIONS): In each, a `-` rule for a path outside ASCII also covers a name that could open as that path in the same way, such as `CAFÉ` for `café`.
#[test]
fn a_rule_covers_each_case_of_a_new_name_in_a_directory_that_can_t_be_listed() {
    for (mode, shown) in [(0o311, false), (0o311, true), (0, false)] {
        let step = format!("mode: {mode:o}, shown: {shown}");
        let tree = Tree::new(&format!("permissions-unlisted-{mode:o}-{shown}"));
        let blind = tree.root.join("blind");
        fs::create_dir_all(blind.join("1")).unwrap();
        // `ap` tells by letters in ASCII alone, which the first two don't have.
        for file in ["\u{00e9}", "\u{00c9}", "KEPT", "LINKED", "TH\u{00c9}"] {
            fs::write(blind.join(file), file).unwrap();
        }
        for file in ["LINKED", "TH\u{00c9}"] {
            fs::hard_link(blind.join(file), tree.root.join(file)).unwrap();
        }
        if shown {
            fs::write(blind.join("kept"), "kept").unwrap();
        }
        let set_mode = |mode| fs::set_permissions(&blind, fs::Permissions::from_mode(mode));
        set_mode(mode).unwrap();
        let rules = [
            ("-read:4", "blind/\u{00e9}"),
            ("-read:4", "blind/kept"),
            ("-read:4", "blind/linked"),
            ("-read:4", "blind/th\u{00e9}"),
            ("-write:4", "blind/.env"),
            ("-write:4", "blind/secret"),
            ("-write:4", "blind/caf\u{00e9}"),
            ("-write:5", "blind/1/.env"),
            ("-write:5", "blind/1/caf\u{00e9}"),
        ];
        let mut guest = ruled(direct(&tree.root, Mode::ReadWrite), &rules);
        set_mode(0o311).unwrap();
        // Two files whose names differ only in case have their own rules.
        assert_eq!(guest.read_file("blind/\u{00e9}"), Err(EACCES), "{step}");
        let refused = if shown { Ok(()) } else { Err(EACCES) };
        for (file, expected) in [
            ("\u{00c9}", Ok(())),
            ("KEPT", Ok(())),
            ("LINKED", refused),
            ("TH\u{00c9}", refused),
        ] {
            let read = guest.read_file(&format!("blind/{file}")).map(drop);
            assert_eq!(read, expected, "{file}, {step}");
        }
        for (directory, name, expected) in [
            ("blind", ".env", Err(EACCES)),
            ("blind", ".ENV", refused),
            ("blind", "se cret", refused),
            ("blind", "caf\u{00e9}", Err(EACCES)),
            ("blind", "CAF\u{00c9}", refused),
            ("blind", "other", Ok(())),
            ("blind/1", ".env", Err(EACCES)),
            ("blind/1", ".ENV", refused),
            ("blind/1", "CAF\u{00c9}", refused),
            ("blind/1", "other", Ok(())),
        ] {
            let directory = guest.walk(directory).unwrap();
            let made = guest.create(directory, name.as_bytes(), 0).map(drop);
            assert_eq!(made, expected, "{name}, {step}");
        }
        drop(guest);
        set_mode(0o700).unwrap();
    }

    // A `+` rule is for its own spelling alone, unless the type of the
    // filesystem says that case doesn't matter. The share is the directory
    // itself, so the server learns nothing from one above it.
    for magic in [None, Some(EXFAT), Some(VFAT)] {
        let tree = Tree::new(&format!("permissions-unlisted-{magic:?}"));
        let rules = [("-write:3", ""), ("+write:4", "free")];
        let share = with_rules(direct(&tree.root, Mode::ReadWrite), &rules);
        let set_mode = |mode| fs::set_permissions(&tree.root, fs::Permissions::from_mode(mode));
        set_mode(0o311).unwrap();
        let mut guest = Guest::made(move || {
            share::serve_as(move |_| magic);
            Server::new(vec![share]).unwrap()
        });
        let made = guest.create(1, b"FREE", 0).map(drop);
        let expected = magic.map(drop).ok_or(EACCES);
        assert_eq!(made, expected, "served as {magic:?}");
        guest.create(1, b"free", 0).unwrap();
        drop(guest);
        set_mode(0o700).unwrap();
    }
}

/// A guest of the kept state in `dir`, with `rules`.
fn kept(dir: &Path, mode: Mode, rules: &[(&str, &str)]) -> Guest {
    ruled(direct(dir, mode), rules)
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
#[test]
fn a_rule_holds_in_a_share_of_kept_state_and_in_the_next_run_s() {
    let dir = state("permissions-kept");
    let run = state("permissions-kept-run");
    // The second time, only `secret` is a name the share keeps.
    let names = || Names::new(vec![c"secret".into()], File::open(&*run).unwrap().into());
    for names in [None, Some(names)] {
        let _ = fs::remove_dir_all(dir.join("tree"));
        let _ = fs::remove_file(dir.join("records"));
        for again in [false, true] {
            let mode = match &names {
                None => Mode::State,
                Some(names) => {
                    fs::remove_dir_all(&*run).unwrap();
                    fs::create_dir(&*run).unwrap();
                    Mode::Names(names().unwrap())
                }
            };
            let rules = [("-read:3", "secret"), ("-write:3", "fixed")];
            let mut guest = kept(&dir, mode, &rules);
            if !again {
                let (_, handle) = guest.create(1, b"new", 0).unwrap();
                guest.release(handle);
                let node = guest.mknod(1, b"secret", S_IFREG | 0o600, 0).unwrap();
                let handle = guest.open(node, O_WRONLY).unwrap();
                assert_eq!(guest.write(handle, 0, b"key"), Ok(3));
                guest.release(handle);
                assert_eq!(guest.open(node, 0), Err(EACCES));
                assert_eq!(guest.rename(1, b"new", 1, b"fixed", 0), EACCES);
            }
            assert_eq!(guest.read_file("secret"), Err(EACCES));
            assert_eq!(guest.rename(1, b"secret", 1, b"moved", 0), EACCES);
            assert_eq!(guest.create(1, b"fixed", 0), Err(EACCES));
            assert_eq!(guest.mkdir(1, b"fixed"), Err(EACCES));
        }
    }
}

/// The home of the overlay these serve is in `upper`, and overlayfs works in
/// `work`, as the guest's kernel does: it makes each thing in `work`, and
/// renames it into place.
struct Overlay {
    guest: Guest,
    upper: u64,
    work: u64,
}

impl Overlay {
    fn new(dir: &Path, rules: &[(&str, &str)]) -> Self {
        let mut guest = kept(dir, Mode::Overlay(c"work".into()), rules);
        let mut at = |name: &[u8]| guest.mkdir(1, name).unwrap();
        let (upper, work) = (at(b"upper"), at(b"work"));
        Self { guest, upper, work }
    }

    /// Makes a file in `work`, and returns its node.
    fn file(&mut self, name: &[u8]) -> u64 {
        let (node, handle) = self.guest.create(self.work, name, 0).unwrap();
        assert_eq!(self.guest.write(handle, 0, b"copy"), Ok(4));
        self.guest.release(handle);
        node
    }

    fn whiteout(&mut self, parent: u64, name: &[u8]) {
        self.guest.mknod(parent, name, S_IFCHR, 0).unwrap();
    }

    /// Renames `name` in `work` to `new` in `to`.
    fn place(&mut self, name: &[u8], to: u64, new: &[u8], flags: u32) -> i32 {
        self.guest.rename(self.work, name, to, new, flags)
    }
}

// spec(PERMISSIONS): `PERMISSIONS` decides which files in shares and in persisted state the agent can read and write.
#[test]
fn overlayfs_puts_in_its_upper_layer_what_the_rules_let_the_agent_change() {
    let dir = state("permissions-overlay");
    let rules = [
        ("-write:3", "upper/fixed"),
        ("+write:4", "upper/fixed/open"),
        ("-write:4", "upper/repo/.github"),
        ("-write:3", "upper/empty"),
    ];
    let mut overlay = Overlay::new(&dir, &rules);
    let (upper, work) = (overlay.upper, overlay.work);

    // A copy of a lower directory changes nothing the guest sees, so a rule
    // for it, or for a path beneath it, allows it.
    for name in [&b"repo"[..], b"fixed", b"empty"] {
        overlay.guest.mkdir(work, b"#1").unwrap();
        assert_eq!(overlay.place(b"#1", upper, name, 0), 0);
    }
    let repo = overlay.guest.walk("upper/repo").unwrap();
    let fixed = overlay.guest.walk("upper/fixed").unwrap();
    // Overlayfs marks each, and can't set anything else on a denied one.
    let impure = b"trusted.overlay.impure";
    assert_eq!(overlay.guest.setxattr(fixed, impure, b"y", 0), 0);
    let opaque = b"trusted.overlay.opaque";
    assert_eq!(overlay.guest.setxattr(fixed, opaque, b"y", 0), EACCES);
    assert_eq!(overlay.guest.setxattr(fixed, b"user.a", b"y", 0), EACCES);

    // A copy of a file, or a new one, lands where the rules allow writing.
    overlay.file(b"#2");
    assert_eq!(overlay.place(b"#2", repo, b".github", 0), EACCES);
    assert_eq!(overlay.place(b"#2", fixed, b"shut", 0), EACCES);
    assert_eq!(overlay.place(b"#2", fixed, b"open", 0), 0);
    overlay.file(b"#3");
    assert_eq!(overlay.place(b"#3", repo, b"README", 0), 0);
    // So does the whiteout of a removed one.
    overlay.whiteout(work, b"#4");
    assert_eq!(overlay.place(b"#4", fixed, b"shut", 0), EACCES);
    assert_eq!(overlay.place(b"#4", repo, b"README", 0), 0);

    // A directory made where one was removed trades places with its
    // whiteout, and one removed with a new whiteout.
    overlay.whiteout(repo, b"gone");
    overlay.guest.mkdir(work, b"#5").unwrap();
    for name in [&b"fixed"[..], b"empty"] {
        assert_eq!(overlay.place(b"#5", upper, name, RENAME_EXCHANGE), EACCES);
    }
    assert_eq!(overlay.place(b"#5", repo, b"gone", RENAME_EXCHANGE), 0);
    let gone = overlay.guest.walk("upper/repo/gone").unwrap();
    overlay.whiteout(gone, b"old");
    assert_eq!(overlay.place(b"#5", repo, b"gone", RENAME_EXCHANGE), 0);

    // A directory that holds something, a symlink, and one over a whiteout
    // could each put a file where a rule denies it.
    let full = overlay.guest.mkdir(work, b"#6").unwrap();
    overlay.guest.mkdir(full, b".github").unwrap();
    assert_eq!(overlay.guest.remove(UNLINK, repo, b"README"), 0);
    assert_eq!(overlay.guest.remove(UNLINK, repo, b"gone"), 0);
    assert_eq!(overlay.guest.remove(RMDIR, upper, b"repo"), 0);
    assert_eq!(overlay.place(b"#6", upper, b"repo", 0), EACCES);
    overlay.guest.symlink(work, b"#7", b"elsewhere").unwrap();
    assert_eq!(overlay.place(b"#7", upper, b"repo", 0), EACCES);
    assert_eq!(overlay.place(b"#7", upper, b"other", 0), 0);
    // The agent's own renames are in the upper layer alone.
    overlay.guest.mkdir(upper, b"mine").unwrap();
    let renamed = overlay.guest.rename(upper, b"mine", upper, b"repo", 0);
    assert_eq!(renamed, EACCES);
}

/// A node keeps its rules' path as overlayfs moves it, so a file that it
/// made in `work` is read only where the rules allow reading its place.
#[test]
fn a_node_that_overlayfs_moves_has_the_rules_of_its_new_path() {
    let dir = state("permissions-overlay-moved");
    let rules = [("-read:3", "upper/key"), ("-write:3", "upper/fixed")];
    let mut overlay = Overlay::new(&dir, &rules);
    let (upper, work) = (overlay.upper, overlay.work);
    let key = overlay.file(b"#1");
    assert!(overlay.guest.open(key, 0).is_ok());
    assert_eq!(overlay.place(b"#1", upper, b"key", 0), 0);
    assert_eq!(overlay.guest.open(key, 0), Err(EACCES));
    // One beneath a directory that moves, too.
    let copy = overlay.guest.mkdir(work, b"#2").unwrap();
    assert_eq!(overlay.place(b"#2", upper, b"fixed", 0), 0);
    assert_eq!(overlay.guest.create(copy, b"new", 0), Err(EACCES));
    // One that trades places leaves its rules behind.
    let old = overlay.guest.mkdir(upper, b"old").unwrap();
    let new = overlay.guest.mkdir(work, b"#3").unwrap();
    assert_eq!(overlay.place(b"#3", upper, b"old", RENAME_EXCHANGE), 0);
    let mut in_work = |node, name: &[u8]| overlay.guest.create(node, name, 0).map(drop);
    assert_eq!(in_work(old, b"a"), Ok(()));
    assert_eq!(in_work(new, b"b"), Ok(()));
    assert_eq!(overlay.guest.remove(UNLINK, old, b"a"), 0);
    assert_eq!(overlay.guest.walk("work/#3").unwrap(), old);

    // However few names the rules' own paths have.
    let dir = state("permissions-overlay-moved-shallow");
    let mut overlay = Overlay::new(&dir, &[("-read:2", "upper")]);
    let key = overlay.file(b"#1");
    assert!(overlay.guest.open(key, 0).is_ok());
    assert_eq!(overlay.place(b"#1", overlay.upper, b"key", 0), 0);
    assert_eq!(overlay.guest.open(key, 0), Err(EACCES));
}

// spec(PERMISSIONS): In persisted state, the rules don't bind how `ap` sets the run up before the harness starts, so a rule that stops the harness from writing its own state doesn't stop the run from starting.
#[test]
fn no_rule_binds_the_init_in_kept_state_until_another_process_asks() {
    let dir = state("permissions-init");
    let tree = project("permissions-init-tree");
    let rules = |mut root: Root| {
        root.rules = vec![Rule::read("-write:0", c"".into()).unwrap()];
        root
    };
    let shares = vec![
        rules(direct(&dir, Mode::State)),
        rules(cow_root(&tree.root, &tree.base.join("pending"))),
    ];
    let mut guest = Guest::made(move || Server::new(shares).unwrap());
    let mkdir = |guest: &mut Guest, pid, share, name: &[u8]| {
        guest.pid = pid;
        let body = [&0o755u32.to_le_bytes()[..], &[0; 4], &named(name)].concat();
        guest.call_share(share, MKDIR, 1, &body).0
    };
    assert_eq!(mkdir(&mut guest, 1, 0, b"set-up"), 0);
    // Your own files are never the init's to change.
    assert_eq!(mkdir(&mut guest, 1, 1, b"set-up"), EACCES);
    // A request that names no process ends nothing.
    assert_eq!(mkdir(&mut guest, 0, 0, b"kernel"), EACCES);
    assert_eq!(mkdir(&mut guest, 1, 0, b"more"), 0);
    // Another process, in any share, ends it for good.
    assert_eq!(mkdir(&mut guest, 2, 1, b"agent"), EACCES);
    assert_eq!(mkdir(&mut guest, 1, 0, b"late"), EACCES);
    assert_eq!(mkdir(&mut guest, 2, 0, b"agent"), EACCES);
}
