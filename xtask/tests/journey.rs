//! Runs `journey` against small workspaces with their own `ap` and steps.
//!
//! Its tests read the whole tree, because they run `xtask`, cargo, and git
//! on it.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

mod common;

const AP: &str = "fn main() {\n    println!(\"ap test\");\n}\n";
const PASS: &str = "#!/bin/sh\nexit 0\n";
const FAIL: &str = "#!/bin/sh\nexit 1\n";
/// Writes to the journey's output, leaves a process running that writes there
/// again if it outlives the step, and hangs. What it left running holds the
/// output open, so the caller reads to the end only once that process is gone.
const HANGS: &str =
    "#!/bin/sh\necho the step started >&2\n(sleep 120; echo the step survived >&2) &\nsleep 121\n";
/// As `HANGS`, but it also leaves running a group of its own, as GNU
/// `timeout` makes one, which writes to the output if it outlives the step.
/// Uses `&&` so killing `sleep` before its shell on macOS never prints
/// `survived` while a true survivor still does.
const HANGS_IN_TWO_GROUPS: &str = "#!/bin/sh\necho the step started >&2\n(sleep 120 && echo the step survived >&2) &\nif command -v timeout >/dev/null; then\n  timeout 130 sh -c 'sleep 122 && echo its timeout survived >&2' &\nelse\n  /bin/bash -c 'set -m; sh -c \"sleep 122 && echo its timeout survived >&2\" & wait' &\nfi\nsleep 121\n";
/// Replaces the limit on how long a step may run.
const STEP_SECONDS: &str = "XTASK_JOURNEY_STEP_SECONDS";
/// The milestone that every step from `step` is in.
const MILESTONE: &str = "[[milestone]]\nname = \"m\"\nsummary = \"s\"\ncommands = []\n\n";

/// A workspace whose journey is `steps`, all in the milestone `m`.
fn workspace(name: &str, steps: &str, files: &[(&str, &str)]) -> PathBuf {
    workspace_with(name, &format!("{MILESTONE}{steps}"), files)
}

/// A workspace whose `harness/journey.toml` is exactly `journey`.
fn workspace_with(name: &str, journey: &str, files: &[(&str, &str)]) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("journey")
        .join(name);
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    let base = [("harness/journey.toml", journey)];
    common::workspace(&root, AP, base.iter().chain(files));
    root
}

fn journey(root: &Path) -> Output {
    journey_with(root, &[])
}

/// Runs `journey` with `args` after it.
fn journey_with(root: &Path, args: &[&str]) -> Output {
    journey_command(root, args).output().unwrap()
}

/// `journey` with `args` after it, as the caller of a step runs it.
fn journey_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .arg("journey")
        .args(args)
        .current_dir(root)
        .env("CARGO_HOME", common::cargo_home())
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("XTASK_ACTIVITY_HELD")
        .env_remove(STEP_SECONDS)
        .env("JOURNEY_LEAK", "from the caller")
        .env("CC", "from the caller")
        .env("CXX", "from the caller");
    command
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn step(id: u32, needs: &str, script: &str) -> String {
    format!(
        "[[step]]\nid = {id}\nname = \"step {id}\"\nmilestone = \"m\"\nneeds = [{needs}]\nscript = \"{script}\"\n\n"
    )
}

#[track_caller]
fn assert_journey(root: &Path, expected: &str) {
    let output = journey(root);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), expected, "{}", stderr(&output));
}

