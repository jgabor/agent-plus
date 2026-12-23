//! An agent built with `OS minimal` boots on the pinned OS layer, which `ap
//! build` downloads from its release once. The gate's test starts from the
//! layer the tree keeps, so it makes no request. Only the nightly job runs the
//! test that downloads it from the real release.
//!
//! Each tier's pinned layers also boot straight from the store, to check in
//! the guest how the images are made: from Debian 13 at one snapshot, on our
//! kernel and init, with no bootloader.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use agentfile::Os;
use ap::boot::{self, Guest, Layer, Report};
use ap::{fetch, lock};
use guest::protocol::ToGuest;
use store::{Agents, Layers};
use t1::scratch::{Run, Scratch};
use t1::{guest_binary, kernel, os, sha256};
use vmm::deadline::Deadline;

/// A guard against a hang, far past the few seconds a boot of the
/// `desktop` tier's layers and its command takes.
const TIMEOUT: Duration = Duration::from_secs(180);
const AGENTFILE: &str = "AGENT claude\nOS minimal\nNETWORK -\nPOLICY -\n";
const GRANTS: &str = "AGENT claude\nNETWORK -\nPOLICY -\n";
/// The SHA-256 digest of the empty file, which stands in for the harness that
/// each agent locks. The guest command doesn't start it.
const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// A shell runs git and a coreutils program, and finds the CA bundle that
/// programs verify HTTPS servers with.
const COMMAND: &[&str] = &[
    "/bin/sh",
    "-c",
    "PATH=/usr/bin:/bin && git --version && ls --version \
     && test -s /etc/ssl/certs/ca-certificates.crt && echo bundle",
];

/// Builds the agent in `dir` with a static `ap`, with only `HOME` in its
/// environment, and returns what it printed.
fn build(home: &Path, dir: &Path, grants: &Path) -> String {
    let mut approve = std::ffi::OsString::from("--approve=");
    approve.push(grants);
    let output = Command::new(guest_binary::ap())
        .arg("build")
        .arg(approve)
        .arg(dir)
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// An agent's directory, with a lockfile that pins the harness that the
/// download cache under `home` holds.
fn project(root: &Path, home: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Agentfile"), AGENTFILE).unwrap();
    fs::write(
        dir.join("Agentfile.lock"),
        format!("HARNESS claude 0.0.0 {EMPTY}\n"),
    )
    .unwrap();
    let cache = home.join(".cache/ap");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join(EMPTY), "").unwrap();
    dir
}

/// A new directory for one test's home and agents, with the grants file
/// that approves them.
fn scratch(test: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("os-{test}-{}", process::id()));
    let _ = fs::remove_dir_all(&root);
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let grants = root.join("grants");
    fs::write(&grants, GRANTS).unwrap();
    (root, home, grants)
}

