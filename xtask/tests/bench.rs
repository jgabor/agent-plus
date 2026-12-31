//! Runs `bench` in real git repositories, on a workspace small enough to build
//! in moments. A fake `gh` on `PATH` stands in for GitHub, so no test reaches
//! it. So that a busy machine changes no result, a test that needs a pass has a
//! band that no time gets past, one that needs a fail plants a larger binary,
//! and one that counts runs has no band, so the bench adds none. Only a test of
//! what is timed compares times, and it plants a sleep far longer than a stall.

#![cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "the tests that use them need Linux")
)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod common;

/// A band of an hour, as every budget of a time here has it. `tight` narrows it.
const WIDE_BAND: &str = "band_abs = 3600000.0\n";
const BUDGETS: &str = "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nband_abs = 3600000.0\n\n[[budget]]\nkey = \"binary_bytes\"\nname = \"b\"\n";
/// A budget that `LARGE` is over and `FAST` isn't, whatever the time they take.
const SIZE_BUDGETS: &str = "[[budget]]\nkey = \"binary_bytes\"\nname = \"b\"\nband_abs = 65536.0\n";
/// A budget with a target, for the scores, which read only the ledger.
const SCORED: &str = "[[budget]]\nkey = \"idle_mib\"\nname = \"idle\"\ntarget = 150.0\n";
const BOOT_BUDGETS: &str =
    "[[budget]]\nkey = \"boot_ms\"\nname = \"boot\"\ntarget = 150.0\nband_abs = 3600000.0\n";
const BOOTS: &str = "fn main() {\n    if std::env::args().nth(1).as_deref() == Some(\"boot\") {\n        // before\n        println!(\"7.3.3-ap.1\");\n        // after\n    }\n}\n";
const COUNTS_RUNS: &str = "use std::io::Write;\nfn main() {\n    if std::env::args().nth(1).as_deref() == Some(\"boot\") {\n        let home = std::env::var(\"HOME\").unwrap();\n        let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(format!(\"{home}/runs\")).unwrap();\n        writeln!(runs, \"run\").unwrap();\n        // before\n        println!(\"7.3.3-ap.1\");\n    }\n}\n";
const NO_BOOT: &str = "fn main() -> std::process::ExitCode {\n    if std::env::args().nth(1).as_deref() == Some(\"--version\") {\n        return std::process::ExitCode::SUCCESS;\n    }\n    eprintln!(\"usage: ap --version\");\n    std::process::ExitCode::from(2)\n}\n";
const BOOT_FAILS: &str = "fn main() -> std::process::ExitCode {\n    if std::env::args().nth(1).as_deref() == Some(\"--version\") {\n        return std::process::ExitCode::SUCCESS;\n    }\n    eprintln!(\"ap: no kvm\");\n    std::process::ExitCode::from(1)\n}\n";
const FAST: &str = "fn main() {\n    // before\n}\n";
/// `FAST`, with a binary 1 MiB larger.
const LARGE: &str = "fn main() {\n    std::hint::black_box(&[1u8; 1 << 20]);\n}\n";
const BUILD_BUDGETS: &str =
    "[[budget]]\nkey = \"noop_build_ms\"\nname = \"build\"\ntarget = 100.0\nband_abs = 3600000.0\n";
/// An `ap build` that fails unless it has an approval file, a directory with
/// an Agentfile, and an `Agentfile.lock` whose harness its `HOME`'s download
/// cache holds, and counts its runs in its `HOME`.
const BUILDS: &str = "use std::io::Write;\nfn main() -> std::process::ExitCode {\n    let args: Vec<String> = std::env::args().skip(1).collect();\n    if args.first().map(String::as_str) != Some(\"build\") {\n        return std::process::ExitCode::SUCCESS;\n    }\n    let asks = \"NETWORK +\\nPOLICY +\\n\";\n    let Some(file) = args.iter().find_map(|a| a.strip_prefix(\"--approve=\")) else {\n        eprint!(\"ap: Agentfile asks for these grants:\\n{}ap: approve them on a terminal, or with `--approve=<file>`\\n\", asks.lines().map(|l| format!(\"  {l}\\n\")).collect::<String>());\n        return std::process::ExitCode::from(1);\n    };\n    let approved = std::fs::read_to_string(file).ok();\n    let dir = std::path::Path::new(args.last().unwrap());\n    if approved.as_deref() != Some(asks) || !dir.join(\"Agentfile\").is_file() {\n        eprintln!(\"ap: needs approval {args:?}\");\n        return std::process::ExitCode::from(1);\n    }\n    let home = std::env::var(\"HOME\").unwrap();\n    let lock = std::fs::read_to_string(dir.join(\"Agentfile.lock\")).unwrap_or_default();\n    let digest = match lock.trim_end().split(' ').collect::<Vec<_>>()[..] { [\"HARNESS\", \"claude\", \"0.0.0\", \"x86_64\", x86_64, \"arm64\", arm64] if x86_64 == arm64 => x86_64, _ => \"\" };\n    if digest.len() != 64 || !std::path::Path::new(&home).join(\".cache/ap\").join(digest).is_file() {\n        eprintln!(\"ap: Agentfile.lock locks no harness the cache holds\");\n        return std::process::ExitCode::from(1);\n    }\n    // before\n    let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(format!(\"{home}/builds\")).unwrap();\n    writeln!(runs, \"build\").unwrap();\n    std::process::ExitCode::SUCCESS\n}\n";
const JOURNEY: &str = "[[milestone]]\nname = \"m\"\nsummary = \"s\"\ncommands = []\n\n[[step]]\nid = 1\nname = \"s\"\nmilestone = \"m\"\nneeds = []\nscript = \"harness/journey/one.sh\"\n";
const RESULT: &str = "target/bench/result.toml";

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn record_text(budgets: &str) -> String {
    format!(
        "issue = 5\npr = 9\ncommit = \"old\"\ndate = \"2026-01-01\"\nhost = \"h\"\nspec = {{ proven = 0, promises = 1 }}\njourney = {{ passing = 0, steps = 1 }}\nreason = \"\"\n\n[budgets]\n{budgets}"
    )
}

struct Repo {
    root: PathBuf,
    bin: PathBuf,
}

impl Repo {
    fn new(name: &str, budgets: &str) -> Repo {
        Repo::with(name, budgets, FAST, &[])
    }

    fn with(name: &str, budgets: &str, ap: &str, extra: &[(&str, &str)]) -> Repo {
        let parent = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("bench")
            .join(name);
        if parent.exists() {
            fs::remove_dir_all(&parent).unwrap();
        }
        let repo = Repo {
            root: parent.join("repo"),
            bin: parent.join("bin"),
        };
        fs::create_dir_all(&repo.bin).unwrap();
        repo.set_gh("echo \"unexpected gh call: $*\" >&2\nexit 3\n");
        let files = [
            ("SPEC.md", "# A\n\nOne.\n"),
            ("harness/budgets.toml", budgets),
            ("harness/journey.toml", JOURNEY),
            ("harness/journey/one.sh", "#!/bin/sh\nexit 0\n"),
        ];
        common::workspace(&repo.root, ap, files.iter().chain(extra));
        repo.git(&["init", "-q", "-b", "main"]);
        repo.commit();
        repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        repo.git(&["checkout", "-q", "-b", "work"]);
        repo
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .current_dir(&self.root)
            .env("CARGO_HOME", common::cargo_home())
            .env("PATH", common::path(&[&self.bin]))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("XTASK_ACTIVITY_HELD");
        command
    }

