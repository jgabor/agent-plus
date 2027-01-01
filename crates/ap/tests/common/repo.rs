//! Repositories for the tests of a branch import. The host's `git` builds
//! your repository and the agent's, and is the oracle for what lands. A
//! run's pending directory gets the agent's `.git` the way the share
//! server writes it: a copy of yours, but its objects, made when the run
//! starts, and each file the agent's git wrote since, in the tree, with a
//! record.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// `git -C dir`, with no config but its defaults, and one identity.
pub fn git(dir: &Path) -> Command {
    let mut git = Command::new("git");
    git.arg("-C")
        .arg(dir)
        .args(["-c", "init.defaultBranch=main"])
        // No git in the background, which could change a `.git` while a
        // test reads it.
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // No ignore or attributes file from your home or the system, which
        // git reads even with no config. Git finds none under `/dev/null`,
        // and says nothing.
        .env("HOME", "/dev/null")
        .env("XDG_CONFIG_HOME", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.com")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.com")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
    git
}

/// Runs `git -C dir` with `args`, which must succeed, and returns what it
/// printed, trimmed.
pub fn run(dir: &Path, args: &[&str]) -> String {
    let output = git(dir).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Runs `git -C dir` with `args` and `input` on its standard input, which
/// must succeed, and returns what it printed, trimmed.
pub fn run_with(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut git = git(dir);
    git.args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = git.stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    // Git may print before it reads everything, so its output is read
    // while this writes.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Commits `path` in the repository `dir`, without writing it, as a tree
/// for each of `twice`, above one that holds `README` from `HEAD` as `f`.
/// Each holds the tree below it twice, as `a` and `b`, where `twice` says
/// so, from the bottom up, and once, as `a`, where it doesn't. Host `git`
/// writes the trees, in one `git mktree`.
pub fn commit_stacked(dir: &Path, path: &str, twice: impl IntoIterator<Item = bool>) {
    let readme = run(dir, &["rev-parse", "HEAD:README"]);
    let readme = git::Id::from_hex(&readme).unwrap();
    let mut entries = vec![entry(0o100644, b"f", readme)];
    let mut text = format!("100644 blob {readme}\tf\n\n");
    let mut tree = git::Object::tree(entries).id();
    for twice in twice {
        entries = vec![entry(0o40000, b"a", tree)];
        text.push_str(&format!("040000 tree {tree}\ta\n"));
        if twice {
            entries.push(entry(0o40000, b"b", tree));
            text.push_str(&format!("040000 tree {tree}\tb\n"));
        }
        text.push('\n');
        tree = git::Object::tree(entries).id();
    }
    let written = run_with(dir, &["mktree", "--batch"], text.as_bytes());
    assert_eq!(written.lines().last(), Some(&*tree.to_string()));
    commit_beside(dir, path, &tree.to_string());
}

/// Commits `path` in the repository `dir`, without writing it, as a tree
/// for each of `widths`, from the bottom up, that names the one below it
/// that many times, each with a name one byte long. The bottom one holds
/// `README` from `HEAD` as many times as the first width says.
pub fn commit_wide(dir: &Path, path: &str, widths: &[usize]) {
    commit_wide_of(dir, path, widths, "");
}

/// Commits `path` as [`commit_wide`] does, where the name of each file ends in
/// `suffix`.
pub fn commit_wide_of(dir: &Path, path: &str, widths: &[usize], mut suffix: &str) {
    let names = (b'0'..=b'9').chain(b'A'..=b'Z').chain(b'a'..=b'z');
    let names: Vec<char> = names.map(char::from).collect();
    let mut kind = "100644 blob";
    let mut id = run(dir, &["rev-parse", "HEAD:README"]);
    for &width in widths {
        let text: String = (names[..width].iter())
            .map(|name| format!("{kind} {id}\t{name}{suffix}\n"))
            .collect();
        id = run_with(dir, &["mktree"], text.as_bytes());
        kind = "040000 tree";
        suffix = "";
    }
    commit_beside(dir, path, &id);
}

/// Commits a tree in the repository `dir` that holds `README` from `HEAD`,
/// and the tree of `HEAD` named `name`, which may be one that `git mktree`
/// refuses, such as an empty one. Host `git` writes it.
pub fn commit_named(dir: &Path, name: &[u8]) {
    let id = |rev| git::Id::from_hex(&run(dir, &["rev-parse", rev])).unwrap();
    let tree = git::Object::tree(vec![
        entry(0o100644, b"README", id("HEAD:README")),
        entry(0o40000, name, id("HEAD^{tree}")),
    ]);
    let args = ["hash-object", "-t", "tree", "-w", "--literally", "--stdin"];
    let written = run_with(dir, &args, &tree.data);
    assert_eq!(written, tree.id().to_string());
    commit_tree(dir, &written, "named");
}

/// Commits `path` in the repository `dir` after its `HEAD`, as `size` zero
/// bytes, and returns the name of its blob. Git writes the blob loose if
/// `loose`, and to a pack of its own otherwise. The file is sparse, so it
/// costs almost nothing on disk, and git compresses its blob about 1000 to
/// 1.
pub fn commit_zeros(dir: &Path, path: &str, size: u64, loose: bool) -> String {
    fs::File::create(dir.join(path))
        .unwrap()
        .set_len(size)
        .unwrap();
    // Git writes a blob larger than this to a pack of its own.
    let threshold = format!("core.bigFileThreshold={}", if loose { size } else { 1 });
    run(dir, &["-c", &threshold, "add", path]);
    run(dir, &["commit", "-q", "-m", path]);
    let blob = run(dir, &["rev-parse", &format!("HEAD:{path}")]);
    let held = dir.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
    assert_eq!(held.exists(), loose);
    blob
}

/// Commits each path of each of `chains` in the repository `dir` after its
/// `HEAD`, beside `<path>.base` for the first path of each chain, as 64 KiB.
/// The first path of a chain is `size` bytes, each next one 64 KiB more,
/// and all of a chain is one byte: 0 for the first chain, 1 for the next,
/// and so on. A pack of their own holds each base whole, and each path's
/// blob as a delta against the one before it, or its base, that copies it
/// 64 KiB at a time, so that the pack is a few KiB whatever `size` is, and
/// git inflates a blob only when it resolves its delta. `size` is a whole
/// number of 64 KiB, more than one.
pub fn commit_deltas(dir: &Path, chains: &[&[&str]], size: u64) {
    const BASE: u64 = 64 << 10;
    assert!(size > BASE && size.is_multiple_of(BASE));
    let count: usize = chains.iter().map(|chain| 1 + chain.len()).sum();
    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend_from_slice(&(count as u32).to_be_bytes());
    let mut bases = Vec::new();
    for (byte, chain) in chains.iter().enumerate() {
        let base = vec![byte as u8; BASE as usize];
        let mut header = format!("blob {BASE}\0").into_bytes();
        header.extend_from_slice(&base);
        bases.push(sha1_smol::Sha1::from(&header).digest().to_string());
        let mut at = pack.len();
        pack_entry(&mut pack, 3, &[], &base);
        let mut from = BASE;
        for to in (0..chain.len() as u64).map(|step| size + step * BASE) {
            let mut delta = delta_sizes(from, to);
            // Each copy of offset 0 and length 0, which means 64 KiB.
            delta.resize(delta.len() + (to / BASE) as usize, 0x80);
            // The delta's base is this far back, in git's offset encoding.
            let mut back = pack.len() - at;
            let mut ofs = vec![back as u8 & 0x7f];
            while back >= 0x80 {
                back = (back >> 7) - 1;
                ofs.push(0x80 | (back as u8 & 0x7f));
            }
            ofs.reverse();
            at = pack.len();
            pack_entry(&mut pack, 6, &ofs, &delta);
            from = to;
        }
    }
    let trailer = sha1_smol::Sha1::from(&pack).digest().bytes();
    pack.extend_from_slice(&trailer);
    // In one thread, so that it holds one blob at a time.
    run_with(dir, &["index-pack", "--threads=1", "--stdin"], &pack);

    let listing = run(
        dir,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(deltabase)",
        ],
    );
    let mut root = run(dir, &["ls-tree", "HEAD"]);
    for (chain, base) in chains.iter().zip(bases) {
        root += &format!("\n100644 blob {base}\t{}.base", chain[0]);
        let mut before = base;
        for path in chain.iter() {
            let wanted = format!(" {before}");
            let found = listing.lines().find(|line| line.ends_with(&wanted));
            before = found.unwrap().split(' ').next().unwrap().to_string();
            root += &format!("\n100644 blob {before}\t{path}");
        }
    }
    let root = run_with(dir, &["mktree"], root.as_bytes());
    commit_tree(dir, &root, &chains.concat().join(" "));
}

/// Commits `path` in the repository `dir` after its `HEAD`, as the first of
/// `levels` trees, without writing it. Each is about `copies` times 64 KiB.
/// It names the blob `blob`, which `dir` may not have, 2730 times for each
/// copy, and then the next tree. A pack of their own holds each as a delta
/// that copies one small tree, so that the pack is a few KiB.
pub fn commit_nested(dir: &Path, path: &str, levels: u32, copies: usize, blob: &str) {
    // Less than 64 KiB of the shortest entries with a name.
    const ENTRIES: usize = 2730;
    let mut named = b"1 a\0".to_vec();
    named.extend(git::Id::from_hex(blob).unwrap().0);
    let base = git::Object {
        kind: git::Kind::Tree,
        data: named.repeat(ENTRIES),
    };
    let [low, high] = (base.data.len() as u16).to_le_bytes();
    let ops = [0xb0, low, high].repeat(copies);
    let last = |id| git::Object::tree(vec![entry(0o40000, b"b", id)]).data;
    let size = copies * base.data.len() + last(base.id()).len();
    // Each tree starts with the same entries, which are hashed once.
    let mut same = sha1_smol::Sha1::new();
    same.update(format!("tree {size}\0").as_bytes());
    (0..copies).for_each(|_| same.update(&base.data));

    let mut pack = b"PACK\0\0\0\x02".to_vec();
    pack.extend((levels + 1).to_be_bytes());
    pack_entry(&mut pack, 2, &[], &base.data);
    let mut tree = base.id();
    for _ in 0..levels {
        let last = last(tree);
        let mut delta = delta_sizes(base.data.len() as u64, size as u64);
        delta.extend(&ops);
        delta.push(last.len() as u8);
        delta.extend(&last);
        pack_entry(&mut pack, 7, &base.id().0, &delta);
        let mut hash = same.clone();
        hash.update(&last);
        tree = git::Id(hash.digest().bytes());
    }
    let trailer = sha1_smol::Sha1::from(&pack).digest().bytes();
    pack.extend(trailer);
    // In one thread, so that it holds one tree at a time.
    run_with(dir, &["index-pack", "--threads=1", "--stdin"], &pack);

    commit_beside(dir, path, &tree.to_string());
}

/// The start of a delta: the sizes of its base and its result.
fn delta_sizes(from: u64, to: u64) -> Vec<u8> {
    let mut delta = Vec::new();
    for mut value in [from, to] {
        while value >= 0x80 {
            delta.push(0x80 | value as u8);
            value >>= 7;
        }
        delta.push(value as u8);
    }
    delta
}

/// Adds an entry of `kind` to `pack`: its header, `base`, and `data`
/// compressed.
fn pack_entry(pack: &mut Vec<u8>, kind: u8, base: &[u8], data: &[u8]) {
    let mut size = data.len();
    let mut byte = (kind << 4) | (size & 0x0f) as u8;
    size >>= 4;
    while size > 0 {
        pack.push(0x80 | byte);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    pack.push(byte);
    pack.extend_from_slice(base);
    pack.extend(miniz_oxide::deflate::compress_to_vec_zlib(data, 6));
}

fn entry(mode: u32, name: &[u8], id: git::Id) -> git::TreeEntry {
    git::TreeEntry {
        mode,
        name: name.to_vec(),
        id,
    }
}

/// Commits `tree` at `path` in the repository `dir`, beside what its `HEAD`
/// holds.
fn commit_beside(dir: &Path, path: &str, tree: &str) {
    let listing = run(dir, &["ls-tree", "HEAD"]);
    let root = format!("{listing}\n040000 tree {tree}\t{path}\n");
    let root = run_with(dir, &["mktree"], root.as_bytes());
    commit_tree(dir, &root, path);
}

/// Commits `tree` in the repository `dir` after its `HEAD`, which then
/// names the commit.
pub fn commit_tree(dir: &Path, tree: &str, message: &str) {
    let commit = run(dir, &["commit-tree", tree, "-p", "HEAD", "-m", message]);
    run(dir, &["update-ref", "HEAD", &commit]);
}

/// What `limit` limits. The type of libc's own names for these isn't the
/// same on each platform.
enum Resource {
    Cpu,
    Memory,
    Files,
    FileSize,
}

/// Limits the CPU time of the process `command` starts to `seconds`, past
/// which the kernel kills it.
pub fn limit_cpu(command: &mut Command, seconds: u64) {
    limit(command, Resource::Cpu, seconds);
}

/// Limits a command's address space to `bytes`, so that it can't allocate
/// the length of a sparse file.
pub fn limit_memory(command: &mut Command, bytes: u64) {
    limit(command, Resource::Memory, bytes);
}

/// Limits how many files a command can have open at once to `files`.
pub fn limit_files(command: &mut Command, files: u64) {
    limit(command, Resource::Files, files);
}

/// Limits how long a file a command can write to `bytes`, past which the
/// kernel kills it.
pub fn limit_file_size(command: &mut Command, bytes: u64) {
    limit(command, Resource::FileSize, bytes);
}

fn limit(command: &mut Command, resource: Resource, most: u64) {
    let resource = match resource {
        Resource::Cpu => libc::RLIMIT_CPU,
        Resource::Memory => libc::RLIMIT_AS,
        Resource::Files => libc::RLIMIT_NOFILE,
        Resource::FileSize => libc::RLIMIT_FSIZE,
    };
    // SAFETY: `setrlimit` is async-signal-safe, and touches nothing but the
    // child.
    unsafe {
        command.pre_exec(move || {
            let limit = libc::rlimit {
                rlim_cur: most,
                rlim_max: most,
            };
            match libc::setrlimit(resource, &limit) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            }
        });
    }
}

/// `command` under `strace` with `options`, which writes to `trace`. It has
/// only the environment that `command` sets, and the `PATH` of the tests.
pub fn strace(command: &Command, options: &[&str], trace: &Path) -> Command {
    let mut strace = Command::new("strace");
    strace
        .args(["-f", "-qq", "-o"])
        .arg(trace)
        .args(options)
        .arg("--")
        .arg(command.get_program())
        .args(command.get_args())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .envs(
            command
                .get_envs()
                .filter_map(|(name, value)| Some((name, value?))),
        )
        .stdin(Stdio::null());
    if let Some(dir) = command.get_current_dir() {
        strace.current_dir(dir);
    }
    strace
}

/// Runs `command` as [`strace`] does, and returns what it printed, and how
/// many bytes it and each program it ran read of the files at `paths`. A
/// fault that reads one of them, however long, can't hang the test, use up
/// the memory, or fill the disk.
pub fn bytes_read(command: &Command, trace: &Path, paths: &[PathBuf]) -> (Output, u64) {
    // With no path, `strace` would trace every file.
    assert!(!paths.is_empty());
    let calls = "read,readv,pread64,preadv,preadv2,copy_file_range,sendfile,splice,mmap";
    let calls = format!("trace={calls}");
    let mut options = vec!["-s", "0", "-e", &calls];
    for path in paths {
        assert!(path.exists(), "{} isn't there", path.display());
        options.extend(["-P", path.to_str().unwrap()]);
    }
    let mut strace = strace(command, &options, trace);
    limit_cpu(&mut strace, 600);
    limit_memory(&mut strace, 2 << 30);
    // `strace` writes a line for each read, which can be millions of them.
    limit_file_size(&mut strace, 256 << 20);
    let output = strace
        .output()
        .expect("this test runs `ap` under strace, which must be on PATH");
    let read = fs::read_to_string(trace).unwrap();
    // A call that another thread interrupts has two lines, the first with no
    // result.
    let read = (read.lines().filter_map(|line| line.rsplit_once(" = "))).map(|(_, result)| {
        match result.starts_with('-') {
            true => 0,
            // Any of a file that is mapped can be read, so an address
            // counts as more than any length.
            false => result.parse().unwrap_or(u64::MAX),
        }
    });
    (output, read.fold(0, u64::saturating_add))
}

/// Writes `data` to `path` in the repository `dir`, and commits it.
pub fn commit(dir: &Path, path: &str, data: &str, message: &str) -> String {
    let file = dir.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, data).unwrap();
    run(dir, &["add", path]);
    run(dir, &["commit", "-q", "-m", message]);
    run(dir, &["rev-parse", "HEAD"])
}