/// The layers of the agent `name` in the store under `home`, after checking
/// that the pinned OS layer is the first.
fn layers(home: &Path, name: &str) -> Vec<store::Layer> {
    let layers = Agents::new(home.join(".local/share/ap"))
        .get(name)
        .unwrap()
        .unwrap()
        .layers;
    assert_eq!(layers[0].digest, fetch::os("minimal").sha256);
    layers
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
#[ignore = "downloads from the real release, which only the nightly job does"]
fn ap_build_downloads_the_pinned_os_layer_once_for_two_agents() {
    let (root, home, grants) = scratch("fetch");
    let (one, two) = (project(&root, &home, "one"), project(&root, &home, "two"));

    let first = build(&home, &one, &grants);
    assert!(first.starts_with("fetched OS minimal\n"), "{first}");
    let second = build(&home, &two, &grants);
    assert!(second.starts_with("hit OS minimal\n"), "{second}");
    layers(&home, "one");
    layers(&home, "two");
    fs::remove_dir_all(&root).unwrap();
}

// spec(OS): | `minimal` | The harness, a shell, git, and coreutils |
// spec(OS): `minimal` holds Debian's CA certificates, in `/etc/ssl/certs/ca-certificates.crt`, so programs in the guest can verify HTTPS servers.
#[test]
fn an_os_minimal_agent_boots_with_a_shell_git_and_coreutils() {
    let (root, home, grants) = scratch("boot");
    let store = home.join(".local/share/ap");
    os::put(&store);
    let dir = project(&root, &home, "one");

    let out = build(&home, &dir, &grants);
    assert!(out.starts_with("hit OS minimal\n"), "{out}");

    let stored = Layers::new(&store);
    let disks: Vec<Layer> = layers(&home, "one")
        .iter()
        .map(|layer| Layer {
            digest: layer.digest.clone(),
            disk: Box::new(stored.get(&layer.digest).unwrap()),
        })
        .collect();
    fs::remove_dir_all(&root).unwrap();

    let stdout = run(disks, COMMAND);
    assert!(stdout.starts_with("git version 2."), "{stdout}");
    assert!(stdout.contains("ls (GNU coreutils) "), "{stdout}");
    assert!(stdout.ends_with("\nbundle\n"), "{stdout}");
}

/// Boots `layers` with the pinned kernel and `ap` as the init, runs `argv`
/// in the guest, checks that it succeeded, and returns what it printed.
fn run(layers: Vec<Layer>, argv: &[&str]) -> String {
    let kernel = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let guest = Guest {
        kernel: (&kernel).into(),
        init: (&init).into(),
        files: &[],
        layers,
        request: Some(ToGuest::Run {
            argv: argv.iter().map(|arg| arg.as_bytes().to_vec()).collect(),
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: None,
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let status = boot::boot(guest, |report| match report {
        Report::Ready(_)
        | Report::Exec(..)
        | Report::ExecTook(_)
        | Report::Open(_)
        | Report::Call(..) => {}
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
    });
    let stdout = String::from_utf8_lossy(&stdout).into_owned();
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(
        status.unwrap(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

/// Boots the pinned OS layers `names`, lowest first, runs `script` in the
/// guest's shell, and returns what it printed.
fn run_on(test: &str, names: &[&str], script: &str) -> String {
    let (root, home, _) = scratch(test);
    let store = home.join(".local/share/ap");
    os::put_desktop(&store);
    let stored = Layers::new(&store);
    let layers = names
        .iter()
        .map(|name| {
            let digest = fetch::os(name).sha256.to_owned();
            let disk = stored.open(&digest).unwrap();
            Layer {
                digest,
                disk: Box::new(disk),
            }
        })
        .collect::<Vec<_>>();
    // The layers are open, so the store can go before the guest boots.
    fs::remove_dir_all(&root).unwrap();
    run(layers, &["/bin/sh", "-c", script])
}

/// The names of the layers of the OS image of `os`, lowest first.
fn tier(os: Os) -> Vec<&'static str> {
    lock::pinned(os)
        .iter()
        .map(|image| image.layer.name())
        .collect()
}

/// The package lines that `dpkg-query -W` printed in `out`, after the line
/// `packages`.
fn packages(out: &str) -> Vec<&str> {
    out.split_once("packages\n").unwrap().1.lines().collect()
}

/// Checks that `listed`, the sources of the root's apt, names Debian 13's
/// three suites in the archive at one snapshot.debian.org timestamp, and
/// returns it.
fn one_snapshot(listed: &str) -> String {
    let snapshot = (listed.lines().next())
        .and_then(|line| line.strip_prefix("deb http://snapshot.debian.org/archive/debian/"))
        .and_then(|rest| rest.split_once(' '))
        .map(|(snapshot, _)| snapshot)
        .unwrap_or_else(|| panic!("{listed}"));
    let expected: String = [
        ("debian", "trixie"),
        ("debian", "trixie-updates"),
        ("debian-security", "trixie-security"),
    ]
    .iter()
    .map(|(archive, suite)| {
        format!("deb http://snapshot.debian.org/archive/{archive}/{snapshot} {suite} main\n")
    })
    .collect();
    assert_eq!(listed, expected);
    expected
}

// spec(OS): The userland comes from Debian 13 ("trixie"), at one snapshot.debian.org timestamp per `ap` release, so arm64 and x86_64 get the same package versions.
#[test]
fn every_tier_comes_from_debian_13_at_the_one_snapshot() {
    // An upper layer holds only what differs from the layers under it, so
    // a layer built at another snapshot would show its own sources here.
    let mut sources = None;
    let script = "PATH=/usr/bin:/bin && cat /etc/debian_version /etc/apt/sources.list \
                  && ls /etc/apt/sources.list.d && echo packages && dpkg-query -W";
    let mut lower: Vec<String> = Vec::new();
    for os in [Os::Minimal, Os::Standard, Os::Desktop] {
        let out = run_on("snapshot", &tier(os), script);
        let (version, rest) = out.split_once('\n').unwrap();
        assert!(version.starts_with("13."), "{os:?}: {out}");
        let (listed, _) = rest.split_once("packages\n").unwrap();
        let sources = sources.get_or_insert_with(|| one_snapshot(listed));
        assert_eq!(listed, sources, "{os:?}");
        // Each package of a lower tier keeps its version.
        let packages = packages(&out);
        for package in &lower {
            assert!(packages.contains(&package.as_str()), "{os:?}: {package}");
        }
        lower = packages.into_iter().map(str::to_owned).collect();
    }
}

// spec(OS): The kernel (built with our own configuration) and the init (part of `ap`, written in Rust; there is no systemd) are ours.
// spec(OS): The VMM boots them directly; there is no installer or bootloader.
#[test]
fn the_desktop_tier_boots_our_kernel_and_init_with_no_bootloader() {
    let script = "PATH=/usr/bin:/bin && uname -r && sha256sum /proc/1/exe \
                  && cat /proc/cmdline && (ls -A /boot 2>/dev/null || true) && echo boot \
                  && for path in /proc/modules /sbin/init /lib/systemd/systemd \
                  /usr/lib/systemd/systemd /usr/bin/systemctl; do \
                  if test -e $path; then echo $path; fi; done \
                  && echo packages && dpkg-query -W -f '${Package}\\n'";
    let out = run_on("ours", &tier(Os::Desktop), script);
    let mut lines = out.lines();

    // The kernel is the one we pin, whose release our configuration names,
    // and which builds in no modules, where a distribution's kernel has them.
    let release = kernel::release();
    assert!(release.contains("-ap."), "{release}");
    assert_eq!(lines.next(), Some(release), "{out}");

    // The process with ID 1 is the `ap` the VMM loaded.
    let ap = store::sha256(&fs::read(guest_binary::ap()).unwrap());
    assert_eq!(
        lines.next(),
        Some(format!("{ap}  /proc/1/exe").as_str()),
        "{out}"
    );

    // A bootloader would have added `BOOT_IMAGE` to the command line, and
    // the VMM's comes first.
    let command_line = lines.next().unwrap();
    assert!(command_line.starts_with("console=ttyS0 "), "{out}");
    assert!(!command_line.contains("BOOT_IMAGE"), "{out}");

    // There is nothing to boot from, no init but ours, and no package that
    // installs or boots a system.
    assert_eq!(lines.next(), Some("boot"), "{out}");
    assert_eq!(lines.next(), Some("packages"), "{out}");
    for package in lines {
        for bootish in [
            "systemd",
            "grub",
            "shim",
            "syslinux",
            "extlinux",
            "linux-image",
            "debian-installer",
            "installation-",
        ] {
            assert!(!package.starts_with(bootish), "{package}");
        }
    }
}

/// The version of Rust that a project asks for, which no image has.
const OTHER_RUST: &str = "1.42.0";
const RUST_TARGET: &str = "x86_64-unknown-linux-gnu";

/// Makes in `root` what Rust's server has for the version [`OTHER_RUST`]: the
/// channel's manifest, and a `rustc` that is a script. rustup asks for both
/// by the paths of `static.rust-lang.org`, and checks their digests.
fn other_rust(root: &Path) {
    let dist = root.join("dist");
    let package = format!("rustc-{OTHER_RUST}-{RUST_TARGET}");
    let files = root.join(&package);
    fs::create_dir_all(files.join("rustc/bin")).unwrap();
    fs::create_dir_all(&dist).unwrap();
    for (path, text) in [
        ("rust-installer-version", "3\n"),
        ("components", "rustc\n"),
        ("rustc/manifest.in", "file:bin/rustc\n"),
        ("rustc/bin/rustc", "#!/bin/sh\necho the other rustc\n"),
    ] {
        fs::write(files.join(path), text).unwrap();
    }
    let program = files.join("rustc/bin/rustc");
    fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
    let archive = dist.join(format!("{package}.tar.gz"));
    let packed = Command::new("tar")
        .args([
            "-czf",
            archive.to_str().unwrap(),
            "-C",
            root.to_str().unwrap(),
            &package,
        ])
        .status()
        .unwrap();
    assert!(packed.success(), "{packed}");
    let hash = sha256(&archive);
    let manifest = format!(
        "manifest-version = \"2\"\ndate = \"2020-03-12\"\n\
         [pkg.rust]\nversion = \"{OTHER_RUST}\"\n\
         [pkg.rust.target.{RUST_TARGET}]\navailable = true\n\
         url = \"https://static.rust-lang.org/dist/{package}.tar.gz\"\nhash = \"{hash}\"\n\
         [[pkg.rust.target.{RUST_TARGET}.components]]\n\
         pkg = \"rustc\"\ntarget = \"{RUST_TARGET}\"\n\
         [pkg.rustc]\nversion = \"{OTHER_RUST}\"\n\
         [pkg.rustc.target.{RUST_TARGET}]\navailable = true\n\
         url = \"https://static.rust-lang.org/dist/{package}.tar.gz\"\nhash = \"{hash}\"\n\
         [profiles]\nminimal = [\"rustc\"]\n"
    );
    let channel = dist.join(format!("channel-rust-{OTHER_RUST}.toml"));
    fs::write(&channel, manifest).unwrap();
    let digest = format!("{}  {}\n", sha256(&channel), channel.display());
    fs::write(channel.with_extension("toml.sha256"), digest).unwrap();
}

/// Serves the files under `root` over HTTP on your host's loopback, and
/// returns the port, and the path of each request.
fn serve_files(root: PathBuf) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&asked);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = BufReader::new(stream);
            let (mut line, mut header) = (String::new(), String::new());
            if stream.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            while stream.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                header.clear();
            }
            let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
            let found = fs::read(root.join(path.trim_start_matches('/')));
            noted.lock().unwrap().push(path);
            let status = if found.is_ok() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let body = found.unwrap_or_default();
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let stream = stream.get_mut();
            let _ = stream
                .write_all(head.as_bytes())
                .and_then(|()| stream.write_all(&body));
        }
    });
    (port, asked)
}

