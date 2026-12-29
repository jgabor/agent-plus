#[cfg(target_os = "linux")]
#[path = "../../../git/tests/plant/mod.rs"]
#[allow(dead_code, reason = "the tests here plant only packs")]
mod plant;

#[cfg(target_os = "linux")]
use super::credentials::{SIGNED_IN, append, credential_helper};
use super::harness::download;
#[cfg(target_os = "linux")]
use super::skills::{skill, skills_remote};
use super::*;

use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};

/// Checks the repository at `repo` with the host's `git` as the oracle: it
/// is clean at `commit`, `git fsck --strict` finds nothing, and its index
/// is the commit's tree.
pub(super) fn check_clone(repo: &Path, work: &Path, commit: &str) {
    let git = |args: &[&str]| common::repo::run(repo, args);
    assert_eq!(git(&["rev-parse", "HEAD"]), commit);
    assert_eq!(git(&["status", "--porcelain", "--untracked-files=all"]), "");
    git(&["fsck", "--strict", "--no-progress"]);
    let tree: Vec<String> = common::repo::run(work, &["ls-tree", "-r", commit])
        .lines()
        .map(|line| {
            let (meta, path) = line.split_once('\t').unwrap();
            let fields: Vec<&str> = meta.split(' ').collect();
            format!("{} {} 0\t{path}", fields[0], fields[2])
        })
        .collect();
    assert_eq!(
        git(&["ls-files", "--stage"]).lines().collect::<Vec<_>>(),
        tree
    );
}

/// An Agentfile that locks an exact harness, so `ap update` resolves only
/// its sources, with `lines` after it.
pub(super) fn with_repo(lines: &str) -> String {
    format!("AGENT claude:2.1.3\nOS minimal\n{lines}")
}

// spec(REPO): `REPO` clones a git repository into the image at a pinned commit.
// spec(REPO): Without `<dest>`, the repository lands in `~/git/<repository name>`.
// spec(Sources): Every ref resolves to a commit at build time and is recorded in the lockfile.
// spec(Sources): `ap build` fetches a remote source, which is any form but a local path, with the `git` on your host.
// spec(REPO): The `origin` of a remote source's clone is the source's repository, and the clone's branch tracks the branch on `origin`.
// spec(REPO): The clone is on the branch that the ref names, or that a local repository's `HEAD` names.
#[test]
fn a_repo_lands_in_git_under_home_at_its_pinned_commit() {
    let scratch = Scratch::new("repo-lands");
    let remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    let out = scratch.build(&dir, &[]);
    let label = format!("REPO {}", remote.url);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {} HEAD refs/heads/main {}",
            remote.url,
            remote.head()
        )]
    );

    let image = layer_image(&scratch, "notes", &label);
    let (found, owners) = common::erofs::read_image(&image);
    let at = "/home/agent/git/tools";
    assert_eq!(
        found[&format!("{at}/README.md")],
        common::erofs::Entry::File(0o644, b"two\n".to_vec())
    );
    assert_eq!(
        found[&format!("{at}/bin/run.sh")],
        common::erofs::Entry::File(0o755, b"#!/bin/sh\necho run\n".to_vec())
    );
    assert_eq!(
        found[&format!("{at}/run")],
        common::erofs::Entry::Symlink(b"bin/run.sh".to_vec())
    );
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in &owners {
        if path.starts_with("/home/agent") {
            assert_eq!(*owner, agent, "{path}");
        } else {
            assert_eq!(*owner, (0, 0), "{path}");
        }
    }

    let repo = unpacked(&scratch, &image, at);
    check_clone(&repo, &remote.work, remote.head());
    let git = |args: &[&str]| common::repo::run(&repo, args);
    assert_eq!(git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(git(&["remote", "get-url", "origin"]), remote.url);
    assert_eq!(git(&["rev-parse", "@{upstream}"]), remote.head());
}

// spec(REPO): By default, `REPO` stores only the pinned commit (depth 1), leaves Git LFS pointers unresolved, and does not fetch submodules.
// spec(REPO): `history` stores the full history.
// spec(REPO): In the guest, the repository belongs to the user `agent`.
// spec(REPO): A directory that `REPO` makes above it, outside `/home/agent`, belongs to root.
#[test]
fn a_repo_keeps_one_commit_unless_it_asks_for_history() {
    let scratch = Scratch::new("repo-history");
    let remote = Remote::new(&scratch, "tools");
    let url = &remote.url;
    let dir = scratch.project(
        "notes",
        &with_repo(&format!("REPO {url}\nREPO {url} /opt/full history\n")),
    );
    let out = scratch.build(&dir, &[]);
    let lines = layer_lines(&out);
    assert!(
        lines.contains(&("built".to_string(), format!("REPO {url}"))),
        "{out}"
    );
    let full = format!("REPO {url} /opt/full history");
    assert!(
        lines.contains(&("built".to_string(), full.clone())),
        "{out}"
    );
    // One ref of one repository is locked once.
    assert_eq!(source_lines(&dir).len(), 1);

    let shallow = layer_image(&scratch, "notes", &format!("REPO {url}"));
    let shallow = unpacked(&scratch, &shallow, "/home/agent/git/tools");
    let whole = layer_image(&scratch, "notes", &full);
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&whole).1 {
        let ours = path.starts_with("/opt/full");
        assert_eq!(owner, if ours { agent } else { (0, 0) }, "{path}");
    }
    let whole = unpacked(&scratch, &whole, "/opt/full");
    for repo in [&shallow, &whole] {
        check_clone(repo, &remote.work, remote.head());
        assert_eq!(fs::read_to_string(repo.join("big.bin")).unwrap(), POINTER);
        assert!(repo.join("vendor/lib").is_dir());
        assert_eq!(fs::read_dir(repo.join("vendor/lib")).unwrap().count(), 0);
    }
    let count = |repo: &Path| common::repo::run(repo, &["rev-list", "--count", "HEAD"]);
    assert_eq!(count(&shallow), "1");
    assert_eq!(
        fs::read_to_string(shallow.join(".git/shallow")).unwrap(),
        format!("{}\n", remote.head())
    );
    assert_eq!(count(&whole), "2");
    assert!(!whole.join(".git/shallow").exists());
}

/// A commit the lockfile locks, which neither the store nor the download
/// cache holds, is fetched by its commit, even after its branch moved.
#[test]
fn a_locked_commit_missing_from_the_cache_is_fetched_by_its_commit() {
    let scratch = Scratch::new("repo-refetch");
    let mut remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    scratch.build(&dir, &[]);
    let locked = remote.head().to_string();
    remote.advance("three\n");
    let rm = scratch.ap(&dir, &["rm", "notes"]);
    assert_eq!(rm.status.code(), Some(0), "{}", stderr(&rm));
    common::seed_os(&scratch.store());
    fs::remove_dir_all(scratch.home.join(".cache/ap/git")).unwrap();
    let requests = remote.server.requests();

    let out = scratch.build(&dir, &[]);
    let label = format!("REPO {}", remote.url);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert!(remote.server.requests() > requests);
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &locked,
    );
}

/// The one repository that the download cache of `scratch` holds.
fn only_fetched(scratch: &Scratch) -> PathBuf {
    let entries = fs::read_dir(scratch.cache().join("git")).unwrap();
    let paths: Vec<PathBuf> = entries.map(|entry| entry.unwrap().path()).collect();
    let [fetched] = &paths[..] else {
        panic!("not one repository: {paths:?}");
    };
    fetched.clone()
}

/// From #3498: every later build trusts a repository with its final name, so
/// a power loss must not leave one there that isn't on disk. git syncs its
/// packs, and not its `shallow`. The same holds for the `shallow` that mends
/// one that an earlier `ap` left broken.
#[cfg(target_os = "linux")]
#[test]
fn a_fetched_repo_is_on_disk_before_it_gets_its_name() {
    let scratch = Scratch::new("repo-synced");
    let remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    let trace = scratch.root.join("trace");
    let build = || {
        let calls = "trace=execve,?rename,?renameat,renameat2,fsync";
        let options = ["-y", "-e", "status=successful", "-e", calls];
        let command = scratch.command(&dir, &["build"], &[], "");
        let output = common::repo::strace(&command, &options, &trace)
            .output()
            .expect("this test runs `ap` under strace, which must be on PATH");
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        fs::read_to_string(&trace).unwrap()
    };

    let first = build();
    let fetched = only_fetched(&scratch);
    let (from, before, after) = around_rename(&first, &fetched);
    let mut paths = vec![fetched.clone()];
    let mut found = Vec::new();
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            paths.extend(fs::read_dir(&path).unwrap().map(|it| it.unwrap().path()));
        }
        found.push(path.strip_prefix(&fetched).unwrap().to_path_buf());
    }
    assert!(found.contains(&PathBuf::from("shallow")), "{found:?}");
    // `Path::join` ends the path of the repository itself in a `/`.
    found.retain(|path| !syncs(&before, &from.join(path).components().collect::<PathBuf>()));
    assert_eq!(found, [""; 0].map(PathBuf::from), "not synced before");
    assert!(syncs(&after, fetched.parent().unwrap()), "not synced after");

    let shallow = fetched.join("shallow");
    fs::write(&shallow, "").unwrap();
    // A new destination misses the layer, so the build reads the fetch.
    scratch.write_agentfile(&dir, &with_repo(&format!("REPO {} ~/tools\n", remote.url)));
    let second = build();
    let (from, before, after) = around_rename(&second, &shallow);
    assert!(syncs(&before, from), "not synced before");
    assert!(syncs(&after, &fetched), "not synced after");
}