#[test]
fn a_passing_step_counts() {
    let root = workspace(
        "passes",
        &step(1, "", "harness/journey/one.sh"),
        &[("harness/journey/one.sh", PASS)],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
}

#[test]
fn a_step_finds_the_fake_harness_beside_ap() {
    let manifest = common::manifest("fake-harness");
    let root = workspace(
        "fake-harness",
        &step(1, "", "harness/journey/one.sh"),
        &[
            ("crates/fake-harness/Cargo.toml", &manifest),
            ("crates/fake-harness/src/main.rs", "fn main() {}\n"),
            (
                "harness/journey/one.sh",
                "#!/bin/sh\n[ \"$(command -v fake-harness)\" = \"$(dirname \"$(command -v ap)\")/fake-harness\" ]\n",
            ),
        ],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
    let installed = fs::read(root.join("target/journey/bin/fake-harness")).unwrap();
    assert!(!has_interpreter(&installed));
    let expected_machine: u16 = if cfg!(target_os = "macos") { 183 } else { 62 };
    assert_eq!(installed[18..20], expected_machine.to_le_bytes());
}

#[test]
fn host_fakes_run_beside_ap() {
    let upstream = common::manifest("fake-upstream");
    let client = common::manifest("fake-client");
    let root = workspace(
        "host-fakes",
        &step(1, "", "harness/journey/one.sh"),
        &[
            ("crates/fake-upstream/Cargo.toml", &upstream),
            (
                "crates/fake-upstream/src/main.rs",
                "fn main() {\n    println!(\"upstream ok\");\n}\n",
            ),
            ("crates/fake-client/Cargo.toml", &client),
            (
                "crates/fake-client/src/main.rs",
                "fn main() {\n    println!(\"client ok\");\n}\n",
            ),
            (
                "harness/journey/one.sh",
                "#!/bin/sh\nset -eu\n[ \"$(fake-upstream)\" = \"upstream ok\" ]\n[ \"$(fake-client)\" = \"client ok\" ]\n",
            ),
        ],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
}

#[test]
fn a_failing_step_does_not_count() {
    let root = workspace(
        "fails",
        &step(1, "", "harness/journey/one.sh"),
        &[("harness/journey/one.sh", FAIL)],
    );
    assert_journey(&root, "fail step 1\njourney 0 of 1\n");
}

#[test]
fn a_step_with_no_script_yet_fails() {
    let root = workspace("no-script", &step(1, "", "harness/journey/one.sh"), &[]);
    let output = journey(&root);
    assert_eq!(stdout(&output), "fail step 1\njourney 0 of 1\n");
    assert!(stderr(&output).contains("one.sh"), "{}", stderr(&output));
}

#[test]
fn a_step_is_skipped_unless_every_need_passes() {
    let toml = format!(
        "{}{}{}",
        step(1, "", "harness/journey/pass.sh"),
        step(2, "", "harness/journey/fail.sh"),
        step(3, "1, 2", "harness/journey/pass.sh"),
    );
    let root = workspace(
        "needs",
        &toml,
        &[
            ("harness/journey/pass.sh", PASS),
            ("harness/journey/fail.sh", FAIL),
        ],
    );
    assert_journey(
        &root,
        "pass step 1\nfail step 2\nskip step 3\njourney 1 of 3\n",
    );
}

#[test]
fn a_spend_step_and_what_needs_it_do_not_run() {
    let toml = format!(
        "[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/touch.sh\"\nspend = true\n\n{}",
        step(2, "1", "harness/journey/touch.sh"),
    );
    let root = workspace(
        "spend",
        &toml,
        &[(
            "harness/journey/touch.sh",
            "#!/bin/sh\ntouch \"$HOME/../../ran\"\n",
        )],
    );
    assert_journey(&root, "skip step 1\nskip step 2\njourney 0 of 2\n");
    assert!(!root.join("target/journey/ran").exists());
}

#[test]
fn a_step_naming_a_floor_fails_while_its_check_does_not_exist() {
    let toml = "[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\nfloor = \"floor_guest_host\"\n";
    let root = workspace("floor-missing", toml, &[("harness/journey/one.sh", PASS)]);
    let output = journey(&root);
    assert_eq!(stdout(&output), "fail step 1\njourney 0 of 1\n");
    assert!(
        stderr(&output).contains("floor_guest_host"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_step_naming_a_floor_passes_once_its_check_exists() {
    let toml = "[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\nfloor = \"floor_guest_host\"\n";
    let t1 = common::manifest("t1");
    let root = workspace(
        "floor-present",
        toml,
        &[
            ("harness/journey/one.sh", PASS),
            ("crates/t1/Cargo.toml", &t1),
            (
                "crates/t1/src/lib.rs",
                "#[test]\nfn floor_guest_host() {}\n",
            ),
        ],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
}

#[test]
fn a_step_that_runs_past_its_limit_fails_and_the_journey_goes_on() {
    let toml = format!(
        "{}{}",
        step(1, "", "harness/journey/hangs.sh"),
        step(2, "", "harness/journey/two.sh"),
    );
    let root = workspace(
        "hangs",
        &toml,
        &[
            ("harness/journey/hangs.sh", HANGS_IN_TWO_GROUPS),
            ("harness/journey/two.sh", PASS),
        ],
    );
    // The limit is a wall clock from the step's start, so it can't wait for
    // the step to reach its last line. It is far past the moment that takes.
    let output = journey_command(&root, &[])
        .env(STEP_SECONDS, "10")
        .output()
        .unwrap();
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(
        stdout(&output),
        "fail step 1\npass step 2\njourney 1 of 2\n",
        "{stderr}"
    );
    // What it wrote before the limit is kept, and what it was running is named.
    assert!(stderr.contains("the step started\n"), "{stderr}");
    let (_, stopped) = stderr
        .split_once("step 1: stopped at its 10 second limit, while these ran:\n")
        .unwrap_or_else(|| panic!("the stop isn't reported: {stderr}"));
    assert!(stopped.contains("harness/journey/hangs.sh\n"), "{stderr}");
    // Everything it left running holds the output open, so it is all gone.
    assert!(!stderr.contains("survived\n"), "{stderr}");
}

#[test]
fn a_step_stops_when_the_journey_dies() {
    let root = workspace(
        "orphan",
        &step(1, "", "harness/journey/hangs.sh"),
        &[("harness/journey/hangs.sh", HANGS)],
    );
    let mut journey = journey_command(&root, &[])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(journey.stderr.take().unwrap());
    let mut seen = String::new();
    while !seen.ends_with("the step started\n") {
        assert_ne!(stderr.read_line(&mut seen).unwrap(), 0, "{seen}");
    }
    journey.kill().unwrap();
    journey.wait().unwrap();
    // The step holds the output open until it is gone.
    stderr.read_to_string(&mut seen).unwrap();
    assert!(!seen.contains("the step survived"), "{seen}");
}

/// The journey can die at any moment after the step starts, so a moment
/// before its watcher starts can't be forced from outside. This is the order
/// that rules it out: its first line finds that the step's group already has
/// its watcher, which leads it.
#[test]
fn a_step_starts_once_its_watcher_runs() {
    let script = "#!/bin/sh\nps -o args= -p $(ps -o pgid= -p $$) >&2\n";
    let root = workspace(
        "watched",
        &step(1, "", "harness/journey/one.sh"),
        &[("harness/journey/one.sh", script)],
    );
    let output = journey(&root);
    let stderr = stderr(&output);
    assert_eq!(stdout(&output), "pass step 1\njourney 1 of 1\n", "{stderr}");
    let expected = if cfg!(target_os = "macos") {
        "read _; set -m;"
    } else {
        "read _; env kill -KILL"
    };
    assert!(stderr.contains(expected), "{stderr}");
}

#[test]
fn a_step_runs_the_installed_release_binary() {
    let script = "#!/bin/sh\n[ \"$(ap)\" = \"ap test\" ] || exit 1\ncase \"$(command -v ap)\" in */target/journey/bin/ap) ;; *) exit 1 ;; esac\n";
    let root = workspace(
        "binary",
        &step(1, "", "harness/journey/one.sh"),
        &[("harness/journey/one.sh", script)],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
}

#[test]
fn a_step_gets_a_clean_environment() {
    let script = "#!/bin/sh\n[ -z \"${JOURNEY_LEAK:-}\" ] || exit 1\ncase \"$HOME\" in */target/journey/*) ;; *) exit 1 ;; esac\n[ -d \"$HOME\" ] || exit 1\n[ -z \"$(ls -A \"$PWD\")\" ] || exit 1\n";
    let root = workspace(
        "clean",
        &step(1, "", "harness/journey/one.sh"),
        &[("harness/journey/one.sh", script)],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
}

// Only step 29 runs cargo on your host. The one it gets is a toolchain's own,
// because rustup's finds no toolchain in the step's new home.
#[test]
fn only_step_29_gets_the_cargo_that_runs_xtask() {
    let without = "#!/bin/sh\n[ -z \"${CARGO-}\" ]\n";
    let with = "#!/bin/sh\nset -eu\nPATH=\"${CARGO%/*}:$PATH\"\ncargo --version\nrustc --version\n[ ! -e \"$HOME/.rustup\" ]\n";
    let root = workspace(
        "cargo",
        &format!(
            "{}{}",
            step(1, "", "harness/journey/without.sh"),
            step(29, "1", "harness/journey/with.sh"),
        ),
        &[
            ("harness/journey/without.sh", without),
            ("harness/journey/with.sh", with),
        ],
    );
    assert_journey(&root, "pass step 1\npass step 29\njourney 2 of 2\n");
}

#[test]
fn each_run_starts_clean() {
    let script =
        "#!/bin/sh\n[ ! -e \"$HOME/left-behind\" ] || exit 1\ntouch \"$HOME/left-behind\"\n";
    let root = workspace(
        "repeat",
        &step(1, "", "harness/journey/one.sh"),
        &[("harness/journey/one.sh", script)],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
}

#[test]
fn steps_share_a_download_cache_and_each_starts_with_an_empty_store() {
    // The first step downloads into the cache and fills its store. The second
    // finds the download, and no store, wherever `ap` would look for one.
    let first = "#!/bin/sh\nset -eu\nmkdir -p \"$XDG_CACHE_HOME/ap\" \"$HOME/.local/share/ap\"\ntouch \"$XDG_CACHE_HOME/ap/harness\" \"$HOME/.local/share/ap/layer\"\n";
    let second = "#!/bin/sh\nset -eu\n[ -e \"$XDG_CACHE_HOME/ap/harness\" ]\n[ -z \"${XDG_DATA_HOME:-}\" ]\n[ ! -e \"$HOME/.local/share/ap\" ]\ncase \"$XDG_CACHE_HOME\" in \"$HOME\"/*) exit 1 ;; esac\n";
    let toml = format!(
        "{}{}",
        step(1, "", "harness/journey/first.sh"),
        step(2, "1", "harness/journey/second.sh"),
    );
    let root = workspace(
        "cache",
        &toml,
        &[
            ("harness/journey/first.sh", first),
            ("harness/journey/second.sh", second),
        ],
    );
    assert_journey(&root, "pass step 1\npass step 2\njourney 2 of 2\n");
}

/// The digest of `os\n`, the uncompressed layer that the OS pin names.
const OS_DIGEST: &str = "6adc3cbcc7923c4ff9cbe6a1dd13e7f4cf99dd072363ce88feca9fdbf55c9f24";
/// The digests of `standard\n`, `desktop\n`, `compositor\n`, and `stale\n`.
const STANDARD_DIGEST: &str = "161bd156bb16ca3083a08787e3a1aec94ae8418afb99b662a3c3c6c47811f324";
const DESKTOP_DIGEST: &str = "e1eb72e080d8498fb7988921455ab4e66cc25cefd4b1a802446ed9e798e18b8b";
const COMPOSITOR_DIGEST: &str = "43053b2ecaa315138b30cf282c47ccd0f3d8c6423992ec1b60ac0bcaa7dd9cdb";
const STALE_DIGEST: &str = "44ea8ede9025c26663124ceeefca2a35e40e5021cd116e436d368e2deae3355e";

/// Files under `target/guest/os-<digest>` for a layer seed: uncompressed, then
/// compressed, omitting either when `None`.
fn os_seed_files(digest: &str, plain: Option<&str>, zstd: Option<&str>) -> Vec<(String, String)> {
    let mut files = Vec::new();
    if let Some(plain) = plain {
        files.push((
            format!("target/guest/os-{digest}/plain-layers/{digest}"),
            plain.to_string(),
        ));
    }
    if let Some(zstd) = zstd {
        files.push((
            format!("target/guest/os-{digest}/zstd-layers/{digest}"),
            zstd.to_string(),
        ));
    }
    files
}

/// Valid seed files for all three upper OS layers (`standard`, `desktop`,
/// `compositor`).
fn all_upper_os_seeds() -> Vec<(String, String)> {
    let mut upper = os_seed_files(STANDARD_DIGEST, Some("standard\n"), Some("frame\n"));
    upper.extend(os_seed_files(
        DESKTOP_DIGEST,
        Some("desktop\n"),
        Some("frame\n"),
    ));
    upper.extend(os_seed_files(
        COMPOSITOR_DIGEST,
        Some("compositor\n"),
        Some("frame\n"),
    ));
    upper
}

/// A journey workspace whose `guest/os/pin.toml` pins `OS minimal` (plus any
/// `extra_os_pins` tables) and whose `guest/kernel/pin.toml` pins a kernel with
/// the same bytes. When `plain` is `Some`, its tree holds copies of `minimal`
/// and the kernel with those bytes, plus `upper_files`. Each step's script
/// receives `$store`, `$guest`, `$layer`, `$minimal`, `$standard`, `$desktop`,
/// `$compositor`, `$stale`, and shell helpers `seeded` and `absent`.
fn guest_workspace(
    name: &str,
    steps: &str,
    extra_os_pins: &str,
    plain: Option<&str>,
    upper_files: &[(String, String)],
    script: &str,
) -> PathBuf {
    let base_pin = format!(
        "version = \"1\"\nurl = \"https://example.com/kernel\"\nsha256 = \"{OS_DIGEST}\"\n"
    );
    let kernel_pin = format!("{base_pin}\n[arm64]\n{base_pin}");
    let os_pin = common::os_pin("minimal", OS_DIGEST) + extra_os_pins;
    let script = format!(
        "#!/bin/sh\nset -eu\n\
         store=\"$HOME/.local/share/ap\"\n\
         guest=\"$PWD/../../../guest\"\n\
         layer={OS_DIGEST}\n\
         minimal={OS_DIGEST}\n\
         standard={STANDARD_DIGEST}\n\
         desktop={DESKTOP_DIGEST}\n\
         compositor={COMPOSITOR_DIGEST}\n\
         stale={STALE_DIGEST}\n\
         ino() {{ stat -c '%i' \"$1\" 2>/dev/null || stat -f '%i' \"$1\"; }}\n\
         seeded() {{\n\
           d=$1; body=$2\n\
           [ \"$(cat \"$store/plain-layers/$d\")\" = \"$body\" ]\n\
           [ \"$(cat \"$store/zstd-layers/$d\")\" = frame ]\n\
           [ \"$(ino \"$store/plain-layers/$d\")\" = \"$(ino \"$guest/os-$d/plain-layers/$d\")\" ]\n\
           [ \"$(ino \"$store/zstd-layers/$d\")\" = \"$(ino \"$guest/os-$d/zstd-layers/$d\")\" ]\n\
         }}\n\
         absent() {{\n\
           d=$1\n\
           [ ! -e \"$store/plain-layers/$d\" ]\n\
           [ ! -e \"$store/zstd-layers/$d\" ]\n\
         }}\n\
         {script}"
    );
    let mut owned = Vec::new();
    if let Some(plain) = plain {
        owned.extend(os_seed_files(OS_DIGEST, Some(plain), Some("frame\n")));
        owned.push(("target/guest/vmlinux".to_string(), plain.to_string()));
    }
    owned.extend(upper_files.iter().cloned());
    let mut files: Vec<(&str, &str)> = vec![
        ("guest/os/pin.toml", os_pin.as_str()),
        ("guest/kernel/pin.toml", kernel_pin.as_str()),
        ("harness/journey/os.sh", script.as_str()),
    ];
    for (path, content) in &owned {
        files.push((path.as_str(), content.as_str()));
    }
    workspace(name, steps, &files)
}

/// A journey of steps 4, 5, and 6, whose workspace pins the layer `os\n`, and
/// a kernel with the same bytes. Its tree holds copies of both whose bytes
/// are `plain`, if any.
fn os_workspace(name: &str, plain: Option<&str>, script: &str) -> PathBuf {
    let toml = format!(
        "{}{}{}",
        step(4, "", "harness/journey/os.sh"),
        step(5, "", "harness/journey/os.sh"),
        step(6, "", "harness/journey/os.sh"),
    );
    guest_workspace(name, &toml, "", plain, &[], script)
}

/// A journey workspace whose `guest/os/pin.toml` pins `minimal`, `standard`,
/// `desktop`, and `compositor`, with valid copies of `minimal` and the kernel
/// in `target/guest` plus `upper_files`.
fn upper_os_workspace(
    name: &str,
    steps: &str,
    upper_files: &[(String, String)],
    script: &str,
) -> PathBuf {
    let extra = [
        ("standard", STANDARD_DIGEST),
        ("desktop", DESKTOP_DIGEST),
        ("compositor", COMPOSITOR_DIGEST),
    ]
    .map(|(layer, digest)| common::os_pin(layer, digest))
    .concat();
    guest_workspace(name, steps, &extra, Some("os\n"), upper_files, script)
}

/// Installs a `sha256sum` wrapper under `root/tools` that appends its arguments
/// to a log file before delegating to the real `sha256sum` (or `shasum -a 256`
/// on macOS when `sha256sum` is absent).
fn sha256sum_logger(root: &Path) -> (std::ffi::OsString, PathBuf) {
    let path_dirs: Vec<PathBuf> =
        std::env::split_paths(&std::env::var_os("PATH").expect("PATH is set")).collect();
    let delegate = if let Some(real) = path_dirs
        .iter()
        .map(|dir| dir.join("sha256sum"))
        .find(|path| path.is_file())
    {
        format!("exec '{}' \"$@\"", real.display())
    } else {
        let shasum = path_dirs
            .iter()
            .map(|dir| dir.join("shasum"))
            .find(|path| path.is_file())
            .expect("sha256sum or shasum is on PATH");
        format!("exec '{}' -a 256 \"$@\"", shasum.display())
    };
    let tools = root.join("tools");
    fs::create_dir_all(&tools).unwrap();
    let log = root.join("sha256sum.log");
    let wrapper = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{delegate}\n",
        log.display()
    );
    common::write_tool(&tools.join("sha256sum"), &wrapper);
    (common::path(&[&tools]), log)
}

#[test]
fn every_step_but_the_fifth_starts_with_the_os_layer_from_the_tree() {
    // Step 5 proves that `ap build` fetches the layer, so its store starts
    // empty. Every other step's store holds the tree's copies, where a
    // download leaves them.
    let script = "if [ \"${PWD##*/step-}\" = 5/work ]; then\n  [ ! -e \"$store\" ]\nelse\n  [ \"$(cat \"$store/zstd-layers/$layer\")\" = frame ]\n  [ \"$(cat \"$store/plain-layers/$layer\")\" = os ]\n  [ \"$(cat \"$store/layers/$layer\")\" = os ]\nfi\n";
    let root = os_workspace("os", Some("os\n"), script);
    assert_journey(
        &root,
        "pass step 4\npass step 5\npass step 6\njourney 3 of 3\n",
    );
    let tree = root.join(format!(
        "target/guest/os-{OS_DIGEST}/plain-layers/{OS_DIGEST}"
    ));
    assert_eq!(fs::read_to_string(tree).unwrap(), "os\n");
}

#[test]
fn each_step_starts_with_an_empty_store_when_the_tree_holds_no_os_layer() {
    let root = os_workspace("no-os", None, "[ ! -e \"$store\" ]\n");
    assert_journey(
        &root,
        "pass step 4\npass step 5\npass step 6\njourney 3 of 3\n",
    );
}

#[test]
fn a_copy_of_the_os_layer_that_does_not_match_its_pin_is_not_used() {
    let root = os_workspace("wrong-os", Some("other\n"), "[ ! -e \"$store\" ]\n");
    assert_journey(
        &root,
        "pass step 4\npass step 5\npass step 6\njourney 3 of 3\n",
    );
}

#[test]
fn upper_os_layers_are_hard_linked_when_the_walk_includes_step_16() {
    let upper = all_upper_os_seeds();
    let steps = format!(
        "{}{}{}",
        step(1, "", "harness/journey/os.sh"),
        step(5, "1", "harness/journey/os.sh"),
        step(16, "5", "harness/journey/os.sh"),
    );
    let script = "\
if [ \"${PWD##*/step-}\" = 5/work ]; then
  [ ! -e \"$store\" ]
else
  seeded \"$minimal\" os
  seeded \"$standard\" standard
  seeded \"$desktop\" desktop
  seeded \"$compositor\" compositor
  [ \"$(cat \"$store/layers/$minimal\")\" = os ]
  [ \"$(ino \"$store/layers/$minimal\")\" = \"$(ino \"$guest/vmlinux\")\" ]
fi
";
    let root = upper_os_workspace("upper-valid", &steps, &upper, script);
    assert_journey(
        &root,
        "pass step 1\npass step 5\npass step 16\njourney 3 of 3\n",
    );
    let output = journey_with(&root, &["16"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "pass step 1\npass step 5\npass step 16\n");
}

#[test]
fn a_walk_without_upper_os_steps_skips_hashing_and_seeding_upper_layers() {
    let upper = all_upper_os_seeds();
    let steps = format!(
        "{}{}{}",
        step(1, "", "harness/journey/os.sh"),
        step(5, "1", "harness/journey/os.sh"),
        step(16, "5", "harness/journey/os.sh"),
    );
    let script = "\
seeded \"$minimal\" os
[ \"$(cat \"$store/layers/$minimal\")\" = os ]
absent \"$standard\"
absent \"$desktop\"
absent \"$compositor\"
";
    let root = upper_os_workspace("upper-skip", &steps, &upper, script);
    let (path, log) = sha256sum_logger(&root);

    let output = journey_command(&root, &["1"])
        .env("PATH", &path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "pass step 1\n");
    let logged = fs::read_to_string(&log).unwrap();
    assert!(logged.contains(OS_DIGEST), "{logged}");
    assert!(logged.contains("vmlinux"), "{logged}");
    for digest in [STANDARD_DIGEST, DESKTOP_DIGEST, COMPOSITOR_DIGEST] {
        assert!(
            !logged.contains(digest),
            "hashed {digest} for step 1:\n{logged}"
        );
    }
}

#[test]
fn a_walk_with_step_16_hashes_each_upper_os_layer_once() {
    let upper = all_upper_os_seeds();
    let steps = format!(
        "{}{}{}",
        step(1, "", "harness/journey/os.sh"),
        step(5, "1", "harness/journey/os.sh"),
        step(16, "5", "harness/journey/os.sh"),
    );
    let script = "\
if [ \"${PWD##*/step-}\" = 5/work ]; then
  [ ! -e \"$store\" ]
else
  seeded \"$minimal\" os
  seeded \"$standard\" standard
  seeded \"$desktop\" desktop
  seeded \"$compositor\" compositor
fi
";
    let root = upper_os_workspace("upper-hash-once", &steps, &upper, script);
    let (path, log) = sha256sum_logger(&root);

    let output = journey_command(&root, &["16"])
        .env("PATH", &path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "pass step 1\npass step 5\npass step 16\n");
    let logged = fs::read_to_string(&log).unwrap();
    for digest in [
        OS_DIGEST,
        STANDARD_DIGEST,
        DESKTOP_DIGEST,
        COMPOSITOR_DIGEST,
    ] {
        let count = logged.lines().filter(|line| line.contains(digest)).count();
        assert_eq!(count, 1, "expected {digest} hashed once:\n{logged}");
    }
}

#[test]
fn partial_upper_os_layer_copies_are_omitted_while_complete_ones_are_seeded() {
    // `standard` lacks its zstd frame, `desktop` lacks its plain copy, and
    // `compositor` holds both valid files.
    let mut upper = os_seed_files(STANDARD_DIGEST, Some("standard\n"), None);
    upper.extend(os_seed_files(DESKTOP_DIGEST, None, Some("frame\n")));
    upper.extend(os_seed_files(
        COMPOSITOR_DIGEST,
        Some("compositor\n"),
        Some("frame\n"),
    ));
    let steps = format!(
        "{}{}",
        step(5, "", "harness/journey/os.sh"),
        step(16, "5", "harness/journey/os.sh"),
    );
    let script = "\
if [ \"${PWD##*/step-}\" = 5/work ]; then
  [ ! -e \"$store\" ]
else
  seeded \"$minimal\" os
  absent \"$standard\"
  absent \"$desktop\"
  seeded \"$compositor\" compositor
  [ \"$(cat \"$store/layers/$minimal\")\" = os ]
fi
";
    let root = upper_os_workspace("upper-partial", &steps, &upper, script);
    assert_journey(&root, "pass step 5\npass step 16\njourney 2 of 2\n");
}

#[test]
fn stale_and_corrupt_upper_os_layer_copies_are_not_used() {
    // `standard` has corrupt plain bytes, `desktop` has only a stale digest
    // directory, and `compositor` is valid.
    let mut upper = os_seed_files(STANDARD_DIGEST, Some("corrupt\n"), Some("frame\n"));
    upper.extend(os_seed_files(
        STALE_DIGEST,
        Some("stale\n"),
        Some("frame\n"),
    ));
    upper.extend(os_seed_files(
        COMPOSITOR_DIGEST,
        Some("compositor\n"),
        Some("frame\n"),
    ));
    let steps = format!(
        "{}{}",
        step(5, "", "harness/journey/os.sh"),
        step(16, "5", "harness/journey/os.sh"),
    );
    let script = "\
if [ \"${PWD##*/step-}\" = 5/work ]; then
  [ ! -e \"$store\" ]
else
  seeded \"$minimal\" os
  absent \"$standard\"
  absent \"$desktop\"
  absent \"$stale\"
  seeded \"$compositor\" compositor
  [ \"$(cat \"$store/layers/$minimal\")\" = os ]
fi
";
    let root = upper_os_workspace("upper-stale-corrupt", &steps, &upper, script);
    assert_journey(&root, "pass step 5\npass step 16\njourney 2 of 2\n");
}

#[test]
fn absent_upper_os_layer_copies_leave_step_16_with_only_minimal_and_kernel() {
    let steps = format!(
        "{}{}",
        step(5, "", "harness/journey/os.sh"),
        step(16, "5", "harness/journey/os.sh"),
    );
    let script = "\
if [ \"${PWD##*/step-}\" = 5/work ]; then
  [ ! -e \"$store\" ]
else
  seeded \"$minimal\" os
  absent \"$standard\"
  absent \"$desktop\"
  absent \"$compositor\"
  [ \"$(cat \"$store/layers/$minimal\")\" = os ]
fi
";
    let root = upper_os_workspace("upper-absent", &steps, &[], script);
    assert_journey(&root, "pass step 5\npass step 16\njourney 2 of 2\n");
}

/// The digests of `claude\n`, `codex\n`, and `codex-host\n`.
const CLAUDE_DIGEST: &str = "98038b25280788a45a2f06c209513024c99adee81c6416b691b4b5872db7e027";
const CODEX_DIGEST: &str = "243b0dc9b847e66c440dca985e10fe0ce9e29c379b018ddd5747ba8948f84cc8";
const CODEX_HOST_DIGEST: &str = "0b5cce476d907a33fc1edf79523f93e89cf2f4e3a98b4735cd37242384da37b7";

/// A git-initialized journey workspace whose `crates/t2/harnesses.lock` is
/// `pins` and whose `.git/xtask/harnesses/` holds `store_files`.
fn harness_workspace(
    name: &str,
    steps: &str,
    pins: &str,
    store_files: &[(&str, &str)],
    scripts: &[(&str, &str)],
) -> PathBuf {
    let t2 = common::manifest("t2");
    let mut files = vec![
        ("crates/t2/Cargo.toml", t2.as_str()),
        ("crates/t2/src/lib.rs", ""),
        ("crates/t2/harnesses.lock", pins),
    ];
    files.extend_from_slice(scripts);
    let root = workspace(name, steps, &files);
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", stderr(&init));
    if !store_files.is_empty() {
        let store = root.join(".git/xtask/harnesses");
        fs::create_dir_all(&store).unwrap();
        for (digest, content) in store_files {
            fs::write(store.join(digest), content).unwrap();
        }
    }
    root
}

#[test]
fn pinned_harnesses_from_the_shared_store_are_seeded_into_the_journey_cache() {
    let pins = format!(
        "# Pinned harnesses.\n\
         HARNESS claude 2.0.0 {CLAUDE_DIGEST}\n\
         HARNESS codex 0.1.0 {CODEX_DIGEST} {CODEX_HOST_DIGEST} -\n"
    );
    let script = format!(
        "#!/bin/sh\nset -eu\n\
         cache=\"$XDG_CACHE_HOME/ap\"\n\
         [ \"$(cat \"$cache/{CLAUDE_DIGEST}\")\" = claude ]\n\
         [ \"$(cat \"$cache/{CODEX_DIGEST}\")\" = codex ]\n\
         [ \"$(cat \"$cache/{CODEX_HOST_DIGEST}\")\" = codex-host ]\n\
         [ ! -e \"$cache/{STALE_DIGEST}\" ]\n\
         [ ! -e Agentfile.lock ]\n"
    );
    let root = harness_workspace(
        "harness-valid",
        &step(1, "", "harness/journey/harness.sh"),
        &pins,
        &[
            (CLAUDE_DIGEST, "claude\n"),
            (CODEX_DIGEST, "codex\n"),
            (CODEX_HOST_DIGEST, "codex-host\n"),
            (STALE_DIGEST, "stale\n"),
        ],
        &[("harness/journey/harness.sh", &script)],
    );
    // Run twice to confirm seeding runs again after `install` clears
    // `target/journey`.
    for _ in 0..2 {
        let output = journey(&root);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{err}");
        assert_eq!(stdout(&output), "pass step 1\njourney 1 of 1\n", "{err}");
        assert!(!err.contains("harness:"), "{err}");
    }
}

#[test]
fn corrupt_and_missing_shared_harness_entries_are_omitted_while_valid_ones_are_seeded() {
    let pins = format!(
        "HARNESS claude 2.0.0 {CLAUDE_DIGEST}\n\
         HARNESS codex 0.1.0 {CODEX_DIGEST} {CODEX_HOST_DIGEST} -\n"
    );
    let first = format!(
        "#!/bin/sh\nset -eu\n\
         cache=\"$XDG_CACHE_HOME/ap\"\n\
         [ \"$(cat \"$cache/{CLAUDE_DIGEST}\")\" = claude ]\n\
         [ ! -e \"$cache/{CODEX_DIGEST}\" ]\n\
         [ ! -e \"$cache/{CODEX_HOST_DIGEST}\" ]\n\
         for p in \"$cache\"/*.part; do [ ! -e \"$p\" ]; done\n\
         printf 'codex-host\\n' > \"$cache/{CODEX_HOST_DIGEST}\"\n"
    );
    let second = format!(
        "#!/bin/sh\nset -eu\n\
         cache=\"$XDG_CACHE_HOME/ap\"\n\
         [ \"$(cat \"$cache/{CLAUDE_DIGEST}\")\" = claude ]\n\
         [ \"$(cat \"$cache/{CODEX_HOST_DIGEST}\")\" = codex-host ]\n"
    );
    let steps = format!(
        "{}{}",
        step(1, "", "harness/journey/first.sh"),
        step(2, "1", "harness/journey/second.sh"),
    );
    let root = harness_workspace(
        "harness-corrupt-missing",
        &steps,
        &pins,
        &[(CLAUDE_DIGEST, "claude\n"), (CODEX_DIGEST, "corrupt\n")],
        &[
            ("harness/journey/first.sh", &first),
            ("harness/journey/second.sh", &second),
        ],
    );
    let output = journey(&root);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(
        stdout(&output),
        "pass step 1\npass step 2\njourney 2 of 2\n",
        "{err}"
    );
    assert!(
        err.contains(CODEX_DIGEST) && err.contains("doesn't match its pin"),
        "{err}"
    );
    assert!(!err.contains(CODEX_HOST_DIGEST), "{err}");
}

#[test]
fn missing_shared_harness_store_leaves_the_journey_cache_empty() {
    let pins = format!("HARNESS claude 2.0.0 {CLAUDE_DIGEST}\n");
    let script = format!(
        "#!/bin/sh\nset -eu\n\
         [ ! -e \"$XDG_CACHE_HOME/ap/{CLAUDE_DIGEST}\" ]\n\
         [ ! -e Agentfile.lock ]\n"
    );
    let root = harness_workspace(
        "harness-no-store",
        &step(1, "", "harness/journey/harness.sh"),
        &pins,
        &[],
        &[("harness/journey/harness.sh", &script)],
    );
    let output = journey(&root);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(stdout(&output), "pass step 1\njourney 1 of 1\n", "{err}");
    assert!(!err.contains("harness:"), "{err}");
}

#[test]
fn steps_run_in_id_order() {
    let toml = format!(
        "{}{}",
        step(2, "1", "harness/journey/pass.sh"),
        step(1, "", "harness/journey/pass.sh"),
    );
    let root = workspace("order", &toml, &[("harness/journey/pass.sh", PASS)]);
    assert_journey(&root, "pass step 1\npass step 2\njourney 2 of 2\n");
}

/// Writes a marker named for the step that runs it, beside the steps'
/// directories, where only this run of the journey finds it.
const MARK: &str = "#!/bin/sh\ntouch \"$HOME/../../ran-$(basename \"$(dirname \"$HOME\")\")\"\n";

/// The steps that left a marker in this run, sorted by name.
fn marked(root: &Path) -> Vec<String> {
    let mut ran: Vec<String> = fs::read_dir(root.join("target/journey"))
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            Some(name.strip_prefix("ran-")?.to_string())
        })
        .collect();
    ran.sort();
    ran
}

#[test]
fn a_named_step_runs_with_the_steps_it_needs_and_no_other() {
    let toml = format!(
        "{}{}{}{}{}",
        step(1, "", "harness/journey/mark.sh"),
        step(2, "1", "harness/journey/mark.sh"),
        step(3, "", "harness/journey/mark.sh"),
        step(4, "2", "harness/journey/mark.sh"),
        step(5, "4", "harness/journey/mark.sh"),
    );
    let root = workspace("named", &toml, &[("harness/journey/mark.sh", MARK)]);
    let output = journey_with(&root, &["4"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        stdout(&output),
        "pass step 1\npass step 2\npass step 4\n",
        "{}",
        stderr(&output)
    );
    assert_eq!(marked(&root), ["step-1", "step-2", "step-4"]);
}

#[test]
fn a_named_step_that_fails_exits_1() {
    let toml = format!(
        "{}{}",
        step(1, "", "harness/journey/mark.sh"),
        step(2, "1", "harness/journey/fail.sh"),
    );
    let root = workspace(
        "named-fails",
        &toml,
        &[
            ("harness/journey/mark.sh", MARK),
            ("harness/journey/fail.sh", FAIL),
        ],
    );
    let output = journey_with(&root, &["2"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), "pass step 1\nfail step 2\n");
    assert_eq!(marked(&root), ["step-1"]);
}

#[test]
fn a_named_step_whose_need_fails_is_skipped_and_exits_1() {
    let toml = format!(
        "{}{}",
        step(1, "", "harness/journey/fail.sh"),
        step(2, "1", "harness/journey/mark.sh"),
    );
    let root = workspace(
        "named-need-fails",
        &toml,
        &[
            ("harness/journey/mark.sh", MARK),
            ("harness/journey/fail.sh", FAIL),
        ],
    );
    let output = journey_with(&root, &["2"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), "fail step 1\nskip step 2\n");
    assert!(marked(&root).is_empty());
}

#[test]
fn a_named_step_that_spends_is_skipped_and_exits_1() {
    let toml = format!(
        "{}[[step]]\nid = 2\nname = \"s\"\nmilestone = \"m\"\nneeds = [1]\nscript = \"harness/journey/mark.sh\"\nspend = true\n",
        step(1, "", "harness/journey/mark.sh"),
    );
    let root = workspace("named-spends", &toml, &[("harness/journey/mark.sh", MARK)]);
    let output = journey_with(&root, &["2"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(stdout(&output), "pass step 1\nskip step 2\n");
    assert_eq!(marked(&root), ["step-1"]);
}

/// Asserts that no cargo target or journey install directory exists under
/// `root/target` (leaving `target/xtask`, which holds the lock when the
/// workspace has no `.git`).
#[track_caller]
fn assert_nothing_built(root: &Path) {
    let target = root.join("target");
    if !target.exists() {
        return;
    }
    let entries: Vec<String> = fs::read_dir(&target)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        entries.iter().all(|name| name == "xtask"),
        "expected nothing built under target/, found {entries:?}"
    );
}

#[test]
fn a_named_step_that_does_not_exist_is_a_problem_before_anything_builds() {
    let root = workspace(
        "named-missing",
        &step(1, "", "harness/journey/mark.sh"),
        &[("harness/journey/mark.sh", MARK)],
    );
    let output = journey_with(&root, &["7"]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("step 7"), "{}", stderr(&output));
    assert_nothing_built(&root);
}

#[test]
fn a_build_failure_is_a_problem() {
    let root = workspace(
        "no-build",
        &step(1, "", "harness/journey/one.sh"),
        &[
            ("harness/journey/one.sh", PASS),
            ("crates/ap/src/main.rs", "fn main() { nope }\n"),
        ],
    );
    assert_eq!(journey(&root).status.code(), Some(2));
}

#[test]
fn a_missing_journey_file_is_a_problem() {
    let root = workspace("no-file", "", &[]);
    fs::remove_file(root.join("harness/journey.toml")).unwrap();
    let output = journey(&root);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("journey.toml"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_need_on_a_step_that_does_not_exist_is_a_problem() {
    let root = workspace("bad-need", &step(1, "9", "harness/journey/one.sh"), &[]);
    let output = journey(&root);
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains('9'), "{}", stderr(&output));
}

#[test]
fn a_repeated_step_id_is_a_problem() {
    let toml = format!(
        "{}{}",
        step(1, "", "harness/journey/one.sh"),
        step(1, "", "harness/journey/one.sh"),
    );
    let root = workspace("repeated", &toml, &[]);
    assert_eq!(journey(&root).status.code(), Some(2));
}

#[test]
fn a_journey_takes_only_a_step_id() {
    let root = workspace("extra", &step(1, "", "harness/journey/one.sh"), &[]);
    for args in [&["--nope"][..], &["1", "2"]] {
        let output = journey_with(&root, args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_nothing_built(&root);
    }
}

#[test]
fn a_step_without_a_name_is_a_problem() {
    let toml =
        "[[step]]\nid = 1\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\n";
    let root = workspace("no-name", toml, &[("harness/journey/one.sh", PASS)]);
    let output = journey(&root);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("`name`"), "{}", stderr(&output));
}

/// A step that spends names a provider whose key the journey knows, or none.
#[test]
fn a_mistyped_spend_is_a_problem() {
    for (name, spend, word) in [
        (
            "spend-type",
            "spend = \"true\"",
            "`spend` that isn't true or false",
        ),
        (
            "provider-name",
            "spend = true\nprovider = \"mistral\"",
            "isn't \"anthropic\", \"openai\", or \"google\"",
        ),
        (
            "provider-type",
            "spend = true\nprovider = 1",
            "`provider` that isn't a string",
        ),
        ("provider-free", "provider = \"openai\"", "doesn't spend"),
        (
            "provider-off",
            "spend = false\nprovider = \"openai\"",
            "doesn't spend",
        ),
    ] {
        let toml = format!(
            "[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\n{spend}\n"
        );
        let root = workspace(name, &toml, &[("harness/journey/one.sh", PASS)]);
        let output = journey(&root);
        assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
        assert!(stderr(&output).contains(word), "{}", stderr(&output));
    }
}

#[test]
fn a_mistyped_floor_is_a_problem() {
    let toml = "[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\nfloor = [\"floor_guest_host\"]\n";
    let root = workspace("floor-type", toml, &[("harness/journey/one.sh", PASS)]);
    let output = journey(&root);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains("floor"), "{}", stderr(&output));
}

#[test]
fn a_comment_is_not_a_floor_check() {
    let toml = "[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\nfloor = \"floor_guest_host\"\n";
    let t1 = common::manifest("t1");
    let root = workspace(
        "floor-comment",
        toml,
        &[
            ("harness/journey/one.sh", PASS),
            ("crates/t1/Cargo.toml", &t1),
            ("crates/t1/src/lib.rs", "// fn floor_guest_host() {}\n"),
        ],
    );
    assert_journey(&root, "fail step 1\njourney 0 of 1\n");
}

fn milestone(name: &str, commands: &str) -> String {
    format!(
        "[[milestone]]\nname = \"{name}\"\nsummary = \"What {name} is for\"\ncommands = [{commands}]\n\n"
    )
}

fn step_in(id: u32, milestone: &str) -> String {
    format!(
        "[[step]]\nid = {id}\nname = \"step {id}\"\nmilestone = \"{milestone}\"\nneeds = []\nscript = \"harness/journey/one.sh\"\n\n"
    )
}

/// Runs the journey on `journey`, which must be a problem that names `word`.
#[track_caller]
fn assert_problem(name: &str, toml: &str, word: &str) {
    let root = workspace_with(name, toml, &[("harness/journey/one.sh", PASS)]);
    let output = journey(&root);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    assert!(stderr(&output).contains(word), "{}", stderr(&output));
}

#[test]
fn steps_in_several_milestones_run() {
    let toml = format!(
        "{}{}{}{}{}",
        milestone("Boot", "\"ap --version\", \"ap boot\""),
        milestone("Author", "\"ap fmt\""),
        step_in(1, "Boot"),
        step_in(2, "Author"),
        step_in(3, "Boot"),
    );
    let root = workspace_with("milestones", &toml, &[("harness/journey/one.sh", PASS)]);
    assert_journey(
        &root,
        "pass step 1\npass step 2\npass step 3\njourney 3 of 3\n",
    );
}

#[test]
fn a_step_without_a_milestone_is_a_problem() {
    let toml = format!(
        "{}[[step]]\nid = 4\nname = \"s\"\nneeds = []\nscript = \"harness/journey/one.sh\"\n",
        milestone("Boot", "")
    );
    assert_problem("no-milestone", &toml, "step 4 has no `milestone`");
}

#[test]
fn a_mistyped_milestone_is_a_problem() {
    let toml = format!(
        "{}[[step]]\nid = 4\nname = \"s\"\nmilestone = 1\nneeds = []\nscript = \"harness/journey/one.sh\"\n",
        milestone("Boot", "")
    );
    assert_problem("milestone-type", &toml, "step 4 has no `milestone`");
}

#[test]
fn a_step_in_a_milestone_that_does_not_exist_is_a_problem() {
    let toml = format!("{}{}", milestone("Boot", ""), step_in(4, "Boat"));
    assert_problem(
        "unknown-milestone",
        &toml,
        "step 4 is in the milestone `Boat`",
    );
}

#[test]
fn a_milestone_with_no_step_is_a_problem() {
    let toml = format!(
        "{}{}{}",
        milestone("Boot", ""),
        milestone("Author", ""),
        step_in(1, "Boot")
    );
    assert_problem(
        "empty-milestone",
        &toml,
        "the milestone `Author` has no step",
    );
}

#[test]
fn a_repeated_milestone_is_a_problem() {
    let toml = format!(
        "{}{}{}",
        milestone("Boot", ""),
        milestone("Boot", ""),
        step_in(1, "Boot")
    );
    assert_problem(
        "repeated-milestone",
        &toml,
        "the milestone `Boot` appears twice",
    );
}

#[test]
fn a_command_in_two_milestones_is_a_problem() {
    let toml = format!(
        "{}{}{}{}",
        milestone("Boot", "\"ap boot\""),
        milestone("Author", "\"ap fmt\", \"ap boot\""),
        step_in(1, "Boot"),
        step_in(2, "Author"),
    );
    assert_problem(
        "shared-command",
        &toml,
        "the command `ap boot` is listed twice",
    );
}

#[test]
fn a_command_twice_in_one_milestone_is_a_problem() {
    let toml = format!(
        "{}{}",
        milestone("Boot", "\"ap boot\", \"ap boot\""),
        step_in(1, "Boot")
    );
    assert_problem(
        "doubled-command",
        &toml,
        "the command `ap boot` is listed twice",
    );
}

#[test]
fn a_milestone_without_a_name_is_a_problem() {
    let toml = format!("[[milestone]]\ncommands = []\n\n{}", step_in(1, "Boot"));
    assert_problem("unnamed-milestone", &toml, "a milestone has no `name`");
}

#[test]
fn a_milestone_without_commands_is_a_problem() {
    let toml = format!("[[milestone]]\nname = \"Boot\"\n\n{}", step_in(1, "Boot"));
    assert_problem(
        "no-commands",
        &toml,
        "the milestone `Boot` has no string array `commands`",
    );
}

#[test]
fn mistyped_commands_are_a_problem() {
    let toml = format!(
        "[[milestone]]\nname = \"Boot\"\ncommands = [1]\n\n{}",
        step_in(1, "Boot")
    );
    assert_problem(
        "commands-type",
        &toml,
        "the milestone `Boot` has no string array `commands`",
    );
}

/// The roadmap shows the summary, so a milestone can't leave it out or blank.
#[test]
fn a_milestone_without_a_summary_is_a_problem() {
    for (name, summary) in [
        ("no-summary", ""),
        ("blank-summary", "summary = \" \"\n"),
        ("summary-type", "summary = 1\n"),
    ] {
        let toml = format!(
            "[[milestone]]\nname = \"Boot\"\n{summary}commands = []\n\n{}",
            step_in(1, "Boot")
        );
        assert_problem(name, &toml, "the milestone `Boot` has no `summary`");
    }
}

#[test]
fn a_table_that_is_neither_a_milestone_nor_a_step_is_a_problem() {
    let toml = format!(
        "{}{}[[stage]]\nid = 1\n",
        milestone("Boot", ""),
        step_in(1, "Boot")
    );
    assert_problem(
        "other-table",
        &toml,
        "expected `[[milestone]]` or `[[step]]`, got `[[stage]]`",
    );
}

/// Whether `elf`, a 64-bit little-endian ELF file, asks for a dynamic loader.
fn has_interpreter(elf: &[u8]) -> bool {
    assert_eq!(&elf[..4], b"\x7fELF");
    let word = |at: usize, size: usize| {
        let mut bytes = [0; 8];
        bytes[..size].copy_from_slice(&elf[at..at + size]);
        u64::from_le_bytes(bytes) as usize
    };
    const PT_INTERP: usize = 3;
    let (table, entry_size, entries) = (word(32, 8), word(54, 2), word(56, 2));
    (0..entries).any(|i| word(table + i * entry_size, 4) == PT_INTERP)
}

#[cfg(target_os = "linux")]
#[test]
fn the_installed_binary_is_statically_linked() {
    let root = workspace(
        "static",
        &step(1, "", "harness/journey/one.sh"),
        &[("harness/journey/one.sh", PASS)],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
    assert!(
        root.join("target/x86_64-unknown-linux-musl/release/ap")
            .exists()
    );
    let installed = fs::read(root.join("target/journey/bin/ap")).unwrap();
    assert!(!has_interpreter(&installed));
}

#[cfg(target_os = "macos")]
#[test]
fn on_macos_ap_embeds_the_guest_and_is_signed_with_entitlements() {
    const EM_AARCH64: u16 = 183;
    let ap_src = "#[cfg(target_os = \"macos\")]\n\
        static GUEST: &[u8] = include_bytes!(env!(\"AP_GUEST\"));\n\
        #[cfg(not(target_os = \"macos\"))]\n\
        static GUEST: &[u8] = b\"\";\n\
        fn main() {\n\
            std::io::Write::write_all(&mut std::io::stdout(), GUEST).unwrap();\n\
        }\n";
    let entitlements = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/ap/ap.entitlements"),
    )
    .unwrap();
    let root = workspace(
        "macos-guest-signed",
        &step(1, "", "harness/journey/one.sh"),
        &[
            ("crates/ap/src/main.rs", ap_src),
            ("crates/ap/ap.entitlements", &entitlements),
            (
                "harness/journey/one.sh",
                "#!/bin/sh\nap >\"$HOME/guest.gz\"\n",
            ),
        ],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");

    let packed = root.join("target/journey/step-1/home/guest.gz");
    let guest = Command::new("gzip")
        .args(["--decompress", "--stdout"])
        .arg(&packed)
        .output()
        .unwrap();
    assert!(guest.status.success(), "{guest:?}");
    assert!(!has_interpreter(&guest.stdout));
    assert_eq!(guest.stdout[18..20], EM_AARCH64.to_le_bytes());

    let installed = root.join("target/journey/bin/ap");
    let signature = Command::new("codesign")
        .args(["--display", "--entitlements", "-", "--xml"])
        .arg(&installed)
        .output()
        .unwrap();
    assert!(signature.status.success(), "{signature:?}");
    let xml = String::from_utf8_lossy(&signature.stdout);
    assert!(
        xml.contains("com.apple.security.hypervisor"),
        "{signature:?}"
    );
}

#[test]
fn the_binary_is_built_without_a_c_compiler() {
    let script = "fn main() {\n    for name in [\"CC\", \"CXX\"] {\n        assert_eq!(std::env::var(name).as_deref(), Ok(\"false\"));\n    }\n}\n";
    let root = workspace(
        "no-compiler",
        &step(1, "", "harness/journey/one.sh"),
        &[
            ("harness/journey/one.sh", PASS),
            ("crates/ap/build.rs", script),
        ],
    );
    assert_journey(&root, "pass step 1\njourney 1 of 1\n");
}

/// The repository's journey scripts.
fn scripts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../harness/journey")
}

/// A new, empty directory under `name` for a test of step 13.
fn new_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("other-harness")
        .join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `script`, step 13 or one that shares its rewrite, from the directory
/// `scripts`, with no key, in a new working directory under `name`, and
/// returns its output and the `step.sh` it wrote.
fn other_harness(name: &str, scripts: &Path, script: &str) -> (Output, String) {
    let dir = new_dir(name);
    let output = Command::new("/bin/sh")
        .arg(scripts.join(script))
        .current_dir(&dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir)
        .output()
        .unwrap();
    let step = fs::read_to_string(dir.join("step.sh")).unwrap_or_default();
    (output, step)
}

/// The lines of the Agentfile that `step` builds.
fn agentfile(step: &str) -> Vec<&str> {
    step.lines()
        .skip_while(|line| *line != "cat >repo/Agentfile <<'EOF'")
        .skip(1)
        .take_while(|line| *line != "EOF")
        .collect()
}

#[test]
fn step_13_names_its_codex_model_without_a_key() {
    let (output, step) = other_harness("names", &scripts(), "13-other-harness.sh");
    // With no key, the step stops at step 12's check for one, so every check
    // of its own text has passed.
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "CODEX_API_KEY is empty, so the step can't sign Codex in\n"
    );
    let lines = agentfile(&step);
    assert!(lines.contains(&"AGENT codex"), "{lines:?}");
    assert!(lines.contains(&"MODEL gpt-6-luna"), "{lines:?}");
}

#[test]
fn step_23_names_its_opencode_model_without_a_key() {
    let (output, step) = other_harness("opencode", &scripts(), "23-opencode-prompt.sh");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "ANTHROPIC_API_KEY is empty, so the step can't sign OpenCode in\n"
    );
    let lines = agentfile(&step);
    assert!(lines.contains(&"AGENT opencode"), "{lines:?}");
    let model = "MODEL anthropic/claude-haiku-5-5";
    assert!(lines.contains(&model), "{lines:?}");
    // The grants that the step approves are the ones that its build asks for.
    let grants = r"printf 'AGENT opencode anthropic\nAUTH key\nNETWORK -\nPOLICY -\n' >grants";
    assert!(step.lines().any(|line| line == grants), "{step}");
}

#[test]
fn step_13_fails_when_its_agentfile_names_no_model() {
    let source = scripts();
    let scripts = new_dir("no-model-scripts");
    for script in ["13-other-harness.sh", "paid.sh"] {
        fs::copy(source.join(script), scripts.join(script)).unwrap();
    }
    let twelve = fs::read_to_string(source.join("12-prompt.sh")).unwrap();
    let without: String = twelve
        .lines()
        .filter(|line| !line.starts_with("MODEL "))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(without, twelve);
    fs::write(scripts.join("12-prompt.sh"), without).unwrap();
    let (output, _) = other_harness("no-model", &scripts, "13-other-harness.sh");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("can't build on it: expected 1 lines matching ^MODEL gpt-6-luna$"),
        "{}",
        stderr(&output)
    );
}

/// Runs step 30 on a Mac's record, or with none, and returns whether it passed
/// and what it said.
fn hosts(name: &str, record: Option<&str>) -> (bool, String) {
    let dir = new_dir(name);
    let path = dir.join("mac.toml");
    let mut step = Command::new("/bin/sh");
    step.arg(scripts().join("30-hosts.sh"))
        .current_dir(&dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &dir);
    if let Some(record) = record {
        fs::write(&path, record).unwrap();
        step.env("MAC_RECORD", &path);
    }
    let output = step.output().unwrap();
    (output.status.success(), stderr(&output))
}

/// A Mac's record that ended `seconds` ago, in which the tests and each of
/// `steps` passed.
fn mac_record(seconds: u64, steps: &[u32]) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let steps: String = (steps.iter())
        .map(|step| format!("{step} = \"pass\"\n"))
        .collect();
    format!(
        "commit = \"c\"\nended = {}\ntests = \"pass\"\n\n[steps]\n{steps}\n[budgets]\nboot_ms = 30\n",
        now.as_secs() - seconds
    )
}

/// The steps before Release's in the repository's own journey.
fn before_release() -> Vec<u32> {
    let text = fs::read_to_string(scripts().join("../journey.toml")).unwrap();
    text.split("[[")
        .filter(|table| table.starts_with("step]]"))
        .filter(|table| !table.contains("\nmilestone = \"Release\"\n"))
        .map(|table| {
            let (_, rest) = table.split_once("\nid = ").unwrap();
            rest.lines().next().unwrap().parse().unwrap()
        })
        .collect()
}

#[test]
fn step_30_takes_a_mac_s_record_for_36_hours() {
    let steps = before_release();
    let (passed, said) = hosts("hosts-fresh", Some(&mac_record(36 * 3600 - 600, &steps)));
    assert!(passed, "{said}");
    let (passed, said) = hosts("hosts-old", Some(&mac_record(36 * 3600, &steps)));
    assert!(!passed);
    assert_eq!(
        said,
        "the Mac's record is 36 hours old, and the limit is 36 hours\n"
    );
}

#[test]
fn step_30_names_each_thing_that_a_mac_s_record_lacks() {
    let steps = before_release();
    let (passed, said) = hosts("hosts-unread", None);
    assert!(!passed);
    assert_eq!(
        said,
        "MAC_RECORD is empty, so nothing could look for a Mac's record\n"
    );
    let (passed, said) = hosts("hosts-none", Some(""));
    assert!(!passed);
    assert_eq!(said, "found no record of a Mac's run on main\n");
    let bad = mac_record(50 * 3600, &steps)
        .replace("tests = \"pass\"", "tests = \"fail\"")
        .replace("\n3 = \"pass\"", "\n3 = \"fail\"")
        .replace("\n13 = \"pass\"", "\n13 = \"skip\"")
        .replace("\n28 = \"pass\"", "");
    let (passed, said) = hosts("hosts-bad", Some(&bad));
    assert!(!passed);
    assert_eq!(
        said,
        "the Mac's record is 50 hours old, and the limit is 36 hours\nthe Mac's tests didn't pass\nstep 3 didn't pass on the Mac: fail\nstep 13 didn't pass on the Mac: skip\nstep 28 didn't pass on the Mac: not in its record\n"
    );
}

/// A step that the journey gains is needed too, and Release's own steps, which
/// no record here has, aren't.
#[test]
fn step_30_takes_its_steps_from_the_journey() {
    let (passed, said) = hosts("hosts-steps", Some(&mac_record(0, &[])));
    assert!(!passed);
    let expected: String = before_release()
        .iter()
        .map(|step| format!("step {step} didn't pass on the Mac: not in its record\n"))
        .collect();
    assert_eq!(said, expected);
}