/// Uses each toolchain, from where the version managers put their defaults:
/// builds a C, a Rust, and a Go program, with no network, and prints what
/// each says.
const USE_TOOLCHAINS: &str = r#"set -e
mkdir ~/try && cd ~/try
git --version; bash --version | head -n 1; ls --version | head -n 1
curl --version | head -n 1; rg --version | head -n 1
echo 'int puts(const char *); int main(void) { return puts("made with gcc") < 0; }' > c.c
printf 'c: c.c\n\tgcc -o c c.c\n' > Makefile
make -s c && ./c
pkg-config --version | sed 's/^/pkg-config /'
rustup default | sed 's/^/rustup has /'
echo 'fn main() { println!("made with rustc"); }' > r.rs && rustc r.rs && ./r
cargo --version
printf 'package main\nfunc main() { println("made with go") }\n' > g.go && go run g.go 2>&1
uv --version
uv run python -c 'print("made with python")'
python3 -c 'print("made with python3")'
vp --version | head -n 1
node -e 'console.log("made with node")'
npm --version | sed 's/^/npm /'
"#;

/// How each line that [`USE_TOOLCHAINS`] prints starts.
const TOOLCHAINS_SAY: [&str; 17] = [
    "git version ",
    "GNU bash, version ",
    "ls (GNU coreutils) ",
    "curl ",
    "ripgrep ",
    "made with gcc",
    "pkg-config ",
    "rustup has 1.",
    "made with rustc",
    "cargo 1.",
    "made with go",
    "uv ",
    "made with python",
    "made with python3",
    "vp v",
    "made with node",
    "npm ",
];