    fn write(&self, path: &str, content: &str) {
        common::write(&self.root, path, content);
    }

    #[track_caller]
    fn git(&self, args: &[&str]) {
        let output = self.command("git").args(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "change",
        ]);
    }

    fn plant(&self, ap: &str) {
        self.write("crates/ap/src/main.rs", ap);
        self.commit();
    }

    fn set_gh(&self, body: &str) {
        let path = self.bin.join("gh");
        common::write_tool(&path, &format!("#!/bin/sh\n{body}"));
    }

    /// Gives this branch one open PR with this text as its body.
    fn set_pr_body(&self, body: &str) {
        let body = body.replace('\n', "\\n");
        self.set_gh(&format!("cat <<'END'\n[{{\"body\":\"{body}\"}}]\nEND\n"));
    }

    fn xtask(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .output()
            .unwrap()
    }

    fn bench(&self) -> Output {
        self.xtask(&["bench"])
    }

    fn record(&self) -> String {
        let output = self.xtask(&["record", "--issue", "6", "--pr", "7"]);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        fs::read_to_string(self.root.join("harness/ledger/6.toml")).unwrap()
    }

    fn result_exists(&self) -> bool {
        self.root.join(RESULT).exists()
    }
}

#[track_caller]
fn assert_passes(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
    assert!(
        stdout(output).ends_with("bench: pass\n"),
        "{}",
        stdout(output)
    );
}

#[track_caller]
fn assert_problem(output: &Output, message: &str) {
    assert_eq!(output.status.code(), Some(2), "{}", stdout(output));
    assert!(stderr(output).contains(message), "{}", stderr(output));
}

