//! The share server's `PERMISSIONS` rules, against the device's own relay in
//! this process: each request is a FUSE request as a guest's kernel would
//! send it, and the rules are ones `ap run` gives a share.

#![cfg(target_os = "linux")]

mod guest;

use guest::*;
use share::{Mode, Root, Rule};
use std::ffi::CString;
use std::fs::{self, File};
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::path::Path;

/// A guest of `root`, with `rules`, each a [`Rule::argument`] and a path
/// beneath the root.
fn ruled(mut root: Root, rules: &[(&str, &str)]) -> Guest {
    root.rules = (rules.iter())
        .map(|(argument, path)| Rule::read(argument, CString::new(*path).unwrap()).unwrap())
        .collect();
    Guest::serving(root)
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

// spec(SHARE): [`PERMISSIONS`](#permissions) can protect specific files.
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
#[test]
fn the_rule_for_the_longest_path_wins_and_a_tie_denies() {
    let tree = project("permissions-specific");
    let rules = [
        ("-write:2", ""),
        ("+write:3", "docs"),
        ("-write:4", "docs/locked"),
        ("+read:3", "notes"),
        ("-read:3", "notes"),
    ];
    let mut guest = ruled(direct(&tree.root, Mode::ReadWrite), &rules);
    let docs = guest.walk("docs").unwrap();
    let locked = guest.walk("docs/locked").unwrap();
    assert_eq!(guest.create(1, b"top", 0), Err(EACCES));
    let (_, handle) = guest.create(docs, b"page", 0).unwrap();
    guest.release(handle);
    assert_eq!(guest.create(locked, b"page", 0), Err(EACCES));
    assert_eq!(guest.read_file("notes/a"), Err(EACCES));
    drop(guest);
    // Two rules that cover the whole share: the one for the longer guest
    // path wins.
    let rules = [("-write:1", ""), ("+write:2", "")];
    let mut guest = ruled(direct(&tree.root, Mode::ReadWrite), &rules);
    let (_, handle) = guest.create(1, b"top", 0).unwrap();
    guest.release(handle);
    drop(guest);
    let rules = [("+write:1", ""), ("-write:2", "")];
    let mut guest = ruled(direct(&tree.root, Mode::ReadWrite), &rules);
    assert_eq!(guest.create(1, b"second", 0), Err(EACCES));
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

// spec(PERMISSIONS): Renaming or hard-linking a denied path fails too.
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

// spec(PERMISSIONS): So does renaming a directory above it, or creating a symlink at it or above it, because the file would otherwise leave its rule behind.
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

// spec(PERMISSIONS): Renaming or hard-linking a file to a denied path, or to a path above one, fails as well.
// spec(PERMISSIONS): A path counts as denied here whether a `read` rule or a `write` rule denies it.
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

/// A write to an `ro` share fails with SHARE's read-only error, even where a
/// rule denies it too.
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