/// The path that `trace`, which `strace -y` wrote, says was renamed to `to`,
/// with the lines from the last program that started before that, which had
/// ended, and those after it.
#[cfg(target_os = "linux")]
fn around_rename<'a>(trace: &'a str, to: &Path) -> (&'a Path, Vec<&'a str>, Vec<&'a str>) {
    let to = format!("\"{}\"", to.display());
    let mut before: Vec<&str> = trace.lines().collect();
    let renamed = (before.iter()).position(|line| line.contains("rename") && line.contains(&to));
    let after = before.split_off(renamed.expect("the rename"));
    let started = before.iter().rposition(|line| line.contains("execve("));
    let before = before.split_off(started.unwrap());
    (
        Path::new(after[0].split('"').nth(1).unwrap()),
        before,
        after,
    )
}

/// Whether one of `lines`, which `strace -y` wrote, syncs `path`.
#[cfg(target_os = "linux")]
fn syncs(lines: &[&str], path: &Path) -> bool {
    let path = format!("<{}>)", path.display());
    (lines.iter()).any(|line| line.contains("fsync(") && line.contains(&path))
}

/// From #3498: an `ap` that didn't sync what it fetched could leave an empty
/// `shallow` after a power loss, and a clone whose history git can't read.
#[test]
fn a_fetched_repo_that_a_power_loss_broke_is_fetched_again() {
    let scratch = Scratch::new("repo-power-loss");
    let remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    scratch.build(&dir, &[]);
    let shallow = only_fetched(&scratch).join("shallow");
    let whole = fs::read_to_string(&shallow).unwrap();
    assert_eq!(whole, format!("{}\n", remote.head()));
    fs::write(&shallow, "").unwrap();
    // Another `ap` can be reading the rest, which stays where it is.
    let objects = shallow.with_file_name("objects");
    let read = fs::metadata(&objects).unwrap().ino();
    // What only reads the cache doesn't find it.
    scratch.write_agentfile(&dir, &with_repo(&format!("SKILL {}\n", remote.url)));
    let lint = stderr(&scratch.ap(&dir, &["lint"]));
    assert!(lint.contains("the download cache doesn't hold"), "{lint}");
    // A new destination misses the layer, so the build reads the fetch.
    let line = format!("REPO {} ~/tools", remote.url);
    scratch.write_agentfile(&dir, &with_repo(&format!("{line}\n")));

    scratch.build(&dir, &[]);

    assert_eq!(only_fetched(&scratch).join("shallow"), shallow);
    assert_eq!(fs::read_to_string(&shallow).unwrap(), whole);
    assert_eq!(fs::metadata(&objects).unwrap().ino(), read);
    let image = layer_image(&scratch, "notes", &line);
    let repo = unpacked(&scratch, &image, "/home/agent/tools");
    check_clone(&repo, &remote.work, remote.head());
    let log = common::repo::run(&repo, &["rev-list", "HEAD"]);
    assert_eq!(log, remote.head());
}

/// Gives the remote `refs` more refs, and the `git` that `ap` starts a 32nd
/// of the memory that `ap` gives it, so that a ref here stands for 32.
#[cfg(target_os = "linux")]
fn list_refs(scratch: &Scratch, remote: &Remote, refs: u32) {
    use std::io::{BufWriter, Write};

    let git = scratch.root.join("bin/git");
    let script = fs::read_to_string(&git).unwrap();
    let scaled = "#!/bin/sh\n[ \"$(ulimit -Hd)\" = 3145728 ] && ulimit -d 98304\n";
    fs::write(&git, script.replacen("#!/bin/sh\n", scaled, 1)).unwrap();

    let packed = remote.bare.join("packed-refs");
    let before = fs::read_to_string(&packed).unwrap();
    let (header, own) = before.split_once('\n').unwrap();
    assert!(header.contains("sorted") && own.contains(" refs/heads/"));
    let head = remote.head();
    let mut file = BufWriter::new(fs::File::create(&packed).unwrap());
    writeln!(file, "{header}").unwrap();
    for change in 0..refs {
        writeln!(file, "{head} refs/changes/{change:08}/1").unwrap();
    }
    file.write_all(own.as_bytes()).unwrap();
    file.flush().unwrap();
}

/// Serializes the macOS multi-GiB ref-list tests so they don't peak at once.
#[cfg(target_os = "macos")]
static REFS_MEMORY: Mutex<()> = Mutex::new(());

/// Encodes `body` as one git pkt-line.
#[cfg(target_os = "macos")]
fn pkt_line(body: &[u8]) -> Vec<u8> {
    let mut line = format!("{:04x}", body.len() + 4).into_bytes();
    line.extend_from_slice(body);
    line
}

/// Streams `refs` synthetic refs of the form `refs/changes/<n>/1` for `head`,
/// invoking `emit` with each batch of pkt-lines.
#[cfg(target_os = "macos")]
fn stream_refs(
    head: &str,
    refs: u32,
    mut emit: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;

    let mut batch = Vec::with_capacity(64 << 10);
    for change in 0..refs {
        // 4 hex length + 40 hex oid + ' ' + "refs/changes/" (13) + 8 digits + "/1\n" (3) = 69 = 0x0045.
        writeln!(batch, "0045{head} refs/changes/{change:08}/1").unwrap();
        if batch.len() >= 60 << 10 {
            emit(&batch)?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        emit(&batch)?;
    }
    Ok(())
}

/// Binds a loopback TCP listener and handles each connection on its own thread.
#[cfg(target_os = "macos")]
fn serve_tcp(handle: impl Fn(TcpStream) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = Arc::new(handle);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let handle = handle.clone();
            std::thread::spawn(move || handle(stream));
        }
    });
    port
}

/// Serves `remote` over HTTPS with git's protocol v2, streaming `refs`
/// synthetic refs on `ls-refs` and answering `fetch` from `remote.bare`.
/// Sets the returned flag once `ls-refs` finishes streaming every ref.
#[cfg(target_os = "macos")]
fn many_refs_https(remote: &Remote, refs: u32) -> (String, Arc<AtomicBool>) {
    use rustls::{ServerConnection, StreamOwned};

    let bare = remote.bare.clone();
    let head = remote.head().to_string();
    let config = common::tls_config();
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    let port = serve_tcp(move |stream| {
        let connection = ServerConnection::new(config.clone()).unwrap();
        let mut tls = StreamOwned::new(connection, stream);
        let _ = serve_many_refs_https(&mut tls, &bare, &head, refs, &done);
    });
    (format!("https://localhost:{port}/tools.git"), finished)
}

#[cfg(target_os = "macos")]
fn serve_many_refs_https(
    stream: &mut (impl std::io::Read + std::io::Write),
    bare: &Path,
    head: &str,
    refs: u32,
    finished: &AtomicBool,
) -> std::io::Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::thread;

    let mut reader = BufReader::new(stream);
    loop {
        let mut request = String::new();
        if reader.read_line(&mut request)? == 0 {
            return Ok(());
        }
        let method = request.split_whitespace().next().unwrap_or("").to_string();
        let mut content_length = None;
        let mut chunked = false;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse::<usize>().ok();
                } else if name.eq_ignore_ascii_case("transfer-encoding")
                    && value.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }
        let mut body = Vec::new();
        if chunked {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size)?;
                let size = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                let mut chunk = vec![0; size + 2];
                reader.read_exact(&mut chunk)?;
                if size == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..size]);
            }
        } else if let Some(length) = content_length {
            body.resize(length, 0);
            reader.read_exact(&mut body)?;
        }

        let stream = reader.get_mut();
        if method == "GET" {
            let mut advertisement = Vec::new();
            advertisement.extend_from_slice(&pkt_line(b"# service=git-upload-pack\n"));
            advertisement.extend_from_slice(b"0000");
            advertisement.extend_from_slice(&pkt_line(b"version 2\n"));
            advertisement.extend_from_slice(&pkt_line(b"ls-refs\n"));
            advertisement.extend_from_slice(&pkt_line(b"fetch=shallow\n"));
            advertisement.extend_from_slice(b"0000");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/x-git-upload-pack-advertisement\r\n\
                 Content-Length: {}\r\n\r\n",
                advertisement.len()
            )?;
            stream.write_all(&advertisement)?;
            stream.flush()?;
        } else if body
            .windows(b"command=ls-refs".len())
            .any(|window| window == b"command=ls-refs")
        {
            stream.write_all(
                b"HTTP/1.1 200 OK\r\n\
                  Content-Type: application/x-git-upload-pack-result\r\n\
                  Transfer-Encoding: chunked\r\n\r\n",
            )?;
            let mut send_chunk = |data: &[u8]| -> std::io::Result<()> {
                write!(stream, "{:x}\r\n", data.len())?;
                stream.write_all(data)?;
                stream.write_all(b"\r\n")
            };
            send_chunk(&pkt_line(
                format!("{head} HEAD symref-target:refs/heads/main\n").as_bytes(),
            ))?;
            stream_refs(head, refs, &mut send_chunk)?;
            send_chunk(&pkt_line(format!("{head} refs/heads/main\n").as_bytes()))?;
            send_chunk(b"0000")?;
            stream.write_all(b"0\r\n\r\n")?;
            stream.flush()?;
            finished.store(true, Ordering::Relaxed);
        } else {
            let mut child = Command::new("git")
                .args(["upload-pack", "--stateless-rpc"])
                .arg(bare)
                .env("GIT_PROTOCOL", "version=2")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let mut stdin = child.stdin.take().unwrap();
            let writer = thread::spawn(move || stdin.write_all(&body));
            let output = child.wait_with_output()?;
            let _ = writer.join();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/x-git-upload-pack-result\r\n\
                 Content-Length: {}\r\n\r\n",
                output.stdout.len()
            )?;
            stream.write_all(&output.stdout)?;
            stream.flush()?;
        }
    }
}