// spec(OS): The `standard` toolchains are git, bash, coreutils, curl, ripgrep, a C build toolchain (gcc, make, pkg-config), Rust (through rustup), Go, Python (through uv), and Node.js (through Vite+, `vp`).
// spec(OS): The version managers come with a default version installed.
// spec(OS): A project that asks for another version (for example, through `rust-toolchain.toml` or `.python-version`) gets it downloaded at run time, where `NETWORK` allows.
// spec(OS): Those downloads are not in the lockfile.
#[test]
fn the_standard_toolchains_work_and_download_a_version_that_a_project_asks_for() {
    let directory = env!("CARGO_TARGET_TMPDIR");
    let scratch = Scratch::new(directory, "os-standard", os::put_desktop, TIMEOUT);
    let mirror = scratch.root.join("mirror");
    other_rust(&mirror);
    let (port, asked) = serve_files(mirror);
    // The managers' own variables name your host in place of their servers.
    let from = format!("http://host.ap.internal:{port}");
    let lines = format!(
        "AGENT claude:0.0.0\nOS standard\nNETWORK -\nENV FAKE_HARNESS_SLEEP 300\n\
         ENV RUSTUP_DIST_SERVER {from}\nENV UV_PYTHON_INSTALL_MIRROR {from}/python\n\
         ENV UV_HTTP_RETRIES 0\n\
         ADD ./project\n"
    );
    let dir = scratch.root.join("tools");
    fs::create_dir_all(dir.join("project")).unwrap();
    for (file, text) in [
        (
            "rust-toolchain.toml",
            format!("[toolchain]\nchannel = \"{OTHER_RUST}\"\n"),
        ),
        (".python-version", "3.9\n".to_owned()),
    ] {
        fs::write(dir.join("project").join(file), text).unwrap();
    }
    let sh = |name: &str, script: &str| {
        let output = scratch.ap(&["exec", name, "sh", "-c", script]);
        let all = [output.stdout, output.stderr].concat();
        (output.status.code(), String::from_utf8(all).unwrap())
    };
    let start = || {
        let mut command = scratch.command(&["run", "tools", "-p", "go"]);
        Run::start(&scratch, &mut command)
    };
    let rust = "cd ~/project && rustc --version";
    let python = "cd ~/project && uv run python --version";

    scratch.build("tools", &lines);
    let run = start();
    let (status, said) = sh(&run.name, USE_TOOLCHAINS);
    assert_eq!(status, Some(0), "{said}");
    let said: Vec<&str> = said.lines().collect();
    assert_eq!(said.len(), TOOLCHAINS_SAY.len(), "{said:#?}");
    for (line, starts) in said.iter().zip(TOOLCHAINS_SAY) {
        assert!(line.starts_with(starts), "{starts}: {said:#?}");
    }
    // `NETWORK` allows no download yet.
    for script in [rust, python] {
        let (status, said) = sh(&run.name, script);
        assert_ne!(status, Some(0), "{said}");
    }
    assert_eq!(*asked.lock().unwrap(), Vec::<String>::new());
    drop(run);

    // Each manager asks for the version its file names once a rule allows
    // it, and the lockfile stays as the build wrote it.
    scratch.build("tools", &format!("{lines}NETWORK +host.ap.internal\n"));
    let lock = || fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    let before = lock();
    let run = start();
    let (status, said) = sh(&run.name, rust);
    assert_eq!(status, Some(0), "{said}");
    assert!(said.contains("the other rustc\n"), "{said}");
    // uv's own list has the digest of each archive, so the check serves none,
    // and the request shows what uv asks for.
    let (status, said) = sh(&run.name, python);
    assert_ne!(status, Some(0), "{said}");
    let asked = asked.lock().unwrap();
    let archive = format!("/dist/rustc-{OTHER_RUST}-{RUST_TARGET}.tar.gz");
    assert!(asked.contains(&archive), "{asked:?}");
    let last = asked.last().unwrap();
    assert!(
        last.starts_with("/python/") && last.contains("/cpython-3.9."),
        "{asked:?}"
    );
    assert_eq!(lock(), before);
    for version in [OTHER_RUST, "cpython-3.9"] {
        assert!(!before.contains(version), "{before}");
    }
}