#[cfg(target_os = "linux")]
#[test]
fn level_builds_pass() {
    let repo = Repo::new("level", BUDGETS);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass version_ms "), "{out}");
    assert!(out.contains("recorded binary_bytes "), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn boot_is_measured_for_the_base_and_the_candidate() {
    let repo = Repo::with("boot", BOOT_BUDGETS, BOOTS, &[]);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass boot_ms base "), "{out}");
    assert!(out.contains(" candidate "), "{out}");
    assert!(repo.record().contains("boot_ms = "));
}

#[cfg(target_os = "linux")]
#[test]
fn a_planted_boot_slowdown_fails() {
    let repo = Repo::with("boot-slow", &tight(BOOT_BUDGETS), BOOTS, &[]);
    repo.set_gh("echo '[]'\n");
    repo.plant(&slow(BOOTS, "// before"));
    let output = repo.bench();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("fail boot_ms "),
        "{}",
        stdout(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn boot_is_timed_to_the_ready_line_and_not_to_the_exit() {
    let repo = Repo::with("boot-exit", &no_band(BOOT_BUDGETS), BOOTS, &[]);
    repo.plant(&slow(BOOTS, "// after"));
    assert_sleep_is_not_timed(&repo.bench(), "boot_ms");
}

/// `budgets` with a band of 25 ms.
fn tight(budgets: &str) -> String {
    assert!(budgets.contains(WIDE_BAND), "{budgets}");
    budgets.replace(WIDE_BAND, "band_abs = 25.0\n")
}

/// How long a slow `ap` sleeps. A sleep never ends early, so only the fast runs
/// it is compared with can change a result, and at least 8 of a bench's have to
/// take about this long. The slowest of 56,541 runs of a program that does
/// nothing took 104 ms, on a machine with a load of three times its processors.
const SLEEP_MS: u32 = 500;

/// `ap`, which sleeps at `at`.
fn slow(ap: &str, at: &str) -> String {
    assert!(ap.contains(at), "{at}");
    ap.replace(
        at,
        &format!("std::thread::sleep(std::time::Duration::from_millis({SLEEP_MS}));"),
    )
}

/// `budgets` with no band, so the bench runs 15 pairs of each however busy
/// the machine is.
fn no_band(budgets: &str) -> String {
    budgets
        .lines()
        .filter(|line| !line.starts_with("band_"))
        .map(|line| format!("{line}\n"))
        .collect()
}

/// The candidate sleeps in each run, and the median of its times leaves the
/// sleep out. If the sleep were timed, no time could be shorter than it.
#[track_caller]
fn assert_sleep_is_not_timed(output: &Output, key: &str) {
    assert_passes(output);
    let out = stdout(output);
    let candidate: f64 = out
        .lines()
        .find(|line| line.starts_with(&format!("recorded {key} base ")))
        .and_then(|line| line.rsplit(' ').next())
        .unwrap_or_else(|| panic!("{out}"))
        .parse()
        .unwrap();
    assert!(candidate < f64::from(SLEEP_MS), "{out}");
}

/// `ap`, 100 ms slower at `at` in the 2nd, 3rd, and 4th of its timed runs, as
/// a busy machine can make it. Three of the first 15 differences are then past
/// a band of 25 ms, and the rest within it, so a budget with a band runs 15
/// more pairs. It counts its runs in a file in `HOME` that only it writes.
fn busy(ap: &str, at: &str) -> String {
    assert!(ap.contains(at), "{at}");
    ap.replace(
        at,
        r#"let busy = std::path::Path::new(&std::env::var("HOME").unwrap()).join("busy");
    let call = std::fs::read(&busy).unwrap_or_default().len();
    std::fs::write(&busy, vec![b'.'; call + 1]).unwrap();
    if (2..=4).contains(&call) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }"#,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn each_build_gets_one_warm_up_and_all_runs_share_a_home() {
    let repo = Repo::with("boot-warm", &no_band(BOOT_BUDGETS), COUNTS_RUNS, &[]);
    repo.plant(&busy(COUNTS_RUNS, "// before"));
    assert_passes(&repo.bench());
    let runs = fs::read_to_string(repo.root.join("target/bench/home/runs")).unwrap();
    assert_eq!(runs.lines().count(), 2 * (1 + 15));
}

#[cfg(target_os = "linux")]
#[test]
fn a_base_with_no_boot_command_is_no_comparison() {
    let repo = Repo::with("boot-none", BOOT_BUDGETS, NO_BOOT, &[]);
    repo.plant(BOOTS);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("no-comparison boot_ms candidate "), "{out}");
    assert!(repo.record().contains("boot_ms = "));
}

/// Old builds can't change, so the exit status decides, and not the wording.
#[cfg(target_os = "linux")]
#[test]
fn a_base_that_exits_with_the_usage_status_is_no_comparison_whatever_it_says() {
    let reworded = NO_BOOT.replace("usage: ap --version", "try `ap --version`");
    let repo = Repo::with("boot-reworded", BOOT_BUDGETS, &reworded, &[]);
    repo.plant(BOOTS);
    let output = repo.bench();
    assert_passes(&output);
    assert!(
        stdout(&output).contains("no-comparison boot_ms candidate "),
        "{}",
        stdout(&output)
    );
}

/// An `ap boot` that only runs with no arguments, as if `--timeout` were
/// renamed.
const BOOT_WITHOUT_TIMEOUT: &str = "fn main() -> std::process::ExitCode {\n    let args: Vec<String> = std::env::args().skip(1).collect();\n    if args == [\"boot\"] {\n        println!(\"7.3.3-ap.1\");\n    } else if args != [\"--version\"] {\n        eprintln!(\"usage: ap boot\");\n        return std::process::ExitCode::from(2);\n    }\n    std::process::ExitCode::SUCCESS\n}\n";

#[cfg(target_os = "linux")]
#[test]
fn a_base_whose_boot_rejects_the_timeout_is_a_problem() {
    let repo = Repo::with("boot-renamed", BOOT_BUDGETS, BOOT_WITHOUT_TIMEOUT, &[]);
    repo.plant(BOOTS);
    let output = repo.bench();
    assert!(
        !stdout(&output).contains("no-comparison boot_ms"),
        "{}",
        stdout(&output)
    );
    assert_problem(&output, "--timeout");
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_boot_that_prints_usage_text_is_a_problem() {
    let confused = BOOT_FAILS
        .replace("ap: no kvm", "usage: no kvm")
        .replace("ExitCode::from(1)", "ExitCode::from(125)");
    let repo = Repo::with("boot-confused", BOOT_BUDGETS, &confused, &[]);
    repo.plant(BOOTS);
    assert_problem(&repo.bench(), "no kvm");
}

#[test]
fn a_candidate_with_no_boot_command_is_a_problem() {
    let repo = Repo::with("boot-lost", BOOT_BUDGETS, BOOTS, &[]);
    repo.plant(NO_BOOT);
    assert_problem(&repo.bench(), "boot");
}

#[cfg(target_os = "linux")]
#[test]
fn a_boot_that_writes_more_errors_than_a_pipe_holds_is_a_problem() {
    let loud = BOOT_FAILS.replace(
        "eprintln!(\"ap: no kvm\");",
        "eprintln!(\"ap: no kvm {}\", \"x\".repeat(1 << 17));",
    );
    let repo = Repo::with("boot-loud", BOOT_BUDGETS, &loud, &[]);
    repo.plant(BOOTS);
    assert_problem(&repo.bench(), "no kvm");
}

#[cfg(target_os = "linux")]
#[test]
fn a_base_whose_boot_fails_is_a_problem() {
    let repo = Repo::with("boot-broken", BOOT_BUDGETS, BOOT_FAILS, &[]);
    repo.plant(BOOTS);
    assert_problem(&repo.bench(), "no kvm");
}

#[cfg(target_os = "linux")]
#[test]
fn noop_build_is_measured_for_the_base_and_the_candidate() {
    let repo = Repo::with("build", BUILD_BUDGETS, BUILDS, &[]);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass noop_build_ms base "), "{out}");
    assert!(!out.contains("skip noop_build_ms"), "{out}");
    assert!(repo.record().contains("noop_build_ms = "));
}

#[cfg(target_os = "linux")]
#[test]
fn a_planted_noop_build_slowdown_fails() {
    let repo = Repo::with("build-slow", &tight(BUILD_BUDGETS), BUILDS, &[]);
    repo.set_gh("echo '[]'\n");
    repo.plant(&slow(BUILDS, "// before"));
    let output = repo.bench();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("fail noop_build_ms "),
        "{}",
        stdout(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn each_binary_builds_once_to_warm_up_in_a_home_of_its_own() {
    let repo = Repo::with("build-warm", &no_band(BUILD_BUDGETS), BUILDS, &[]);
    repo.plant(&busy(BUILDS, "// before"));
    assert_passes(&repo.bench());
    for binary in ["base", "candidate"] {
        let path = repo.root.join("target/bench/noop/home").join(binary);
        let runs = fs::read_to_string(path.join("builds")).unwrap();
        assert_eq!(runs.lines().count(), 1 + 15, "{binary}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_base_with_no_build_command_is_no_comparison() {
    let repo = Repo::with("build-none", BUILD_BUDGETS, NO_BOOT, &[]);
    repo.plant(BUILDS);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(
        out.contains("no-comparison noop_build_ms candidate "),
        "{out}"
    );
    assert!(repo.record().contains("noop_build_ms = "));
}

/// A base from before `--approve`, which builds without approving anything.
/// It can't do the work the candidate is timed on, so it isn't compared.
#[cfg(target_os = "linux")]
#[test]
fn a_base_whose_build_rejects_approve_is_no_comparison() {
    let old = BUILDS.replace(
        "    let asks",
        "    if args.iter().any(|a| a.starts_with(\"--approve\")) {\n        return std::process::ExitCode::from(2);\n    }\n    if args.len() == 2 {\n        return std::process::ExitCode::SUCCESS;\n    }\n    let asks",
    );
    let repo = Repo::with("build-old", BUILD_BUDGETS, &old, &[]);
    repo.plant(BUILDS);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(
        out.contains("no-comparison noop_build_ms candidate "),
        "{out}"
    );
}

/// A candidate that asks for a grant the base doesn't know approves its own
/// grants, and the base approves its own.
#[cfg(target_os = "linux")]
#[test]
fn each_build_approves_the_grants_it_asks_for() {
    let repo = Repo::with("build-grant", BUILD_BUDGETS, BUILDS, &[]);
    repo.plant(&BUILDS.replace("NETWORK +\\n", "NETWORK +\\nNETWORK +github.com\\n"));
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass noop_build_ms base "), "{out}");
}

/// A candidate that writes a lockfile line the base can't read doesn't break
/// the base's builds, because each builds from its own copy of the agent.
#[cfg(target_os = "linux")]
#[test]
fn a_lockfile_line_the_base_rejects_leaves_the_base_measured() {
    let repo = Repo::with("build-lock", BUILD_BUDGETS, BUILDS, &[]);
    let newer = BUILDS
        .replace(
            "lock.trim_end()",
            "lock.lines().next().unwrap_or_default()",
        )
        .replace(
            "    // before",
            "    if !lock.contains(\"\\nOS \") {\n        std::fs::write(dir.join(\"Agentfile.lock\"), format!(\"{lock}OS minimal\\n\")).unwrap();\n    }\n    // before",
        );
    assert_eq!(newer.matches("OS minimal").count(), 1, "{newer}");
    assert!(newer.contains(".lines().next()"), "{newer}");
    repo.plant(&newer);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass noop_build_ms base "), "{out}");
}

#[test]
fn a_candidate_with_no_build_command_is_a_problem() {
    let repo = Repo::with("build-lost", BUILD_BUDGETS, BUILDS, &[]);
    repo.plant(NO_BOOT);
    assert_problem(&repo.bench(), "build");
}

#[cfg(target_os = "linux")]
#[test]
fn a_base_whose_build_fails_is_a_problem() {
    let broken = BUILDS.replace(
        "// before",
        "eprintln!(\"ap: broken store\");\n    return std::process::ExitCode::from(1);",
    );
    let repo = Repo::with("build-broken", BUILD_BUDGETS, &broken, &[]);
    repo.plant(BUILDS);
    assert_problem(&repo.bench(), "broken store");
}

const RUN_BUDGETS: &str =
    "[[budget]]\nkey = \"run_ms\"\nname = \"run\"\ntarget = 1000.0\nband_abs = 3600000.0\n";
/// `Repo::with`, with a fake harness in the workspace too, which the bench
/// builds and puts in the download cache.
fn harness_repo(name: &str, budgets: &str, ap: &str, extra: &[(&str, &str)]) -> Repo {
    let manifest = common::manifest("fake-harness");
    let harness = [
        ("crates/fake-harness/Cargo.toml", manifest.as_str()),
        ("crates/fake-harness/src/main.rs", "fn main() {}\n"),
    ];
    Repo::with(name, budgets, ap, &[&harness[..], extra].concat())
}
/// An `ap` whose `build` fails unless its grants are approved and its
/// `HOME`'s download cache holds the harness the lockfile pins, and then
/// marks the directory's agent built in `HOME`. Its `run <agent> -p <prompt>`
/// fails unless that agent is built, prints a line, and counts the run in
/// `HOME`, with the name of the process that started it.
const RUNS: &str = r#"use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let home = std::env::var("HOME").unwrap();
    let home = Path::new(&home);
    match args.first().map(String::as_str) {
        Some("build") => {
            let asks = "NETWORK -\nPOLICY +\n";
            let Some(file) = args.iter().find_map(|a| a.strip_prefix("--approve=")) else {
                eprint!("ap: Agentfile asks for these grants:\n{}ap: approve them on a terminal, or with `--approve=<file>`\n", asks.lines().map(|l| format!("  {l}\n")).collect::<String>());
                return ExitCode::from(1);
            };
            let approved = std::fs::read_to_string(file).ok();
            let dir = Path::new(args.last().unwrap());
            if approved.as_deref() != Some(asks) || !dir.join("Agentfile").is_file() {
                eprintln!("ap: needs approval {args:?}");
                return ExitCode::from(1);
            }
            let lock = std::fs::read_to_string(dir.join("Agentfile.lock")).unwrap_or_default();
            let digest = match lock.trim_end().split(' ').collect::<Vec<_>>()[..] { ["HARNESS", "claude", "0.0.0", "x86_64", x86_64, "arm64", arm64] if x86_64 == arm64 => x86_64, _ => "" };
            if digest.len() != 64 || !home.join(".cache/ap").join(digest).is_file() {
                eprintln!("ap: Agentfile.lock locks no harness the cache holds");
                return ExitCode::from(1);
            }
            let name = dir.file_name().unwrap().to_str().unwrap();
            std::fs::write(home.join(format!("built-{name}")), "").unwrap();
            ExitCode::SUCCESS
        }
        Some("run") => {
            if args.len() != 4 || args[2] != "-p" {
                eprintln!("usage: ap run agent -p prompt");
                return ExitCode::from(2);
            }
            if !home.join(format!("built-{}", args[1])).is_file() {
                eprintln!("ap: no agent {}", args[1]);
                return ExitCode::from(125);
            }
            // before
            println!("{{\"arguments\":[]}}");
            // after
            let parent = std::os::unix::process::parent_id();
            let parent = std::fs::read_to_string(format!("/proc/{parent}/comm")).unwrap();
            let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(home.join("runs")).unwrap();
            write!(runs, "{} {parent}", args[1]).unwrap();
            ExitCode::SUCCESS
        }
        Some("--version") => ExitCode::SUCCESS,
        _ => {
            eprintln!("usage: ap");
            ExitCode::from(2)
        }
    }
}
"#;

fn run_repo(name: &str, ap: &str) -> Repo {
    harness_repo(name, RUN_BUDGETS, ap, &[])
}

#[cfg(target_os = "linux")]
#[test]
fn run_is_measured_for_the_base_and_the_candidate() {
    let repo = run_repo("run", RUNS);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass run_ms base "), "{out}");
    assert!(!out.contains("skip run_ms"), "{out}");
    assert!(repo.record().contains("run_ms = "));
}

#[cfg(target_os = "linux")]
#[test]
fn a_planted_run_slowdown_fails() {
    let repo = harness_repo("run-slow", &tight(RUN_BUDGETS), RUNS, &[]);
    repo.set_gh("echo '[]'\n");
    repo.plant(&slow(RUNS, "// before"));
    let output = repo.bench();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("fail run_ms "),
        "{}",
        stdout(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn run_is_timed_to_the_first_output_and_not_to_the_exit() {
    let repo = harness_repo("run-exit", &no_band(RUN_BUDGETS), RUNS, &[]);
    repo.plant(&slow(RUNS, "// after"));
    assert_sleep_is_not_timed(&repo.bench(), "run_ms");
}

/// Each binary builds an agent of its own, so each runs what it built, and
/// all runs share one `HOME`, so they share one store and download cache.
#[cfg(target_os = "linux")]
#[test]
fn each_binary_builds_its_agent_and_runs_it_once_to_warm_up_in_one_home() {
    let repo = harness_repo("run-warm", &no_band(RUN_BUDGETS), RUNS, &[]);
    repo.plant(&busy(RUNS, "// before"));
    assert_passes(&repo.bench());
    let home = repo.root.join("target/bench/run/home");
    let runs = fs::read_to_string(home.join("runs")).unwrap();
    for agent in ["base", "candidate"] {
        assert!(home.join(format!("built-{agent}")).is_file(), "{agent}");
        let count = runs
            .lines()
            .filter(|line| line.starts_with(&format!("{agent} ")))
            .count();
        assert_eq!(count, 1 + 15, "{runs}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn every_run_has_a_timeout() {
    let repo = run_repo("run-timeout", RUNS);
    assert_passes(&repo.bench());
    let runs = fs::read_to_string(repo.root.join("target/bench/run/home/runs")).unwrap();
    assert!(!runs.is_empty());
    for line in runs.lines() {
        assert!(line.ends_with(" timeout"), "{runs}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_base_with_no_run_command_is_no_comparison() {
    let old = RUNS.replace("Some(\"run\") =>", "Some(\"gone\") =>");
    let repo = run_repo("run-none", &old);
    repo.plant(RUNS);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("no-comparison run_ms candidate "), "{out}");
    assert!(repo.record().contains("run_ms = "));
}

/// A base from before `ap run` may not build today's Agentfile either, so it
/// isn't asked to.
#[cfg(target_os = "linux")]
#[test]
fn a_base_with_no_run_command_is_not_asked_to_build() {
    let repo = run_repo("run-none-build", NO_BOOT);
    repo.plant(RUNS);
    let output = repo.bench();
    assert_passes(&output);
    assert!(
        stdout(&output).contains("no-comparison run_ms candidate "),
        "{}",
        stdout(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_candidate_with_no_run_command_is_a_problem() {
    let repo = run_repo("run-lost", RUNS);
    repo.plant(&RUNS.replace("Some(\"run\") =>", "Some(\"gone\") =>"));
    assert_problem(&repo.bench(), "run");
}

/// A candidate that records the harness as a grant under `NETWORK -` runs
/// next to a base that doesn't know that grant.
#[cfg(target_os = "linux")]
#[test]
fn each_run_approves_the_grants_its_build_asks_for() {
    let repo = run_repo("run-grant", RUNS);
    repo.plant(&RUNS.replace("NETWORK -\\n", "NETWORK -\\nAGENT claude\\n"));
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass run_ms base "), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_base_whose_run_fails_is_a_problem() {
    let broken = RUNS.replace(
        "// before",
        "eprintln!(\"ap: no kvm\");\n            return ExitCode::from(125);",
    );
    let repo = run_repo("run-broken", &broken);
    repo.plant(RUNS);
    assert_problem(&repo.bench(), "no kvm");
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_that_prints_nothing_is_a_problem() {
    let silent = RUNS.replace("println!(\"{{\\\"arguments\\\":[]}}\");", "");
    assert_ne!(silent, RUNS);
    let repo = run_repo("run-silent", RUNS);
    repo.plant(&silent);
    assert_problem(&repo.bench(), "printed nothing");
}

#[cfg(target_os = "linux")]
#[test]
fn run_needs_the_fake_harness_package() {
    let repo = Repo::with("run-no-harness", RUN_BUDGETS, RUNS, &[]);
    assert_problem(&repo.bench(), "fake-harness");
}

const IDLE_BUDGETS: &str = "[[budget]]\nkey = \"idle_mib\"\nname = \"idle\"\ntarget = 64.0\nband_pct = 10.0\nband_abs = 16.0\n";
/// An `ap` whose `build` is `RUNS`'s, and keeps the agent's Agentfile in
/// `HOME`. Its `run <agent> -p <prompt>` fails unless that agent is built,
/// starts a process that holds the run, as a run process holds a VM, prints
/// a line, and counts the run in `HOME`, with both processes and the name of
/// the process that started it. If the agent's harness waits, both then
/// wait until the run is ended, and otherwise the run ends.
const IDLES: &str = r#"use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let home = std::env::var("HOME").unwrap();
    let home = Path::new(&home);
    match args.first().map(String::as_str) {
        Some("build") => {
            let asks = "NETWORK -\nPOLICY +\n";
            let Some(file) = args.iter().find_map(|a| a.strip_prefix("--approve=")) else {
                eprint!("ap: Agentfile asks for these grants:\n{}ap: approve them on a terminal, or with `--approve=<file>`\n", asks.lines().map(|l| format!("  {l}\n")).collect::<String>());
                return ExitCode::from(1);
            };
            let approved = std::fs::read_to_string(file).ok();
            let dir = Path::new(args.last().unwrap());
            if approved.as_deref() != Some(asks) || !dir.join("Agentfile").is_file() {
                eprintln!("ap: needs approval {args:?}");
                return ExitCode::from(1);
            }
            let lock = std::fs::read_to_string(dir.join("Agentfile.lock")).unwrap_or_default();
            let digest = match lock.trim_end().split(' ').collect::<Vec<_>>()[..] { ["HARNESS", "claude", "0.0.0", "x86_64", x86_64, "arm64", arm64] if x86_64 == arm64 => x86_64, _ => "" };
            if digest.len() != 64 || !home.join(".cache/ap").join(digest).is_file() {
                eprintln!("ap: Agentfile.lock locks no harness the cache holds");
                return ExitCode::from(1);
            }
            let name = dir.file_name().unwrap().to_str().unwrap();
            std::fs::copy(dir.join("Agentfile"), home.join(format!("built-{name}"))).unwrap();
            ExitCode::SUCCESS
        }
        Some("hold") => {
            // held
            println!("ready");
            let parent = std::os::unix::process::parent_id();
            while std::os::unix::process::parent_id() == parent {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            ExitCode::SUCCESS
        }
        Some("run") => {
            if args.len() != 4 || args[2] != "-p" {
                eprintln!("usage: ap run agent -p prompt");
                return ExitCode::from(2);
            }
            let Ok(agentfile) = std::fs::read_to_string(home.join(format!("built-{}", args[1]))) else {
                eprintln!("ap: no agent {}", args[1]);
                return ExitCode::from(125);
            };
            let mut held = std::process::Command::new(std::env::current_exe().unwrap()).arg("hold").stdout(std::process::Stdio::piped()).spawn().unwrap();
            std::io::Read::read_exact(&mut held.stdout.take().unwrap(), &mut [0; 1]).unwrap();
            let parent = std::os::unix::process::parent_id();
            let parent = std::fs::read_to_string(format!("/proc/{parent}/comm")).unwrap();
            let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(home.join("runs")).unwrap();
            writeln!(runs, "{} {} {} {}", args[1], std::process::id(), held.id(), parent.trim()).unwrap();
            println!("{{\"arguments\":[]}}");
            if agentfile.lines().any(|line| line.starts_with("ENV FAKE_HARNESS_SLEEP ")) {
                std::thread::sleep(std::time::Duration::from_secs(300));
            }
            held.kill().unwrap();
            held.wait().unwrap();
            ExitCode::SUCCESS
        }
        Some("--version") => ExitCode::SUCCESS,
        _ => {
            eprintln!("usage: ap");
            ExitCode::from(2)
        }
    }
}
"#;

fn idle_repo(name: &str, ap: &str) -> Repo {
    harness_repo(name, IDLE_BUDGETS, ap, &[])
}

/// `IDLES`, with the process that holds the run holding `mib` more.
fn larger_hold(mib: usize) -> String {
    IDLES.replace(
        "// held",
        &format!(
            "let held = std::hint::black_box(vec![1u8; {mib} << 20]);\n            std::hint::black_box(&held);"
        ),
    )
}

/// A run's process can be read while its reaper reaps it: first as a zombie,
/// `Z`, and then as dead, `X`, until the kernel releases it. Each of those
/// readings says it ended.
#[test]
fn a_process_that_its_reaper_is_reaping_has_ended() {
    let stat = common::ps_stat(&std::process::id().to_string()).unwrap();
    assert!(common::alive(&stat), "{stat:?}");
    let rest = &stat.trim_start()[1..];
    for state in ['Z', 'X'] {
        let ended = format!("{state}{rest}");
        assert!(!common::alive(&ended), "{ended:?}");
    }
}

/// The pids of every process each idle run started, read from `HOME`.
fn idle_runs(repo: &Repo) -> Vec<String> {
    let runs = fs::read_to_string(repo.root.join("target/bench/idle/home/runs")).unwrap();
    runs.lines().map(str::to_string).collect()
}

#[cfg(target_os = "linux")]
#[test]
fn idle_is_measured_for_the_base_and_the_candidate() {
    let repo = idle_repo("idle", IDLES);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("pass idle_mib base "), "{out}");
    assert!(repo.record().contains("idle_mib = "));
}

#[cfg(target_os = "linux")]
#[test]
fn a_planted_idle_regression_fails() {
    let repo = idle_repo("idle-larger", IDLES);
    repo.set_gh("echo '[]'\n");
    repo.plant(&larger_hold(64));
    let output = repo.bench();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("fail idle_mib "),
        "{}",
        stdout(&output)
    );
}

/// Memory stands in for time, which the bench compares in the same way, because
/// a busy machine doesn't change it.
#[cfg(target_os = "linux")]
#[test]
fn an_improvement_past_the_band_passes() {
    let repo = idle_repo("idle-smaller", &larger_hold(64));
    repo.plant(IDLES);
    let output = repo.bench();
    assert_passes(&output);
    assert!(
        stdout(&output).contains("pass idle_mib "),
        "{}",
        stdout(&output)
    );
}

/// The memory is counted where it is held, and only while it is: a block the
/// process under `ap run` holds counts, at its size.
#[cfg(target_os = "linux")]
#[test]
fn idle_counts_every_process_under_ap_run() {
    let repo = idle_repo("idle-held", &larger_hold(64));
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    let value = out
        .lines()
        .find_map(|line| line.strip_prefix("pass idle_mib base "))
        .and_then(|rest| rest.split(' ').next())
        .unwrap_or_else(|| panic!("{out}"));
    let value: f64 = value.parse().unwrap();
    assert!((64.0..96.0).contains(&value), "{out}");
}

/// Each binary builds an agent of its own, whose harness waits, and runs it
/// once to warm up. Every run is under `timeout`, and has stopped, with every
/// process it started, by the time the bench ends.
#[cfg(target_os = "linux")]
#[test]
fn every_idle_run_waits_has_a_timeout_and_stops() {
    let repo = harness_repo("idle-stops", &no_band(IDLE_BUDGETS), IDLES, &[]);
    assert_passes(&repo.bench());
    let home = repo.root.join("target/bench/idle/home");
    let runs = idle_runs(&repo);
    for agent in ["base", "candidate"] {
        let built = fs::read_to_string(home.join(format!("built-{agent}"))).unwrap();
        assert!(built.contains("\nENV FAKE_HARNESS_SLEEP "), "{built}");
        let count = runs
            .iter()
            .filter(|line| line.starts_with(&format!("{agent} ")))
            .count();
        assert_eq!(count, 1 + 15, "{runs:?}");
    }
    for line in &runs {
        let fields: Vec<&str> = line.split(' ').collect();
        assert_eq!(fields[3], "timeout", "{line}");
        for pid in &fields[1..3] {
            assert!(!common::running(pid), "{pid} outlived the bench: {line}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_base_with_no_run_command_has_no_idle_comparison() {
    let repo = idle_repo("idle-none", NO_BOOT);
    repo.plant(IDLES);
    let output = repo.bench();
    assert_passes(&output);
    let out = stdout(&output);
    assert!(out.contains("no-comparison idle_mib candidate "), "{out}");
    assert!(repo.record().contains("idle_mib = "));
}

#[cfg(target_os = "linux")]
#[test]
fn an_idle_run_that_fails_before_it_reports_is_a_problem() {
    let broken = IDLES.replace(
        "let mut held =",
        "eprintln!(\"ap: no kvm\");\n            return ExitCode::from(125);\n            #[allow(unreachable_code)]\n            let mut held =",
    );
    let repo = idle_repo("idle-broken", &broken);
    repo.plant(IDLES);
    assert_problem(&repo.bench(), "no kvm");
}

#[cfg(target_os = "linux")]
#[test]
fn an_idle_run_that_prints_nothing_is_a_problem() {
    let silent = IDLES
        .replace("println!(\"{{\\\"arguments\\\":[]}}\");", "")
        .replace("from_secs(300)", "from_secs(0)");
    assert_ne!(silent, IDLES);
    let repo = idle_repo("idle-silent", IDLES);
    repo.plant(&silent);
    assert_problem(&repo.bench(), "printed nothing");
}

#[cfg(target_os = "linux")]
#[test]
fn a_planted_sleep_fails() {
    let repo = Repo::new("sleep", &tight(BUDGETS));
    repo.set_gh("echo '[]'\n");
    repo.plant(&slow(FAST, "// before"));
    let output = repo.bench();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(out.contains("fail version_ms "), "{out}");
    assert!(out.ends_with("bench: fail\n"), "{out}");
    assert!(
        stderr(&output).contains("Budget reason:"),
        "{}",
        stderr(&output)
    );
    assert!(!repo.result_exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_regression_with_a_reason_passes() {
    let repo = Repo::new("reason", SIZE_BUDGETS);
    repo.plant(LARGE);
    repo.set_pr_body("Some text\nBudget reason: the new check is worth it\nMore text");
    let output = repo.bench();
    assert_passes(&output);
    assert!(
        stdout(&output).contains("over binary_bytes "),
        "{}",
        stdout(&output)
    );
    let text = repo.record();
    assert!(
        text.contains("reason = \"the new check is worth it\"\n"),
        "{text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_empty_reason_does_not_count() {
    let repo = Repo::new("empty-reason", SIZE_BUDGETS);
    repo.plant(LARGE);
    repo.set_pr_body("Budget reason:   \n");
    assert_eq!(repo.bench().status.code(), Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn a_regression_with_no_open_pr_fails() {
    let repo = Repo::new("no-pr", SIZE_BUDGETS);
    repo.plant(LARGE);
    repo.set_gh("echo '[]'\n");
    assert_eq!(repo.bench().status.code(), Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn a_budget_with_no_band_can_not_fail() {
    let repo = Repo::new("no-band", &no_band(SIZE_BUDGETS));
    repo.plant(LARGE);
    let output = repo.bench();
    assert_passes(&output);
    assert!(
        stdout(&output).contains("recorded binary_bytes "),
        "{}",
        stdout(&output)
    );
}

/// Git gives an exported file its commit's date, so a base committed before
/// an earlier build looks unchanged to Cargo. Only the new commit's `ap` counts
/// its runs, so a base left from the earlier build would miss its half of them.
#[cfg(target_os = "linux")]
#[test]
fn a_new_base_older_than_the_last_build_is_built() {
    let repo = Repo::with("old-base", &no_band(BOOT_BUDGETS), BOOTS, &[]);
    assert_passes(&repo.bench());
    repo.write("crates/ap/src/main.rs", COUNTS_RUNS);
    repo.git(&["add", "-A"]);
    let output = repo
        .command("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "old",
        ])
        .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    assert_passes(&repo.bench());
    let runs = fs::read_to_string(repo.root.join("target/bench/home/runs")).unwrap();
    assert_eq!(runs.lines().count(), 2 * (1 + 15));
}

#[cfg(target_os = "linux")]
#[test]
fn the_base_does_not_build_with_the_candidates_cargo_config() {
    let ap = LARGE.replace("    std", "    #[cfg(candidate_only)]\n    std");
    let repo = Repo::with("config", SIZE_BUDGETS, &ap, &[]);
    repo.set_gh("echo '[]'\n");
    repo.write(
        ".cargo/config.toml",
        "[build]\nrustflags = [\"--cfg\", \"candidate_only\"]\n",
    );
    repo.commit();
    let output = repo.bench();
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("fail binary_bytes "),
        "{}",
        stdout(&output)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_temp_directory_inside_the_checkout_is_a_problem() {
    let repo = Repo::new("tmpdir", BUDGETS);
    let temp = repo.root.join("target/tmp");
    fs::create_dir_all(&temp).unwrap();
    let output = repo
        .command(env!("CARGO_BIN_EXE_xtask"))
        .arg("bench")
        .env("TMPDIR", &temp)
        .output()
        .unwrap();
    assert_problem(&output, "TMPDIR");
}

#[cfg(target_os = "linux")]
#[test]
fn a_commit_made_during_the_bench_gets_no_result() {
    let repo = Repo::new("moved", BUDGETS);
    let real = common::toolchain().join("cargo").display().to_string();
    common::write_tool(
        &repo.bin.join("cargo"),
        &format!(
            "#!/bin/sh\n'{}' \"$@\"\ncode=$?\nif [ \"$1\" = build ]; then\n  git -C '{}' -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m moved\nfi\nexit $code\n",
            real.trim(),
            repo.root.display()
        ),
    );
    assert_passes(&repo.bench());
    assert!(!repo.result_exists());
}

#[test]
fn no_origin_main_is_a_problem() {
    let repo = Repo::new("no-base", BUDGETS);
    repo.git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    assert_problem(&repo.bench(), "origin/main");
}

#[test]
fn a_missing_budget_file_is_a_problem() {
    let repo = Repo::new("no-file", BUDGETS);
    fs::remove_file(repo.root.join("harness/budgets.toml")).unwrap();
    assert_problem(&repo.bench(), "harness/budgets.toml");
}

#[test]
fn a_bad_budget_file_is_a_problem() {
    let repo = Repo::new("bad-file", BUDGETS);
    for text in [
        "[[budget]]\nname = \"no key\"\n",
        "[[budget]]\nkey = \"version_ms\"\n",
        "[[budget]]\nkey = \"version_msx\"\nname = \"mistyped key\"\n",
        "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nband_pct = \"20\"\n",
        "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nband_abs = true\n",
        "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\ntarget = \"1\"\n",
        "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nband_pct = -1.0\n",
        "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\nbandpct = 20.0\n",
        "[[budget]]\nkey = \"version_ms\"\nname = \"v\"\n\n[[budget]]\nkey = \"version_ms\"\nname = \"v\"\n",
        "[[other]]\n",
        "[[budget]]\nkey = \"os_bytes\"\nname = \"o\"\ntarget = 1.0\n",
        "[[budget]]\nkey = \"kernel_bytes\"\nname = \"k\"\nband_pct = 5.0\n",
        "[[budget]]\nkey = \"os_bytes\"\nname = \"o\"\nband_abs = 5.0\n",
    ] {
        repo.write("harness/budgets.toml", text);
        assert_problem(&repo.bench(), "harness/budgets.toml");
    }
}

#[test]
fn a_base_that_does_not_build_is_a_problem() {
    let repo = Repo::with("broken-base", BUDGETS, "fn main( {\n", &[]);
    repo.plant(FAST);
    assert_problem(&repo.bench(), "base");
}

#[test]
fn a_candidate_that_does_not_build_is_a_problem() {
    let repo = Repo::new("broken-candidate", BUDGETS);
    repo.plant("fn main( {\n");
    assert_problem(&repo.bench(), "candidate");
}

#[cfg(target_os = "linux")]
#[test]
fn a_build_that_exits_with_a_failure_is_a_problem() {
    let repo = Repo::new("exits", BUDGETS);
    repo.plant("fn main() {\n    std::process::exit(3);\n}\n");
    assert_problem(&repo.bench(), "--version");
}

#[cfg(target_os = "linux")]
#[test]
fn the_bench_can_not_run_under_xtask_run() {
    let repo = Repo::new("nested", BUDGETS);
    let output = repo.xtask(&["run", env!("CARGO_BIN_EXE_xtask"), "bench"]);
    assert_ne!(output.status.code(), Some(0), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("under `cargo xtask run`"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn bench_takes_no_arguments() {
    let repo = Repo::new("args", BUDGETS);
    assert_problem(&repo.xtask(&["bench", "extra"]), "takes no arguments");
}

#[cfg(target_os = "linux")]
#[test]
fn record_takes_the_measured_values_and_carries_the_rest() {
    let previous = record_text("idle_mib = 141.2\nversion_ms = 99999\n");
    let repo = Repo::with(
        "takes",
        BUDGETS,
        FAST,
        &[("harness/ledger/5.toml", previous.as_str())],
    );
    assert_passes(&repo.bench());
    let text = repo.record();
    assert!(text.contains("idle_mib = 141.2\n"), "{text}");
    assert!(text.contains("binary_bytes = "), "{text}");
    assert!(text.contains("version_ms = "), "{text}");
    assert!(!text.contains("version_ms = 99999\n"), "{text}");
    assert!(text.contains("reason = \"\"\n"), "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn record_ignores_a_bench_of_another_commit() {
    let previous = record_text("version_ms = 99999\n");
    let repo = Repo::with(
        "stale",
        BUDGETS,
        FAST,
        &[("harness/ledger/5.toml", previous.as_str())],
    );
    assert_passes(&repo.bench());
    repo.commit();
    let text = repo.record();
    assert!(text.contains("version_ms = 99999\n"), "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_bench_of_a_dirty_tree_leaves_nothing_to_record() {
    let repo = Repo::new("dirty", BUDGETS);
    assert_passes(&repo.bench());
    assert!(repo.result_exists());
    repo.write("notes.txt", "uncommitted\n");
    assert_passes(&repo.bench());
    assert!(!repo.result_exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_bench_removes_an_earlier_result() {
    let repo = Repo::new("failed", SIZE_BUDGETS);
    assert_passes(&repo.bench());
    assert!(repo.result_exists());
    repo.set_gh("echo '[]'\n");
    repo.plant(LARGE);
    assert_eq!(repo.bench().status.code(), Some(1));
    assert!(!repo.result_exists());
}

#[test]
fn score_counts_the_budgets_met() {
    for (name, value, met) in [("met", "100", 1), ("missed", "200", 0), ("equal", "150", 0)] {
        let previous = record_text(&format!("idle_mib = {value}\n"));
        let repo = Repo::with(
            &format!("score-{name}"),
            SCORED,
            FAST,
            &[("harness/ledger/5.toml", previous.as_str())],
        );
        let output = repo.xtask(&["score"]);
        assert_eq!(
            stdout(&output),
            format!("spec 0 of 1\njourney 0 of 1\nbudgets {met} of 1\n")
        );
        let output = repo.xtask(&["score", "--json"]);
        assert_eq!(
            stdout(&output),
            format!(
                "{{\"spec\":{{\"proven\":0,\"promises\":1}},\"journey\":{{\"passing\":0,\"steps\":1}},\"budgets\":{{\"met\":{met},\"targets\":1}}}}\n"
            )
        );
    }
}

#[test]
fn score_counts_a_budget_with_no_value_as_missed() {
    let previous = record_text("");
    let repo = Repo::with(
        "score-unmeasured",
        SCORED,
        FAST,
        &[("harness/ledger/5.toml", previous.as_str())],
    );
    assert!(stdout(&repo.xtask(&["score"])).ends_with("budgets 0 of 1\n"));
}

/// The pinned guest files of `GUEST_PINS`, with the digests their pins name.
const OS_LAYER: &str = "os layer\n";
const OS_DIGEST: &str = "52fa17fddf7b0788e0a3957c215082dbf77a8719ac2d6b6811f56cec1e91f268";
const KERNEL: &str = "kernel\n";
const KERNEL_DIGEST: &str = "a0c936696eb7d5ee3192bf53b9d281cecbb40ca9db520de72cb95817ad92ac72";
const GUEST_PINS: &[(&str, &str)] = &[
    (
        "guest/os/pin.toml",
        "url = \"https://example.com/os\"\nsha256 = \"52fa17fddf7b0788e0a3957c215082dbf77a8719ac2d6b6811f56cec1e91f268\"\n",
    ),
    (
        "guest/kernel/pin.toml",
        "url = \"https://example.com/vmlinux\"\nsha256 = \"a0c936696eb7d5ee3192bf53b9d281cecbb40ca9db520de72cb95817ad92ac72\"\n",
    ),
];

/// `ap`, which first adds a line to `HOME`'s `guest` file with how many of
/// the pinned guest files its store holds.
fn counting_guest_files(ap: &str) -> String {
    let count = format!(
        "    if let Ok(home) = std::env::var(\"HOME\") {{\n        let store = std::path::Path::new(&home).join(\".local/share/ap\");\n        let held = [\"zstd-layers/{OS_DIGEST}\", \"plain-layers/{OS_DIGEST}\", \"layers/{KERNEL_DIGEST}\"].iter().filter(|path| store.join(path).is_file()).count();\n        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(format!(\"{{home}}/guest\")).unwrap();\n        std::io::Write::write_all(&mut file, format!(\"{{held}}\\n\").as_bytes()).unwrap();\n    }}\n"
    );
    ap.replacen("{\n", &format!("{{\n{count}"), 1)
}

/// A stage that runs `ap` with a store: its budget, its `ap`, whether it
/// needs the fake harness, and the `HOME` of each store it uses.
struct Stage {
    name: &'static str,
    budgets: &'static str,
    ap: &'static str,
    harness: bool,
    homes: &'static [&'static str],
}

const STAGES: &[Stage] = &[
    Stage {
        name: "boot",
        budgets: BOOT_BUDGETS,
        ap: BOOTS,
        harness: false,
        homes: &["target/bench/home"],
    },
    Stage {
        name: "build",
        budgets: BUILD_BUDGETS,
        ap: BUILDS,
        harness: false,
        homes: &[
            "target/bench/noop/home/base",
            "target/bench/noop/home/candidate",
        ],
    },
    Stage {
        name: "run",
        budgets: RUN_BUDGETS,
        ap: RUNS,
        harness: true,
        homes: &["target/bench/run/home"],
    },
    Stage {
        name: "idle",
        budgets: IDLE_BUDGETS,
        ap: IDLES,
        harness: true,
        homes: &["target/bench/idle/home"],
    },
];

/// Benches each stage with the guest files pinned, after `copies` puts what
/// it likes in the tree, and returns, for each store, how many of the pinned
/// guest files it held at each command, and the store's root.
fn guest_files_held(name: &str, copies: impl Fn(&Repo)) -> Vec<(String, Vec<String>, PathBuf)> {
    let mut held = Vec::new();
    for stage in STAGES {
        let with = if stage.harness {
            harness_repo
        } else {
            Repo::with
        };
        let repo = with(
            &format!("guest-{name}-{}", stage.name),
            stage.budgets,
            &counting_guest_files(stage.ap),
            GUEST_PINS,
        );
        copies(&repo);
        assert_passes(&repo.bench());
        for home in stage.homes {
            let home = repo.root.join(home);
            let counts = fs::read_to_string(home.join("guest")).unwrap();
            let counts = counts.lines().map(str::to_string).collect();
            held.push((
                format!("{} {}", stage.name, home.display()),
                counts,
                home.join(".local/share/ap"),
            ));
        }
    }
    held
}

/// Puts the tree's copies of the guest files where the T1 tests leave them,
/// with this content for the OS layer.
fn copies_with_os(repo: &Repo, os: &str) {
    let seed = format!("target/guest/os-{OS_DIGEST}");
    repo.write(
        &format!("{seed}/zstd-layers/{OS_DIGEST}"),
        "a frame of the os layer\n",
    );
    repo.write(&format!("{seed}/plain-layers/{OS_DIGEST}"), os);
    repo.write("target/guest/vmlinux", KERNEL);
}

/// The bench puts the guest files that the tree holds into each store before
/// its first command, so no command downloads one.
#[cfg(target_os = "linux")]
#[test]
fn every_store_holds_the_tree_s_guest_files_before_its_first_command() {
    for (store, counts, root) in guest_files_held("copied", |repo| copies_with_os(repo, OS_LAYER)) {
        assert!(!counts.is_empty(), "{store}");
        assert!(
            counts.iter().all(|count| count == "3"),
            "{store}: {counts:?}"
        );
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(
            read(&format!("plain-layers/{OS_DIGEST}")),
            OS_LAYER,
            "{store}"
        );
        assert_eq!(
            read(&format!("zstd-layers/{OS_DIGEST}")),
            "a frame of the os layer\n",
            "{store}"
        );
        assert_eq!(read(&format!("layers/{KERNEL_DIGEST}")), KERNEL, "{store}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_copy_whose_digest_isn_t_the_pin_s_isn_t_used() {
    let wrong = |repo: &Repo| copies_with_os(repo, "not the os layer\n");
    for (store, counts, root) in guest_files_held("wrong", wrong) {
        assert!(!counts.is_empty(), "{store}");
        // Only the kernel's copy matches its pin.
        assert!(
            counts.iter().all(|count| count == "1"),
            "{store}: {counts:?}"
        );
        assert!(
            root.join(format!("layers/{KERNEL_DIGEST}")).is_file(),
            "{store}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_tree_with_no_copies_benches_with_empty_stores() {
    for (store, counts, _) in guest_files_held("none", |_| {}) {
        assert!(!counts.is_empty(), "{store}");
        assert!(
            counts.iter().all(|count| count == "0"),
            "{store}: {counts:?}"
        );
    }
}