/// Streams `refs` synthetic refs in git's first protocol over loopback TCP,
/// for `git fetch` via a fake `ssh`. Sets the returned flag once every ref
/// has been written.
#[cfg(target_os = "macos")]
fn many_refs_ssh_v0(head: &str, refs: u32) -> (u16, Arc<AtomicBool>) {
    use std::io::Write;

    let head = head.to_string();
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    let port = serve_tcp(move |mut stream| {
        let first = format!(
            "{head} HEAD\0multi_ack thin-pack side-band side-band-64k ofs-delta \
             shallow deepen-since deepen-not deepen-relative no-progress include-tag \
             multi_ack_detailed allow-tip-sha1-in-want allow-reachable-sha1-in-want \
             symref=HEAD:refs/heads/main\n"
        );
        if stream.write_all(&pkt_line(first.as_bytes())).is_err() {
            return;
        }
        if stream_refs(&head, refs, |batch| stream.write_all(batch)).is_err() {
            return;
        }
        if stream
            .write_all(&pkt_line(format!("{head} refs/heads/main\n").as_bytes()))
            .is_err()
        {
            return;
        }
        if stream.write_all(b"0000").is_ok() && stream.flush().is_ok() {
            done.store(true, Ordering::Relaxed);
        }
    });
    (port, finished)
}