/// Sample uncompressed layer bytes for testing [`os::seed_in`] without network
/// downloads.
const SEED_DATA: &[u8] = b"os layer seed test bytes\n";

/// A clean temporary directory for one seed test.
fn seed_scratch(test: &str) -> PathBuf {
    let root =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("os-seed-{test}-{}", process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

/// Calls [`os::seed_in`] with a fetch closure that writes [`SEED_DATA`],
/// returning the seed directory, how it was produced, and how many times
/// `fetch` ran.
fn seed_sample(dir: &Path, digest: &str) -> (PathBuf, os::Seed, usize) {
    let mut fetches = 0;
    let (seed, kind) = os::seed_in(dir, digest, |download| {
        fetches += 1;
        fs::write(download, SEED_DATA).unwrap();
    });
    (seed, kind, fetches)
}

/// Calls [`os::seed_in`] while holding an exclusive lock on `os-<digest>.lock`,
/// proving the stamped fast path neither serializes on the lock nor calls
/// `fetch`.
fn assert_stamped_without_lock(dir: &Path, digest: &str) -> PathBuf {
    let lock = File::create(dir.join(format!("os-{digest}.lock"))).unwrap();
    lock.lock().unwrap();
    let (tx, rx) = mpsc::channel();
    let dir_owned = dir.to_path_buf();
    let digest_owned = digest.to_owned();
    let worker = thread::spawn(move || {
        let result = os::seed_in(&dir_owned, &digest_owned, |_| {
            panic!("fast path should not fetch");
        });
        let _ = tx.send(result);
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok((seed, kind)) => {
            drop(lock);
            worker.join().unwrap();
            assert_eq!(kind, os::Seed::Stamped);
            seed
        }
        Err(RecvTimeoutError::Disconnected) => {
            drop(lock);
            worker.join().unwrap();
            panic!("worker exited without sending a seed result");
        }
        Err(RecvTimeoutError::Timeout) => {
            drop(lock);
            let _ = worker.join();
            panic!("seed_in blocked on os-{digest}.lock instead of taking the fast path");
        }
    }
}

/// Checks that `seed` holds valid `zstd-layers` and `plain-layers` copies of
/// [`SEED_DATA`].
fn assert_valid_sample_seed(seed: &Path, digest: &str) {
    let layers = Layers::new(seed);
    assert_eq!(layers.get(digest).unwrap(), SEED_DATA);
    assert_eq!(
        fs::read(seed.join("plain-layers").join(digest)).unwrap(),
        SEED_DATA
    );
}

/// Checks that [`os::seed_in`] falls back to full validation without fetching,
/// refreshes the stamp, and restores the lockless fast path.
fn assert_revalidated(dir: &Path, digest: &str, case: &str) {
    let (_, kind, fetches) = seed_sample(dir, digest);
    assert_eq!(kind, os::Seed::Validated, "{case}");
    assert_eq!(fetches, 0, "{case}");
    assert_stamped_without_lock(dir, digest);
}

/// Checks that [`os::seed_in`] re-fetches and rebuilds `seed`, restores valid
/// layer files, and restores the lockless fast path.
fn assert_rebuilt(dir: &Path, seed: &Path, digest: &str, case: &str) {
    let (_, kind, fetches) = seed_sample(dir, digest);
    assert_eq!(kind, os::Seed::Rebuilt, "{case}");
    assert_eq!(fetches, 1, "{case}");
    assert_valid_sample_seed(seed, digest);
    assert_stamped_without_lock(dir, digest);
}

#[test]
fn an_unchanged_seed_hits_the_stamped_fast_path_without_locking() {
    let dir = seed_scratch("fast-path");
    let digest = store::sha256(SEED_DATA);

    let (seed, kind, fetches) = seed_sample(&dir, &digest);
    assert_eq!(kind, os::Seed::Rebuilt);
    assert_eq!(fetches, 1);
    assert!(seed.join(os::STAMP).is_file());
    assert_valid_sample_seed(&seed, &digest);

    // An unchanged seed skips `os-<digest>.lock` and full validation.
    assert_eq!(assert_stamped_without_lock(&dir, &digest), seed);

    // Hard-linking layers out and removing the links updates ctime, which must
    // not invalidate the stamp.
    let linked = dir.join("store");
    for layer_dir in os::DIRECTORIES {
        fs::create_dir_all(linked.join(layer_dir)).unwrap();
        fs::hard_link(
            seed.join(layer_dir).join(&digest),
            linked.join(layer_dir).join(&digest),
        )
        .unwrap();
    }
    fs::remove_dir_all(&linked).unwrap();
    assert_eq!(assert_stamped_without_lock(&dir, &digest), seed);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_missing_or_altered_seed_stamp_revalidates_without_refetching() {
    let dir = seed_scratch("stamp");
    let digest = store::sha256(SEED_DATA);

    let (seed, kind, fetches) = seed_sample(&dir, &digest);
    assert_eq!(kind, os::Seed::Rebuilt);
    assert_eq!(fetches, 1);

    let stamp = seed.join(os::STAMP);

    // Missing stamp.
    fs::remove_file(&stamp).unwrap();
    assert_revalidated(&dir, &digest, "missing stamp");

    // Truncated stamp.
    fs::write(&stamp, "").unwrap();
    assert_revalidated(&dir, &digest, "truncated stamp");

    // Altered stamp contents.
    fs::write(&stamp, "v1\ndigest wrong\n").unwrap();
    assert_revalidated(&dir, &digest, "altered stamp");

    // A failed stamp write (here, rename onto a directory) still keeps the
    // valid seed without re-fetching, and removes its temporary stamp file.
    fs::remove_file(&stamp).unwrap();
    fs::create_dir(&stamp).unwrap();
    let (_, kind, fetches) = seed_sample(&dir, &digest);
    assert_eq!(kind, os::Seed::Validated, "unwritable stamp");
    assert_eq!(fetches, 0, "unwritable stamp");
    assert_valid_sample_seed(&seed, &digest);
    assert!(
        !seed
            .join(format!(".{}.{}", os::STAMP, process::id()))
            .exists()
    );
    fs::remove_dir(&stamp).unwrap();
    assert_revalidated(&dir, &digest, "after removing directory stamp");

    // Replacing a layer file with a new inode holding the same valid bytes
    // invalidates the stamp, re-validates without fetching, and refreshes it.
    let plain = seed.join("plain-layers").join(&digest);
    let copy = seed.join("plain-layers").join("copy");
    fs::copy(&plain, &copy).unwrap();
    fs::rename(&copy, &plain).unwrap();
    assert_revalidated(&dir, &digest, "replaced valid plain layer");

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_missing_truncated_replaced_or_modified_seed_file_reseeds() {
    let dir = seed_scratch("corrupt");
    let digest = store::sha256(SEED_DATA);

    let (seed, kind, fetches) = seed_sample(&dir, &digest);
    assert_eq!(kind, os::Seed::Rebuilt);
    assert_eq!(fetches, 1);

    for layer_dir in os::DIRECTORIES {
        let file = seed.join(layer_dir).join(&digest);

        // Missing layer file.
        fs::remove_file(&file).unwrap();
        assert_rebuilt(&dir, &seed, &digest, &format!("{layer_dir}: missing"));

        // Truncated layer file.
        OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(1)
            .unwrap();
        assert_rebuilt(&dir, &seed, &digest, &format!("{layer_dir}: truncated"));

        // Replaced layer file with a different inode, same size, and same mtime.
        let orig = fs::symlink_metadata(&file).unwrap();
        let orig_mtime = orig.modified().unwrap();
        let mut corrupt = fs::read(&file).unwrap();
        for byte in &mut corrupt {
            *byte ^= 0xff;
        }
        let replacement = seed.join(layer_dir).join("replacement");
        let mut out = File::create(&replacement).unwrap();
        out.write_all(&corrupt).unwrap();
        out.set_modified(orig_mtime).unwrap();
        drop(out);
        fs::rename(&replacement, &file).unwrap();
        let replaced = fs::symlink_metadata(&file).unwrap();
        assert_ne!(replaced.ino(), orig.ino(), "{layer_dir}: new inode");
        assert_eq!(replaced.len(), orig.len(), "{layer_dir}: same size");
        assert_eq!(
            replaced.modified().unwrap(),
            orig_mtime,
            "{layer_dir}: same mtime"
        );
        assert_rebuilt(&dir, &seed, &digest, &format!("{layer_dir}: replaced"));

        // Modified in-place: same inode and size, shifted mtime, corrupt bytes.
        let orig = fs::symlink_metadata(&file).unwrap();
        let orig_mtime = orig.modified().unwrap();
        let mut handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        let mut bytes = Vec::new();
        handle.read_to_end(&mut bytes).unwrap();
        bytes[0] ^= 0xff;
        handle.seek(SeekFrom::Start(0)).unwrap();
        handle.write_all(&bytes).unwrap();
        handle
            .set_modified(orig_mtime - Duration::from_secs(1))
            .unwrap();
        drop(handle);
        let modified = fs::symlink_metadata(&file).unwrap();
        assert_eq!(modified.ino(), orig.ino(), "{layer_dir}: same inode");
        assert_eq!(modified.len(), orig.len(), "{layer_dir}: same size");
        assert_ne!(
            modified.modified().unwrap(),
            orig_mtime,
            "{layer_dir}: shifted mtime"
        );
        assert_rebuilt(&dir, &seed, &digest, &format!("{layer_dir}: modified"));

        // Layer file replaced by a symlink to a valid copy outside the seed.
        let external = dir.join(format!("external-{layer_dir}"));
        fs::rename(&file, &external).unwrap();
        symlink(&external, &file).unwrap();
        assert_rebuilt(&dir, &seed, &digest, &format!("{layer_dir}: symlink"));
        assert!(fs::symlink_metadata(&file).unwrap().file_type().is_file());
    }

    // Wrong zstd compression level triggers re-seeding.
    let other = dir.join("other-level");
    let other_layers = Layers::new(&other);
    assert_eq!(other_layers.put(SEED_DATA, 1).unwrap(), digest);
    fs::rename(
        other.join("zstd-layers").join(&digest),
        seed.join("zstd-layers").join(&digest),
    )
    .unwrap();
    assert_rebuilt(&dir, &seed, &digest, "wrong compression level");

    fs::remove_dir_all(&dir).unwrap();
}
