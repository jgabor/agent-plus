//! An agent built with `OS minimal` boots on the pinned OS layer, which `ap
//! build` downloads from its release once. The gate's test starts from the
//! layer the tree keeps, so it makes no request. Only the nightly job runs the
//! test that downloads it from the real release.
//!
//! Each tier's pinned layers also boot straight from the store, to check in
//! the guest how the images are made: from Debian 13 at one snapshot, on our
//! kernel and init, with no bootloader.

#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::time::Duration;

use agentfile::Os;
use ap::boot::{self, Guest, Layer, Report};
use ap::{fetch, lock};
use guest::protocol::ToGuest;
use store::{Agents, Layers};
use t1::{guest_binary, kernel, os};
use vmm::deadline::Deadline;

const TIMEOUT: Duration = Duration::from_secs(60);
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
        Report::Ready(_) | Report::Exec(..) | Report::ExecTook(_) | Report::Open(_) => {}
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
        .collect();
    let stdout = run(layers, &["/bin/sh", "-c", script]);
    fs::remove_dir_all(&root).unwrap();
    stdout
}

/// The names of the layers of the OS image of `os`, lowest first.
fn tier(os: Os) -> Vec<&'static str> {
    lock::pinned(os)
        .iter()
        .map(|image| image.layer.name())
        .collect()
}

/// The value of the line that starts with `key` in `text`, unquoted.
fn value<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|line| line.strip_prefix(key))
        .unwrap_or_else(|| panic!("no {key}"))
        .trim_matches('"')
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
    let release = value(include_str!("../../../guest/kernel/pin.toml"), "version = ");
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