/// A remote lists more refs than the 3 GiB limit allows to a `git` that asks
/// which commit a ref names, and to one that fetches a commit over git's first
/// protocol. A program that `git` starts is held to the same limit.
// spec(Sources): `git` holds no more than 3 GiB of data in memory for a source, and neither does any program that it starts.
// spec(Sources): A source that needs more, such as one that lists 100 million refs, fails with an error that says so.
#[test]
fn the_refs_a_source_lists_can_t_use_up_the_memory() {
    #[cfg(target_os = "macos")]
    if let Some(bytes) = std::env::var("AP_HOLD_MEMORY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    {
        let mut held = vec![1u8; bytes];
        std::hint::black_box(&mut held);
        // Guard against a hang if the limit didn't stop this process, and
        // record survival so the test fails if it wasn't stopped.
        let (_keep, wait) = std::sync::mpsc::channel::<()>();
        let _ = wait.recv_timeout(std::time::Duration::from_secs(60));
        if let Some(path) = std::env::var_os("AP_HOLD_SURVIVED") {
            let _ = fs::write(path, "survived");
        }
        return;
    }

    #[cfg(target_os = "linux")]
    {
        let scratch = Scratch::new("repo-refs-too-many");
        let remote = Remote::new(&scratch, "tools");
        list_refs(&scratch, &remote, 600_000);
        let limit = scratch.root.join("limit");
        let ssh = scratch.root.join("bin/ssh");
        fs::write(
            &ssh,
            format!(
                "#!/bin/sh\n\
                 ulimit -Hd > {}\n\
                 unset GIT_PROTOCOL\n\
                 for command; do :; done\n\
                 exec sh -c \"git ${{command#git-}}\"\n",
                limit.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let first = format!("ssh://localhost{}", remote.bare.display());
        let pinned = format!("{first}@{}", remote.head());
        for (url, source, what) in [
            (&remote.url, &remote.url, "ls-remote"),
            (&first, &pinned, "fetch"),
        ] {
            let dir = scratch.project("notes", &with_repo(&format!("REPO {source}\n")));
            let output = scratch.ap_granting(&dir, &["build"], &[], "");
            let message = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{message}");
            let failed = format!(
                "Agentfile:3: {url}: git {what} failed, because it ran out of memory, and may have at most 3 GiB: "
            );
            assert!(message.starts_with(&failed), "{message}");
            assert!(source_lines(&dir).is_empty());
        }
        // What `git` starts has its limit.
        assert_eq!(fs::read_to_string(&limit).unwrap(), "98304\n");
    }

    #[cfg(target_os = "macos")]
    {
        let _guard = REFS_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
        let scratch = Scratch::new("repo-refs-too-many");
        let remote = Remote::new(&scratch, "tools");
        let (https, https_finished) = many_refs_https(&remote, 18_000_000);
        let (port, ssh_finished) = many_refs_ssh_v0(remote.head(), 18_000_000);
        let ssh = scratch.root.join("bin/ssh");
        fs::write(
            &ssh,
            format!("#!/bin/sh\nexec /usr/bin/nc 127.0.0.1 {port}\n"),
        )
        .unwrap();
        fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let first = "ssh://localhost/tools.git".to_string();
        let pinned = format!("{first}@{}", remote.head());
        for (url, source, what, finished) in [
            (&https, &https, "ls-remote", &https_finished),
            (&first, &pinned, "fetch", &ssh_finished),
        ] {
            let dir = scratch.project("notes", &with_repo(&format!("REPO {source}\n")));
            let output = scratch.ap_granting(&dir, &["build"], &[], "");
            let message = stderr(&output);
            assert_eq!(output.status.code(), Some(1), "{message}");
            let expected = format!(
                "Agentfile:3: {url}: git {what} used more than 3 GiB of memory, the most that `ap` allows\n"
            );
            assert_eq!(message, expected);
            assert!(source_lines(&dir).is_empty());
            assert!(
                !finished.load(Ordering::Relaxed),
                "git {what} was not stopped before reading every ref"
            );
        }

        // A program that `git` starts is stopped past the same 3 GiB limit.
        // Redirecting the test binary's stdout keeps the harness banner from
        // ending `git fetch` with a protocol error while the shell holds the
        // pipe open.
        let exe = std::env::current_exe().unwrap();
        let survived = scratch.root.join("survived");
        fs::write(
            &ssh,
            format!(
                "#!/bin/sh\nAP_HOLD_MEMORY={} AP_HOLD_SURVIVED='{}' '{}' --exact repo::the_refs_a_source_lists_can_t_use_up_the_memory --nocapture >/dev/null\n",
                (3usize << 30) + (128 << 20),
                survived.display(),
                exe.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let dir = scratch.project("child", &with_repo(&format!("REPO {pinned}\n")));
        let output = scratch.ap_granting(&dir, &["build"], &[], "");
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        let expected = format!(
            "Agentfile:3: {first}: git fetch used more than 3 GiB of memory, the most that `ap` allows\n"
        );
        assert_eq!(message, expected);
        assert!(source_lines(&dir).is_empty());
        assert!(
            !survived.exists(),
            "child process was not stopped before the hang guard expired"
        );
    }
}

/// In December 2026, chromium/src listed 10.4 million refs, the most of the
/// repositories that were counted. This one lists as many as 10.5 million.
#[test]
fn a_source_with_as_many_refs_as_the_largest_still_builds() {
    #[cfg(target_os = "macos")]
    let _guard = REFS_MEMORY.lock().unwrap_or_else(|e| e.into_inner());
    let scratch = Scratch::new("repo-refs-many");
    let remote = Remote::new(&scratch, "tools");
    #[cfg(target_os = "linux")]
    let url = {
        list_refs(&scratch, &remote, 328_125);
        remote.url.clone()
    };
    #[cfg(target_os = "macos")]
    let (url, _) = many_refs_https(&remote, 10_500_000);
    let dir = scratch.project("notes", &with_repo(&format!("REPO {url}\n")));
    let output = scratch.ap_granting(&dir, &["build"], &[], "");
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let image = layer_image(&scratch, "notes", &format!("REPO {url}"));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        remote.head(),
    );
}

// spec(Sources): It allows `git` only the `https` and `ssh` transports, and `git` checks nothing out and runs no hook.
#[test]
fn git_fetches_only_over_https_or_ssh_into_a_bare_repository_and_runs_no_hook() {
    let scratch = Scratch::new("repo-transports");
    let remote = Remote::new(&scratch, "tools");
    let file = format!("file://localhost{}", remote.bare.display());
    let dir = scratch.project("files", &with_repo(&format!("REPO {file}\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains(&file), "{message}");
    assert!(message.contains("not allowed"), "{message}");

    // Your own configuration can't give git a hook to run.
    let hooks = scratch.root.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let marker = scratch.root.join("hook-ran");
    for hook in [
        "reference-transaction",
        "post-checkout",
        "post-index-change",
    ] {
        let path = hooks.join(hook);
        fs::write(&path, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    fs::write(
        scratch.home.join(".gitconfig"),
        format!("[core]\n\thooksPath = {}\n", hooks.display()),
    )
    .unwrap();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    // Nor can the configuration of a repository the build runs in, which
    // would send git elsewhere.
    common::repo::run(&dir, &["init", "-q"]);
    let elsewhere = "url.https://localhost:1/.insteadOf";
    let origin = format!("https://localhost:{}/", remote.server.port);
    common::repo::run(&dir, &["config", elsewhere, &origin]);
    common::repo::run(&dir, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
    scratch.build(&dir, &[]);
    assert!(!marker.exists(), "a hook ran");
    let fetched = scratch.home.join(".cache/ap/git");
    let entries: Vec<PathBuf> = fs::read_dir(&fetched)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    for entry in entries {
        let bare = common::repo::run(&entry, &["rev-parse", "--is-bare-repository"]);
        assert_eq!(bare, "true", "{}", entry.display());
        assert!(!entry.join("README.md").exists());
    }
}

// spec(Host requirements): With no `git` on your host, a build with a remote source (see [Sources](#sources)) fails and says that it needs `git`.
#[test]
fn a_build_with_a_remote_source_and_no_git_says_it_needs_git() {
    let scratch = Scratch::new("repo-no-git");
    let empty = scratch.root.join("no-programs");
    fs::create_dir_all(&empty).unwrap();
    let dir = scratch.project("notes", &with_repo("REPO https://localhost:1/tools.git\n"));
    let output = scratch.ap_with(&dir, &["build"], &[("PATH", &empty)]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("needs `git`"), "{message}");
}

// spec(Build): **No compiler.** `ap build` never invokes a compiler.
// spec(Build): An Agentfile with no remote source needs nothing beyond the `ap` binary to build (see [Host requirements](#host-requirements)).
#[test]
fn a_build_with_no_remote_source_needs_nothing_on_its_path() {
    let scratch = Scratch::new("no-program");
    let empty = scratch.root.join("no-programs");
    fs::create_dir_all(&empty).unwrap();
    let dir = scratch.project("plain", "AGENT claude:2.1.3\nOS minimal\nADD ./data\n");
    fs::write(dir.join("data"), "one").unwrap();
    let output = scratch.ap_with(&dir, &["build"], &[("PATH", &empty)]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // The image is the layers the build printed, and the store holds them
    // and nothing else.
    let printed: Vec<String> = (layer_lines(&stdout(&output)).into_iter())
        .map(|(_, label)| label)
        .collect();
    let layers = scratch.agent("plain").layers;
    let recorded: Vec<&str> = layers
        .iter()
        .map(|layer| layer.instruction.as_str())
        .collect();
    assert_eq!(printed, recorded);
    let mut digests: Vec<&str> = layers.iter().map(|layer| layer.digest.as_str()).collect();
    digests.sort();
    assert_eq!(scratch.layer_files(), digests);
}

// spec(Paths): Two destinations where one equals or contains the other are an error, whichever instructions they come from.
#[test]
fn two_repos_with_one_name_fail_before_any_fetch() {
    let scratch = Scratch::new("repo-one-name");
    let first = Remote::new(&scratch, "tools");
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "REPO {}\nREPO https://localhost:1/other/tools\n",
            first.url
        )),
    );
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:4: "), "{message}");
    assert!(message.contains("destination"), "{message}");
    assert_eq!(first.server.requests(), 0);
}

/// The commit of a Forgejo page's branch, though a tag has its name, and of
/// a GitLab page, whose repository is fetched from its URL with `.git`.
// spec(Sources): | Forgejo | `https://<host>/<owner>/<repo>/src/branch/<ref>/<subdirectory>`, where `branch`, `tag`, or `commit` says what the ref is |
// spec(Sources): `ap build` fetches a GitLab page's repository from its URL with `.git` at the end, because GitLab redirects the URL without it.
#[test]
fn a_forge_page_resolves_to_the_commit_it_shows() {
    let scratch = Scratch::new("repo-pages");
    let forgejo = Remote::serve_at(&scratch, "team/forgejo", Access::Public, |_| {});
    let [first, second] = [&forgejo.commits[0], &forgejo.commits[1]];
    common::repo::run(&forgejo.bare, &["tag", "main", first]);
    let gitlab = Remote::serve_at(&scratch, "team/gitlab.git", Access::Public, |_| {});
    let page = gitlab.url.strip_suffix(".git").unwrap();
    let url = &forgejo.url;
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "REPO {url}/src/branch/main ~/branch\nREPO {url}/src/tag/main ~/tag\n\
             REPO {url}/src/commit/{first} ~/commit\nREPO {page}/-/tree/main ~/gitlab\n"
        )),
    );
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {url} refs/heads/main refs/heads/main {second}"),
            format!("SOURCE {url} refs/tags/main refs/tags/main {first}"),
            format!("SOURCE {url} {first} - {first}"),
            format!("SOURCE {page}.git main refs/heads/main {}", gitlab.head()),
        ]
    );
}

/// A branch, an annotated tag, and a commit each resolve to the commit they
/// name. A ref that names nothing fails, and the error names the source.
// spec(REPO): When that names no branch, the clone's `HEAD` is detached at the commit.
#[test]
fn a_ref_resolves_to_the_commit_it_names() {
    let scratch = Scratch::new("repo-refs");
    let remote = Remote::new(&scratch, "tools");
    let [first, second] = [&remote.commits[0], &remote.commits[1]];
    let tag = ["tag", "-a", "-m", "v1", "v1", first.as_str()];
    common::repo::run(&remote.bare, &tag);
    // A branch name that git's configuration would read as a comment.
    common::repo::run(&remote.bare, &["branch", "odd#name", first.as_str()]);
    let url = &remote.url;
    let dir = scratch.project(
        "notes",
        &with_repo(&format!(
            "REPO {url}@main ~/branch\nREPO {url}@v1 ~/tag\nREPO {url}@{first} ~/commit\n\
             REPO {url}@odd#name ~/odd\n"
        )),
    );
    scratch.build(&dir, &[]);
    assert_eq!(
        source_lines(&dir),
        [
            format!("SOURCE {url} main refs/heads/main {second}"),
            format!("SOURCE {url} v1 refs/tags/v1 {first}"),
            format!("SOURCE {url} {first} - {first}"),
            format!("SOURCE {url} odd#name refs/heads/odd#name {first}"),
        ]
    );
    let odd = layer_image(&scratch, "notes", &format!("REPO {url}@odd#name ~/odd"));
    let odd = unpacked(&scratch, &odd, "/home/agent/odd");
    assert_eq!(
        common::repo::run(&odd, &["rev-parse", "@{upstream}"]),
        *first
    );
    for (at, commit, branch) in [
        ("branch", second, Some("refs/heads/main")),
        ("tag", first, None),
        ("commit", first, None),
    ] {
        let image = layer_image(
            &scratch,
            "notes",
            &format!(
                "REPO {url}@{} ~/{at}",
                match at {
                    "branch" => "main".to_string(),
                    "tag" => "v1".to_string(),
                    _ => first.clone(),
                }
            ),
        );
        let repo = unpacked(&scratch, &image, &format!("/home/agent/{at}"));
        check_clone(&repo, &remote.work, commit);
        let symbolic = common::repo::git(&repo)
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .unwrap();
        let symbolic = String::from_utf8(symbolic.stdout).unwrap();
        assert_eq!(symbolic.trim(), branch.unwrap_or(""), "{at}");
    }

    let dir = scratch.project("nothing", &with_repo(&format!("REPO {url}@nope\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(
        message.contains(url.as_str()) && message.contains("`nope`"),
        "{message}"
    );

    // A commit the remote doesn't have fails, and the lock doesn't record it.
    let absent = "0123456789abcdef0123456789abcdef01234567";
    let dir = scratch.project("absent", &with_repo(&format!("REPO {url}@{absent}\n")));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains(url.as_str()), "{message}");
    assert!(source_lines(&dir).is_empty());
}

/// `ap build` asks for the branches and the tags, and for `refs/<ref>`, and
/// for no other ref. Only a ref that names neither a branch nor a tag takes a
/// list of every ref. None of it fetches a commit, though `refs/<ref>` is there.
#[test]
fn a_branch_or_a_tag_resolves_without_a_list_of_every_ref() {
    let scratch = Scratch::new("repo-ref-prefixes");
    let remote = Remote::new(&scratch, "tools");
    let [first, second] = [&remote.commits[0], &remote.commits[1]];
    let tag = ["tag", "-a", "-m", "v1", "v1", first.as_str()];
    common::repo::run(&remote.bare, &tag);
    for (name, commit) in [
        ("refs/heads/both", first),
        ("refs/tags/both", second),
        ("refs/own", first),
        ("refs/heads/own", second),
        ("refs/tags/own", second),
        ("refs/pull/1/head", first),
    ] {
        common::repo::run(&remote.bare, &["update-ref", name, commit]);
    }
    let url = &remote.url;
    for (reference, name, commit, lists_all) in [
        ("main", "refs/heads/main", second, false),
        ("v1", "refs/tags/v1", first, false),
        ("both", "refs/tags/both", second, false),
        ("heads/both", "refs/heads/both", first, false),
        ("refs/tags/v1", "refs/tags/v1", first, false),
        ("own", "refs/own", first, true),
        ("pull/1/head", "refs/pull/1/head", first, true),
        ("refs/pull/1/head", "refs/pull/1/head", first, true),
    ] {
        let source = format!("REPO {url}@{reference}\n");
        let dir = scratch.project("notes", &with_repo(&source));
        let lists = remote.server.commands("ls-refs").len();
        scratch.build(&dir, &[]);
        assert_eq!(
            source_lines(&dir),
            [format!("SOURCE {url} {reference} {name} {commit}")]
        );
        let lists = &remote.server.commands("ls-refs")[lists..];
        assert!(!lists.is_empty(), "{reference}");
        let all = lists.iter().any(|list| !list.contains("ref-prefix refs/"));
        assert_eq!(all, lists_all, "{reference}: {lists:?}");
    }
    // Each commit was fetched once, to clone it.
    assert_eq!(remote.server.commands("fetch").len(), 2);
}

// spec(REPO): A source with a subdirectory is an error, because `REPO` clones a whole repository.
#[test]
fn a_repo_source_with_a_subdirectory_fails() {
    let scratch = Scratch::new("repo-subdirectory");
    let dir = scratch.project("notes", &with_repo("REPO jgabor/agent-plus/crates\n"));
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:3: "), "{message}");
    assert!(message.contains("subdirectory"), "{message}");
}

/// Makes a git repository at `work` whose first commit holds what
/// [`fill_tools`] adds, and `README.md`, and whose second changes
/// `README.md`. Returns the commits, oldest first.
pub(super) fn local_repo(work: &Path) -> [String; 2] {
    fs::create_dir_all(work).unwrap();
    common::repo::run(work, &["init", "-q"]);
    fill_tools(work);
    let first = common::repo::commit(work, "README.md", "one\n", "one");
    [
        first,
        common::repo::commit(work, "README.md", "two\n", "two"),
    ]
}

/// The repository that the line `line` of the agent `notes` put at `at`.
fn cloned(scratch: &Scratch, line: &str, at: &str) -> PathBuf {
    let image = layer_image(scratch, "notes", line);
    unpacked(scratch, &image, at)
}

/// Whether `git` finds a ref or setting that `args` ask for in `repo`.
fn finds(repo: &Path, args: &[&str]) -> bool {
    let output = common::repo::git(repo).args(args).output().unwrap();
    output.status.success()
}

/// The clone of a local repository is its commit, whole, with none of what
/// the working tree and the index hold beside it. No `git` makes it.
// spec(Sources): In a `REPO`, a local path is a git repository, and `ap build` clones a commit of it instead (see [REPO](#repo)).
// spec(REPO): `REPO` clones the commit that a local repository's `HEAD` names when `ap build` runs.
// spec(REPO): The clone is on the branch that the ref names, or that a local repository's `HEAD` names.
// spec(REPO): When that names no branch, the clone's `HEAD` is detached at the commit.
// spec(REPO): The clone of a local repository has no `origin`, because the agent can't reach a path on your host.
// spec(REPO): In the guest, the repository belongs to the user `agent`.
// spec(REPO): By default, `REPO` stores only the pinned commit (depth 1), leaves Git LFS pointers unresolved, and does not fetch submodules.
// spec(Build): An Agentfile with no remote source needs nothing beyond the `ap` binary to build (see [Host requirements](#host-requirements)).
#[test]
fn a_local_repo_is_the_commit_its_head_names() {
    let scratch = Scratch::new("local-repo");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\n"));
    let work = dir.join("tools");
    let [_, head] = local_repo(&work);
    fs::write(work.join("README.md"), "changed\n").unwrap();
    fs::write(work.join("staged"), "staged\n").unwrap();
    common::repo::run(&work, &["add", "staged"]);
    fs::write(work.join("untracked"), "untracked\n").unwrap();
    let empty = scratch.root.join("no-programs");
    fs::create_dir_all(&empty).unwrap();
    let build = || {
        let output = scratch.ap_with(&dir, &["build"], &[("PATH", &empty)]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    };

    build();
    let image = layer_image(&scratch, "notes", "REPO ./tools");
    let agent = (guest::agent::ID as u16, guest::agent::ID as u16);
    for (path, owner) in common::erofs::read_image(&image).1 {
        let ours = path.starts_with("/home/agent");
        assert_eq!(owner, if ours { agent } else { (0, 0) }, "{path}");
    }
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &head);
    let git = |args: &[&str]| common::repo::run(&repo, args);
    assert_eq!(git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(
        git(&["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );
    assert_eq!(git(&["remote"]), "");
    assert_eq!(git(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(fs::read_to_string(repo.join("README.md")).unwrap(), "two\n");
    assert_eq!(fs::read_to_string(repo.join("big.bin")).unwrap(), POINTER);
    assert_eq!(fs::read_dir(repo.join("vendor/lib")).unwrap().count(), 0);

    common::repo::run(&work, &["checkout", "-q", "--detach"]);
    build();
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &head);
    assert!(!finds(&repo, &["symbolic-ref", "-q", "HEAD"]));
}

/// With `history`, the clone has every commit, whether the repository's
/// objects are loose or packed, and nothing that `HEAD` doesn't reach.
// spec(REPO): `history` stores the full history.
// spec(REPO): With `history`, the clone of a shallow local repository has the history that the repository has.
// spec(REPO): A change in the repository makes a new layer only when `HEAD` names another commit or another branch, or when a `REPO` with `history` finds that a shallow repository has more or less of its history.
#[test]
fn a_local_repo_with_history_has_the_history_its_repository_has() {
    let scratch = Scratch::new("local-history");
    let dir = scratch.project("notes", &with_repo("REPO ./tools history\n"));
    let work = dir.join("tools");
    let [first, _] = local_repo(&work);
    let git = |args: &[&str]| common::repo::run(&work, args);
    git(&["checkout", "-q", "-b", "other", &first]);
    let other = common::repo::commit(&work, "other", "other\n", "other");
    git(&["checkout", "-q", "main"]);
    let text = |n: usize| (0..n).map(|n| format!("line {n}\n")).collect::<String>();
    let mut head = String::new();
    for n in 40..60 {
        head = common::repo::commit(&work, "README.md", &text(n), "more");
    }
    let clone = |commits: &str| {
        scratch.build(&dir, &[]);
        let repo = cloned(&scratch, "REPO ./tools history", "/home/agent/git/tools");
        check_clone(&repo, &work, &head);
        let count = common::repo::run(&repo, &["rev-list", "--count", "HEAD"]);
        assert_eq!(count, commits);
        assert!(!finds(&repo, &["cat-file", "-e", &other]));
        repo
    };
    let repo = clone("22");
    assert!(!repo.join(".git/shallow").exists());

    git(&["repack", "-q", "-a", "-d", "-f"]);
    // The same commit is a hit, so another branch makes the layer again.
    git(&["checkout", "-q", "-b", "packed"]);
    clone("22");

    let deep = scratch.root.join("deep");
    fs::rename(&work, &deep).unwrap();
    let url = format!("file://{}", deep.display());
    common::repo::run(
        &dir,
        &["clone", "-q", "--depth=5", "--no-local", &url, "tools"],
    );
    let repo = clone("5");
    assert_eq!(
        fs::read_to_string(repo.join(".git/shallow")).unwrap(),
        fs::read_to_string(work.join(".git/shallow")).unwrap()
    );
    git(&["fetch", "-q", "--unshallow"]);
    let repo = clone("22");
    assert!(!repo.join(".git/shallow").exists());
}

// spec(REPO): The lockfile records nothing for a local repository, and each build reads its `HEAD` again.
// spec(REPO): A change in the repository makes a new layer only when `HEAD` names another commit or another branch, or when a `REPO` with `history` finds that a shallow repository has more or less of its history.
#[test]
fn only_what_head_names_makes_a_local_repo_s_layer_again() {
    let scratch = Scratch::new("local-rebuild");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\nADD ./data\n"));
    fs::write(dir.join("data"), "data\n").unwrap();
    let work = dir.join("tools");
    let [first, _] = local_repo(&work);
    let git = |args: &[&str]| common::repo::run(&work, args);
    let status = || {
        let lines = layer_lines(&scratch.build(&dir, &[]));
        let others = (lines.iter()).filter(|(_, label)| label != "REPO ./tools");
        let others: Vec<String> = others.map(|(status, _)| status.clone()).collect();
        let repo = lines.iter().find(|(_, label)| label == "REPO ./tools");
        (repo.unwrap().0.clone(), others)
    };
    assert_eq!(status().0, "built");
    assert!(source_lines(&dir).is_empty());
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();

    fs::write(work.join("README.md"), "changed\n").unwrap();
    fs::write(work.join("new"), "new\n").unwrap();
    git(&["add", "-A"]);
    git(&["branch", "other", &first]);
    git(&["tag", "v1"]);
    git(&["config", "user.name", "Someone"]);
    git(&["gc", "-q"]);
    let (repo, others) = status();
    assert_eq!(repo, "hit");
    assert!(others.iter().all(|status| status == "hit"), "{others:?}");

    let commit = common::repo::commit(&work, "README.md", "three\n", "three");
    let (repo, others) = status();
    assert_eq!(repo, "built");
    assert!(others.iter().all(|status| status == "hit"), "{others:?}");
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &commit);

    git(&["checkout", "-q", "-b", "next"]);
    assert_eq!(status().0, "built");
    let repo = cloned(&scratch, "REPO ./tools", "/home/agent/git/tools");
    let branch = common::repo::run(&repo, &["symbolic-ref", "HEAD"]);
    assert_eq!(branch, "refs/heads/next");
    let kept = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert_eq!(kept, lock);
}

/// A repository that names a program wherever its configuration, its
/// hooks, and its attributes can, and that git would run as it reads it.
// spec(REPO): `ap build` reads a local repository the way it reads any repository an agent wrote (see [SHARE](#share)), so it runs none of its hooks.
#[test]
fn a_local_repo_runs_nothing_that_its_repository_names() {
    let scratch = Scratch::new("local-hooks");
    let dir = scratch.project("notes", &with_repo("REPO ./tools history\n"));
    let work = dir.join("tools");
    let [_, head] = local_repo(&work);
    let marker = scratch.root.join("ran");
    let program = scratch.root.join("program");
    fs::write(
        &program,
        format!("#!/bin/sh\ntouch {}\ncat\n", marker.display()),
    )
    .unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&program, mode).unwrap();
    fs::create_dir_all(work.join(".git/hooks")).unwrap();
    for hook in [
        "post-index-change",
        "reference-transaction",
        "post-checkout",
    ] {
        symlink(&program, work.join(".git/hooks").join(hook)).unwrap();
    }
    let program = program.to_str().unwrap();
    for name in [
        "core.fsmonitor",
        "core.sshCommand",
        "core.alternateRefsCommand",
        "uploadpack.packObjectsHook",
        "filter.lfs.smudge",
        "filter.lfs.clean",
        "filter.lfs.process",
    ] {
        common::repo::run(&work, &["config", name, program]);
    }

    scratch.build(&dir, &[]);
    assert!(!marker.exists(), "the build ran a program");
    let repo = cloned(&scratch, "REPO ./tools history", "/home/agent/git/tools");
    assert!(!finds(&repo, &["config", "core.fsmonitor"]));
    assert!(!repo.join(".git/hooks").exists());
    // The oracle's own `git` would run what the repository names.
    fs::remove_file(work.join(".git/config")).unwrap();
    check_clone(&repo, &work, &head);
}

/// A bare repository, and one that keeps its refs in reftable, clone as any
/// other does.
// spec(REPO): A local path is the top directory of a git repository on your host, or a bare repository.
#[test]
fn a_local_repo_can_be_bare_or_keep_its_refs_in_reftable() {
    let scratch = Scratch::new("local-bare");
    let dir = scratch.project("notes", &with_repo("REPO ./tools.git\nREPO ./tables\n"));
    let work = scratch.root.join("work");
    let [_, head] = local_repo(&work);
    let from = work.to_str().unwrap();
    common::repo::run(&dir, &["clone", "-q", "--bare", from, "tools.git"]);
    let tables = ["clone", "-q", "--ref-format=reftable", from, "tables"];
    common::repo::run(&dir, &tables);
    scratch.build(&dir, &[]);
    for (line, name) in [("REPO ./tools.git", "tools"), ("REPO ./tables", "tables")] {
        let repo = cloned(&scratch, line, &format!("/home/agent/git/{name}"));
        check_clone(&repo, &work, &head);
        let branch = common::repo::run(&repo, &["symbolic-ref", "HEAD"]);
        assert_eq!(branch, "refs/heads/main");
    }
}

/// Each of these fails the build on its line, with an error that names the
/// path. A repository that a file or a symlink leads to is outside the path
/// you approved.
// spec(REPO): Any other local path is an error that names it.
// spec(REPO): In its git directory, `ap build` follows no symlink.
// spec(REPO): A local repository that keeps its git directory elsewhere, as a linked worktree and a submodule do, is an error.
// spec(REPO): So is one without an object that the clone needs, such as one that borrows objects from another repository.
// spec(REPO): So is one whose object format isn't SHA-1.
#[test]
fn a_local_repo_that_is_not_whole_in_its_directory_fails() {
    let scratch = Scratch::new("local-not-whole");
    let dir = scratch.project("notes", "");
    let work = scratch.root.join("work");
    let [_, head] = local_repo(&work);
    let from = work.to_str().unwrap();
    let git = |args: &[&str]| common::repo::run(&dir, args);
    let copy = |name: &str| {
        git(&["clone", "-q", "--no-hardlinks", from, name]);
        dir.join(name).join(".git")
    };

    fs::create_dir_all(dir.join("plain")).unwrap();
    fs::write(dir.join("file"), "file\n").unwrap();
    copy("inside");
    git(&["init", "-q", "unborn"]);
    let path = dir.join("linked");
    common::repo::run(&work, &["worktree", "add", "-q", path.to_str().unwrap()]);
    fs::create_dir_all(dir.join("symlink")).unwrap();
    symlink(work.join(".git"), dir.join("symlink/.git")).unwrap();
    let objects = copy("objects").join("objects");
    fs::remove_dir_all(&objects).unwrap();
    symlink(work.join(".git/objects"), &objects).unwrap();
    let object = Path::new("objects").join(&head[..2]).join(&head[2..]);
    let loose = copy("loose").join(&object);
    assert!(work.join(".git").join(&object).exists());
    fs::remove_file(&loose).unwrap();
    symlink(work.join(".git").join(&object), &loose).unwrap();
    git(&["clone", "-q", "--shared", from, "shared"]);
    git(&["init", "-q", "--object-format=sha256", "sha256"]);
    common::repo::commit(&dir.join("sha256"), "file", "file\n", "file");

    for (name, why) in [
        ("absent", "No such file"),
        ("plain", "isn't a git repository"),
        ("file", "isn't a git repository"),
        ("inside/bin", "isn't a git repository"),
        ("unborn", "`HEAD` names no commit"),
        ("linked", "`.git` is a file"),
        ("symlink", "is a symlink"),
        ("objects", "is a symlink"),
        ("loose", "is a symlink"),
        ("shared", "has no object"),
        ("sha256", "its object format is SHA-256"),
    ] {
        scratch.write_agentfile(&dir, &with_repo(&format!("REPO ./{name}\n")));
        let output = scratch.ap(&dir, &["build"]);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{name}: {message}");
        // A path that isn't there has no canonical form, so it is as written.
        let message = message.replace("/./", "/");
        let start = format!("Agentfile:3: {}: ", dir.join(name).display());
        assert!(message.starts_with(&start), "{name}: {message}");
        assert!(message.contains(why), "{name}: {message}");
        assert_eq!(message.lines().count(), 1, "{name}: {message}");
    }
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

// spec(Grants): | Host paths outside the build context | Text paths, `ADD`, local sources, `SHARE` |
#[test]
fn a_local_repo_outside_the_context_is_a_grant() {
    let scratch = Scratch::new("local-outside");
    let dir = scratch.project("notes", &with_repo("REPO ../tools\n"));
    let work = scratch.root.join("tools");
    let [_, head] = local_repo(&work);
    let grants = fs::read_to_string(scratch.approval(&dir, &[], "").unwrap()).unwrap();
    let grant = format!("PATH {}\n", work.display());
    assert!(grants.contains(&grant), "{grants}");

    // Without that grant, nothing is built.
    let narrower = scratch.root.join("narrower-grants");
    fs::write(&narrower, grants.replace(&grant, "")).unwrap();
    let approve = format!("--approve={}", narrower.display());
    let output = scratch.ap_command(&dir).args(["build", &approve]).output();
    let output = output.unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(scratch.agents().list().unwrap().agents.is_empty());

    scratch.build(&dir, &[]);
    let repo = cloned(&scratch, "REPO ../tools", "/home/agent/git/tools");
    check_clone(&repo, &work, &head);
}

/// A local repository has the limits of a remote one, and fails before it
/// reads an object or a pack index past them, within a fixed memory.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
#[cfg(target_os = "linux")]
#[test]
fn a_local_repo_with_an_object_or_a_pack_index_larger_than_512_mib_fails() {
    let scratch = Scratch::new("local-large");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\n"));
    let work = dir.join("tools");
    local_repo(&work);
    let fails = || {
        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        let start = format!("Agentfile:3: {}: ", work.display());
        assert!(message.starts_with(&start), "{message}");
        assert!(message.contains("larger than the limit"), "{message}");
    };
    common::repo::commit_zeros(&work, "big", (512 << 20) + 1, true);
    fails();
    common::repo::run(&work, &["reset", "-q", "--hard", "HEAD~1"]);
    common::repo::run(&work, &["repack", "-q", "-a", "-d"]);
    grow_pack_indexes(&work.join(".git/objects/pack"), (512 << 20) + 1);
    fails();
}

/// The repository's file is at the end of a chain of 2,049 deltas that each
/// make 512 MiB, in a small pack. `ap build` refuses it for the sizes the
/// deltas say, and the CPU limit only stops a hang.
// spec(REPO): `ap build` fails with an error that names a local repository when it would read more than 1 TiB of its objects in all, counted as [SHARE](#share) counts an agent's.
#[cfg(target_os = "linux")]
#[test]
fn a_local_repo_that_takes_more_than_1_tib_to_read_fails() {
    let scratch = Scratch::new("local-chain");
    let dir = scratch.project("notes", &with_repo("REPO ./tools\n"));
    let work = dir.join("tools");
    local_repo(&work);
    let tip = git::Id([1; 20]);
    plant::plant_pack(&work, &plant::chain(tip, 2049));
    let root = format!("100644 blob {tip}\tbig\n");
    let root = common::repo::run_with(&work, &["mktree", "--missing"], root.as_bytes());
    let commit = common::repo::run(&work, &["commit-tree", &root, "-m", "big"]);
    common::repo::run(&work, &["update-ref", "HEAD", &commit]);

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 60);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    let path = work.display();
    let why = "the objects take more than the limit in all to read";
    assert_eq!(message, format!("Agentfile:3: {path}: {why}\n"));
}

/// From #1057: the remote's tree names one tree from 62 entries, which
/// names one from 62, and so on, four deep, down to an empty file: about
/// 15 million entries from a few small objects. Each takes a block, so
/// `ap build` stops when the clone would take 4 GiB, within a fixed memory,
/// and the CPU limit only stops a hang.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
#[cfg(target_os = "linux")]
#[test]
fn a_repo_whose_tree_names_one_tree_many_times_fails_within_a_bound() {
    let scratch = Scratch::new("repo-wide");
    let mut remote = Remote::new(&scratch, "tools");
    common::repo::commit(&remote.work, "README", "", "README");
    common::repo::commit_wide(&remote.work, "wide", &[62, 62, 62, 62]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 600);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: the clone would take more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1057's review: the remote's tree has a hundred directories in a
/// line, each with a name of 255 bytes, over a tree that names one tree
/// from 62 entries, and so on, three deep, down to an empty file. Its
/// entries take about half a million blocks, well within 4 GiB, but the
/// path of each file below the line is 25 KiB long, so git's index of them
/// would take 6 GiB. `ap build` stops before git writes it, within a fixed
/// memory and time.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 4 GiB in the layer | Fails when what the instruction installs would take more than 4 GiB in its layer, where each file, directory, and symlink, a clone's `.git` too, takes its size in whole blocks of 4 KiB, and at least one |
#[cfg(target_os = "linux")]
#[test]
fn a_repo_whose_paths_are_long_fails_before_git_writes_its_index() {
    let scratch = Scratch::new("repo-long-paths");
    let mut remote = Remote::new(&scratch, "tools");
    let work = remote.work.clone();
    let git = |args: &[&str]| common::repo::run(&work, args);
    let mktree = |text: String| common::repo::run_with(&work, &["mktree"], text.as_bytes());
    common::repo::commit(&work, "README", "", "README");
    common::repo::commit_wide(&work, "wide", &[62, 62, 62]);
    let name = "d".repeat(255);
    let mut tree = git(&["rev-parse", "HEAD:wide"]);
    for _ in 0..100 {
        tree = mktree(format!("040000 tree {tree}\t{name}\n"));
    }
    let root = mktree(format!(
        "{}\n040000 tree {tree}\tlong\n",
        git(&["ls-tree", "HEAD"])
    ));
    let commit = git(&["commit-tree", &root, "-p", "HEAD", "-m", "long"]);
    git(&["update-ref", "HEAD", &commit]);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_cpu(&mut command, 30);
    common::repo::limit_memory(&mut command, 2 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert_eq!(
        message,
        format!(
            "Agentfile:3: {}: the clone would take more than 4 GiB\n",
            remote.url
        )
    );
}

/// From #1057: the remote's commit holds `big`, a byte more than 512 MiB
/// of zeros, which git compresses to about half a MiB. `ap build` fails
/// before it inflates it, within a fixed memory.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
#[cfg(target_os = "linux")]
#[test]
fn a_repo_with_an_object_larger_than_512_mib_fails_before_it_reads_it() {
    let scratch = Scratch::new("repo-large-object");
    let mut remote = Remote::new(&scratch, "tools");
    common::repo::commit_zeros(&remote.work, "big", (512 << 20) + 1, false);
    remote.push();
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: ", remote.url)),
        "{message}"
    );
    assert!(message.contains("larger than the limit"), "{message}");
}

/// From #1240: a build fetches the remote into one pack in the download
/// cache, whose index is then a byte more than 512 MiB long, as
/// `oversize_pack_indexes` makes it. Or each of two indexes is 512 MiB
/// long, which the limit allows alone but not in all. A new destination
/// misses the layer, so the next build reads the cached fetch, and fails
/// before it reads an index, within a fixed memory.
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): | 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
#[cfg(target_os = "linux")]
#[test]
fn a_repo_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("repo-large-{case}"));
        let remote = Remote::new(&scratch, "tools");
        let line = format!("REPO {}\n", remote.url);
        let dir = scratch.project("notes", &with_repo(&line));
        scratch.build(&dir, &[]);

        let why = oversize_pack_indexes(&scratch, &remote, case == "indexes");
        scratch.write_agentfile(&dir, &with_repo(&format!("REPO {} ~/tools\n", remote.url)));

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        assert_eq!(message, format!("Agentfile:3: {}: {why}\n", remote.url));
    }
}

/// Grows the pack indexes of `remote`'s fetch in the download cache past
/// the limit, which costs almost nothing as sparse files: its one index to
/// a byte more than 512 MiB, or, when `in_all`, each of two to 512 MiB,
/// after a second pack holds the commit. Returns why `ap build` refuses
/// them.
#[cfg(target_os = "linux")]
pub(super) fn oversize_pack_indexes(scratch: &Scratch, remote: &Remote, in_all: bool) -> String {
    let fetched = scratch.home.join(".cache/ap/git").join(remote.head());
    if in_all {
        let head = format!("{}\n", remote.head());
        let args = ["pack-objects", "-q", "objects/pack/pack"];
        common::repo::run_with(&fetched, &args, head.as_bytes());
    }
    let pack = fetched.join("objects/pack");
    let each = if in_all { 512 << 20 } else { (512 << 20) + 1 };
    let indexes = grow_pack_indexes(&pack, each);
    assert_eq!(indexes.len(), if in_all { 2 } else { 1 });
    match in_all {
        false => format!("{} is larger than the limit", indexes[0].display()),
        true => format!(
            "the pack indexes in {} are larger than the limit in all",
            pack.display()
        ),
    }
}

/// Makes each pack index in `pack` a sparse file of `size` bytes, and returns
/// them.
#[cfg(target_os = "linux")]
pub(super) fn grow_pack_indexes(pack: &Path, size: u64) -> Vec<PathBuf> {
    let indexes = fs::read_dir(pack)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|it| it == "idx"))
        .collect::<Vec<_>>();
    for idx in &indexes {
        let writable = std::os::unix::fs::PermissionsExt::from_mode(0o644);
        fs::set_permissions(idx, writable).unwrap();
        let idx = fs::OpenOptions::new().write(true).open(idx);
        idx.unwrap().set_len(size).unwrap();
    }
    indexes
}

/// From #1424: as `a_repo_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it`,
/// but on the first build. The `git` on the `PATH` grows what its fetch
/// wrote, before `ap build` reads it, the same two ways. The build fails
/// before it reads an index, within a fixed memory.
// spec(Sources): | 512 MiB per object or pack index | `ap build` reads none of the source's objects or pack indexes larger than 512 MiB |
// spec(Sources): Past any of the limits below on a remote source, or on a local one for a `REPO`, `ap build` fails with an error that names the source.
// spec(Sources): | 512 MiB for pack indexes in all | Fails before `ap build` reads a pack index when the source's are larger than 512 MiB in all |
#[cfg(target_os = "linux")]
#[test]
fn a_fetch_with_a_pack_index_larger_than_512_mib_fails_before_it_reads_it() {
    for case in ["index", "indexes"] {
        let scratch = Scratch::new(&format!("fetch-large-{case}"));
        let remote = Remote::new(&scratch, "tools");
        let program = scratch.root.join("bin/git");
        let git = scratch.root.join("git");
        fs::rename(&program, &git).unwrap();
        let git = git.display();
        // A second pack holds the commit, which is the fetch's last word.
        let second = match case {
            "index" => String::new(),
            _ => format!(
                "echo \"$last\" | {git} --git-dir=\"$dir\" pack-objects -q \
                 \"$dir/objects/pack/pack\" >/dev/null || exit\n"
            ),
        };
        let each = match case {
            "index" => (512 << 20) + 1,
            _ => 512 << 20,
        };
        let script = format!(
            "#!/bin/sh\n{git} \"$@\" || exit\n\
             fetch= dir= last=\n\
             for word; do\n\
             \t[ \"$last\" = --git-dir ] && dir=$word\n\
             \t[ \"$word\" = fetch ] && fetch=1\n\
             \tlast=$word\n\
             done\n\
             [ -n \"$fetch\" ] || exit 0\n\
             {second}\
             for idx in \"$dir\"/objects/pack/*.idx; do\n\
             \tchmod 644 \"$idx\" && truncate -s {each} \"$idx\" || exit\n\
             done\n"
        );
        fs::write(&program, script).unwrap();
        let runnable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(&program, runnable).unwrap();
        let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

        let mut command = scratch.command(&dir, &["build"], &[], "");
        common::repo::limit_memory(&mut command, 1 << 30);
        let output = command.output().unwrap();

        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        let partial = scratch.home.join(".cache/ap/git/.partial.");
        let (start, end) = match case {
            "index" => ("", ".idx is larger than the limit\n"),
            _ => (
                "the pack indexes in ",
                " are larger than the limit in all\n",
            ),
        };
        let start = format!("Agentfile:3: {}: {start}{}", remote.url, partial.display());
        assert!(message.starts_with(&start), "{message}");
        assert!(message.ends_with(end), "{message}");
    }
}

/// From #1231: the remote's commit holds `big`, 64 KiB more than 512 MiB of
/// zeros, as a delta of a few KiB that copies a blob of 64 KiB over and
/// over. The `git` that fetches it fails before it inflates it, within a
/// fixed memory, where it would otherwise fetch it whole.
// spec(Sources): As `git` fetches, it holds no object larger than 512 MiB in memory.
// spec(Sources): A fetch that would hold one fails with an error that names the source.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_a_delta_larger_than_512_mib_fails_as_git_fetches_it() {
    let scratch = Scratch::new("repo-large-delta");
    let remote = Remote::new(&scratch, "tools");
    common::repo::commit_deltas(&remote.bare, &[&["big"]], (512 << 20) + (64 << 10));
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));

    let mut command = scratch.command(&dir, &["build"], &[], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    let message = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(
        message.starts_with(&format!("Agentfile:3: {}: git fetch failed: ", remote.url)),
        "{message}"
    );
    assert!(message.contains("over limit"), "{message}");
}