/// Copies your `.git` at `share` into `pending` as the share server does
/// when the run starts: everything but what `objects` holds, to `git`, and
/// the commit `HEAD` names, to `head`. It reads only a SHA-1 name, so a
/// `HEAD` with none, or with a longer one, counts as none.
pub fn capture(share: &Path, pending: &Path) {
    copy_tree(&share.join(".git"), &pending.join("git"), true);
    let head = git(share)
        .args(["rev-parse", "--verify", "-q", "HEAD"])
        .output()
        .unwrap();
    let head = match String::from_utf8(head.stdout).unwrap() {
        id if id.len() == 41 => id,
        _ => "none\n".to_owned(),
    };
    fs::write(pending.join("head"), head).unwrap();
}

fn copy_tree(from: &Path, to: &Path, top: bool) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&from).unwrap(), &to).unwrap();
        } else if kind.is_dir() {
            match top && entry.file_name() == "objects" {
                true => fs::create_dir(&to).unwrap(),
                false => copy_tree(&from, &to, false),
            }
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

/// The agent's own repository at `at`, cloned from yours at `share`, as
/// the agent's git sees it when the run starts, with its refs in the same
/// format.
pub fn guest(share: &Path, at: &Path) {
    let format = run(share, &["rev-parse", "--show-ref-format"]);
    let output = git(share)
        .args(["clone", "-q", "--no-local", "."])
        .arg(format!("--ref-format={format}"))
        .arg(at)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Puts each file of the agent's `.git` at `guest` in the tree of
/// `pending`, with a record, as the share server does when the agent's git
/// writes it: each object your repository at `share` doesn't have, and
/// each other file that isn't as the run's copy of your `.git` holds it.
pub fn land(guest: &Path, share: &Path, pending: &Path) {
    land_tree(&guest.join(".git"), share, pending, "");
}

fn land_tree(dir: &Path, share: &Path, pending: &Path, path: &str) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let inner = match path {
            "" => name,
            _ => format!("{path}/{name}"),
        };
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            land_tree(&entry.path(), share, pending, &inner);
            continue;
        }
        // The agent's git writes no symlink, so one is as you had it.
        if kind.is_symlink() {
            continue;
        }
        let data = fs::read(entry.path()).unwrap();
        let unchanged = match inner.starts_with("objects/") {
            true => share.join(".git").join(&inner).exists(),
            false => fs::read(pending.join("git").join(&inner)).ok() == Some(data.clone()),
        };
        if !unchanged {
            let mode = entry.metadata().unwrap().permissions().mode() & 0o7777;
            write(pending, &format!(".git/{inner}"), mode, &data);
        }
    }
}

/// Puts the agent's copy of `path` in the tree, and records it.
pub fn write(pending: &Path, path: &str, mode: u32, data: &[u8]) {
    let file = pending.join("tree").join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, data).unwrap();
    let mut records = fs::OpenOptions::new()
        .append(true)
        .open(pending.join("records"))
        .unwrap();
    (records.write_all(format!("FILE \"{path}\" {mode:o}\n").as_bytes())).unwrap();
}

/// Puts the agent's copy of `path` in the tree, `len` bytes of zeros long,
/// as a sparse file that costs almost nothing, and records it.
pub fn sparse(pending: &Path, path: &str, len: u64) {
    write(pending, path, 0o644, b"");
    let file = fs::OpenOptions::new()
        .write(true)
        .open(pending.join("tree").join(path));
    file.unwrap().set_len(len).unwrap();
}

/// Each commit `rev` reaches, newest first, and each one's contents, as
/// `git cat-file` prints them.
pub fn history(dir: &Path, rev: &str) -> Vec<String> {
    let commits = run(dir, &["rev-list", rev]);
    (commits.lines())
        .map(|id| format!("{id}\n{}", run(dir, &["cat-file", "-p", id])))
        .collect()
}