/// From #1231's review: as above, but `big` is exactly 512 MiB, beside the
/// skills that the line installs. The `git` that fetches it holds it, and
/// the build passes, within a fixed memory.
// spec(Sources): As `git` fetches, it holds no object larger than 512 MiB in memory.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_a_delta_of_512_mib_fetches() {
    let scratch = Scratch::new("skill-delta-512-mib");
    let remote = skills_remote(&scratch);
    common::repo::commit_deltas(&remote.bare, &[&["big"]], 512 << 20);
    let proxy = common::git_server::Proxy::start(remote.server.port);
    let via = PathBuf::from(proxy.url());
    let line = "SKILL skillful/skills/skills@main\n";
    let dir = scratch.project("notes", &with_repo(line));

    let mut command = scratch.command(&dir, &["build"], &[("https_proxy", &via)], "");
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
}

/// From #1409: the remote's commit holds four blobs of 480 MiB, each a
/// delta against a base of its own, which come to more than the limit
/// together, in a private source whose fetch reads your global configuration, which
/// asks git to resolve deltas in 16 threads. The `git` that fetches them
/// holds one at a time, and the build passes.
// spec(Sources): As `git` fetches, it holds no object larger than 512 MiB in memory.
// spec(Sources): `git` resolves the objects it fetches one at a time, whatever your `git` configuration says.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_deltas_of_480_mib_on_several_bases_fetches() {
    let chains: [&[&str]; 4] = [&["a"], &["b"], &["c"], &["d"]];
    fetches_within_memory(
        "skill-deltas-bases",
        &chains,
        480 << 20,
        "[pack]\n\tthreads = 16\n",
    );
}

/// From #1409: as above, but five blobs of about 240 MiB, each a delta
/// against the one before, which git would otherwise keep, as the bases of
/// the next, in the cache your global configuration makes 4 GiB.
// spec(Sources): `git` resolves the objects it fetches one at a time, whatever your `git` configuration says.
// spec(Sources): Beside the one it resolves and its base, it keeps no more than 96 MiB of them in memory.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_source_with_a_chain_of_deltas_of_240_mib_fetches() {
    let chains: [&[&str]; 1] = [&["a", "b", "c", "d", "e"]];
    let cache = "[core]\n\tdeltaBaseCacheLimit = 4g\n";
    fetches_within_memory("skill-deltas-chain", &chains, 240 << 20, cache);
}

/// Builds a private `SKILL` source whose commit holds `chains` of `size`,
/// as [`common::repo::commit_deltas`] commits them, with your credentials
/// and `config` at the end of your global configuration, and checks that
/// it passes within 1 GiB of memory.
#[cfg(target_os = "linux")]
fn fetches_within_memory(name: &str, chains: &[&[&str]], size: u64, config: &str) {
    let scratch = Scratch::new(name);
    let remote = Remote::serve_at(
        &scratch,
        "skillful/hidden",
        Access::Password(SIGNED_IN),
        |work| {
            skill(&work.join("skills/alpha"));
            common::repo::run(work, &["add", "."]);
        },
    );
    common::repo::commit_deltas(&remote.bare, chains, size);
    let marker = credential_helper(&scratch);
    append(&scratch.home.join(".gitconfig"), config);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("SKILL {url}\n")));
    let grant = format!("CREDENTIALS {url}\n");

    let mut command = scratch.command(&dir, &["build"], &[], &grant);
    common::repo::limit_memory(&mut command, 1 << 30);
    let output = command.output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(marker.exists(), "the credential helper didn't run");
}

/// An `ap build` in a process group of its own, which is fetching a `REPO`
/// from a server that never answers. Dropping it kills the group, with the
/// `git` in it.
struct Fetching {
    ap: common::Started,
    connection: Option<TcpStream>,
}

impl Fetching {
    fn start(scratch: &Scratch) -> Fetching {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // A commit needs no `git ls-remote`, so the fetch is what connects.
        let commit = "0123456789012345678901234567890123456789";
        let line = format!("REPO https://localhost:{port}/tools@{commit}\n");
        let dir = scratch.project("fetching", &with_repo(&line));
        let ap = scratch
            .command(&dir, &["build"], &[], "")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut fetching = Fetching {
            ap: common::Started(Some(ap)),
            connection: None,
        };
        listener.set_nonblocking(true).unwrap();
        common::wait_until("the fetch", || {
            assert!(!fetching.ap.exited(), "the build ended before it fetched");
            fetching.connection = listener.accept().ok().map(|(stream, _)| stream);
            fetching.connection.is_some()
        });
        fetching
    }
}

impl Drop for Fetching {
    fn drop(&mut self) {
        if self.ap.exited() {
            return;
        }
        let group = -(self.ap.id() as i32);
        // SAFETY: this call takes plain integers, and `ap`, which nothing has
        // reaped, leads a process group of its own.
        assert_eq!(unsafe { libc::kill(group, libc::SIGKILL) }, 0);
    }
}

// spec(Build): `ap build` also removes what a killed `ap build` left unfinished in the download cache, and keeps what another build is still fetching.
#[test]
fn a_build_frees_what_a_killed_fetch_left_in_the_cache() {
    let scratch = Scratch::new("repo-killed-fetch");
    let git = scratch.cache().join("git");
    drop(Fetching::start(&scratch));
    assert_ne!(unfinished(&git), [""; 0], "the kill left nothing");
    scratch.build_offline();
    assert_eq!(unfinished(&git), [""; 0]);
}

// spec(Build): `ap build` also removes what a killed `ap build` left unfinished in the download cache, and keeps what another build is still fetching.
#[test]
fn a_build_keeps_what_another_is_still_fetching() {
    let scratch = Scratch::new("repo-live-fetch");
    let unfinished = || [scratch.cache(), scratch.cache().join("git")].map(|dir| unfinished(&dir));
    let _fetching = Fetching::start(&scratch);
    let _download = download(&scratch);
    let live = unfinished();
    assert!(live.iter().all(|names| !names.is_empty()), "{live:?}");
    scratch.build_offline();
    assert_eq!(unfinished(), live);
}
