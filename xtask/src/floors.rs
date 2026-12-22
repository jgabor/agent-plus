//! The floors that Cargo's own view of the tree can check: no C anywhere in the tree, and
//! no build script that hasn't been audited.

use crate::Problem;
use crate::json::{self, Json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

/// The hosts this floor covers, including Linux arm64 ahead of its release,
/// the static build the journey and the bench run, and the one that a Mac's
/// guest runs. Each one resolves a different dependency graph.
const TARGETS: [&str; 5] = [
    "x86_64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-gnu",
    "aarch64-unknown-linux-musl",
    "aarch64-apple-darwin",
];

const C_BUILDERS: [&str; 4] = ["cc", "cmake", "bindgen", "pkg-config"];

/// Matched whatever their case, so `x.CPP` is C++ too.
const FOREIGN_EXTENSIONS: &[&str] = &[
    "c", "h", "cc", "cp", "cpp", "cxx", "c++", "hh", "hpp", "hxx", "h++", "m", "mm", "s", "sx",
    "asm", "obj", "dylib", "lib", "dll",
];

/// Matched only in lower case, as toolchains write them, like a shared
/// library's versioned `.so.` name. In upper case, they name data, such as
/// simple-dns's `A.sample.A`.
const LOWER_CASE_EXTENSIONS: [&str; 3] = ["a", "o", "so"];

const AUDIT_FILE: &str = "harness/build-scripts.txt";

/// The crate that ships outside `ap`, and the one exception that may link C.
const COMPOSITOR: &str = "compositor";

/// The workspace crate that holds fuzz targets and their oracle crates, built
/// outside `ap` with `cargo build --release --locked --package fuzz`.
const FUZZ: &str = "fuzz";

/// The packages that only the compositor may reach, as HARNESS.md's C floor
/// names them. Reached only through it, `cc` and `pkg-config` may be built,
/// and the packages in `COMPOSITOR_C_FILES` may hold C or C++ files, which
/// the features it uses never compile or run. `xkbcommon` links libxkbcommon.
const COMPOSITOR_ONLY: [&str; 5] = [
    "smithay",
    "xkbcommon",
    "wayland-backend",
    "cc",
    "pkg-config",
];

/// The packages of `COMPOSITOR_ONLY` whose C files the floor allows, and the
/// extensions of those files. `cc` also holds a C++ source, which it runs
/// through the compiler only for a build that asks for C++.
const COMPOSITOR_C_FILES: [(&str, &[&str]); 3] = [
    ("smithay", &["c"]),
    ("wayland-backend", &["c"]),
    ("cc", &["c", "cpp"]),
];

/// The packages that make a program link C, which `ap`, a static binary,
/// can't.
const NOT_IN_AP: [&str; 2] = ["smithay", "xkbcommon"];

/// The packages that only dev-dependencies or `crates/fuzz` may reach, and the
/// assembly extensions they may hold, as HARNESS.md's C floor names them.
/// `nanocodec-dsp` includes its `.s` and `.S` files with `global_asm!`, so
/// rustc's integrated assembler compiles them with no C toolchain.
const ORACLE_ASM_FILES: [(&str, &[&str]); 1] = [("nanocodec-dsp", &["s", "S"])];

/// Set when Cargo runs this program in place of rustc, to the host it stands
/// in for.
const HOST_VAR: &str = "XTASK_FLOOR_HOST";

/// The rustc this program runs when it stands in for one.
const RUSTC_VAR: &str = "XTASK_FLOOR_RUSTC";

/// Returns one message for each broken rule. An empty list means the floors
/// hold.
pub fn check(root: &Path) -> Result<Vec<String>, Problem> {
    let audited = read_audit_list(root)?;
    let metadata = TARGETS
        .iter()
        .map(|target| read_metadata(root, Some(target)))
        .collect::<Result<Vec<_>, _>>()?;
    let unexpected = |e: String| Problem(format!("unexpected `cargo metadata` output: {e}"));
    let mut known = HashSet::new();
    for package in list(&read_metadata(root, None)?, "packages").map_err(unexpected)? {
        known.insert(package_key(package).map_err(unexpected)?);
    }
    let mut host_side = HashSet::new();
    for host in TARGETS {
        host_side.extend(packages_cargo_builds(root, &TARGETS, Some(host))?);
    }
    check_known(&host_side, &known)?;
    let mut findings = BTreeSet::new();
    for (target, metadata) in TARGETS.iter().zip(&metadata) {
        let target_side = packages_cargo_builds(root, &[target], None)?;
        check_known(&target_side, &known)?;
        let built = Built {
            target_side: &target_side,
            host_side: &host_side,
        };
        inspect(metadata, &audited, built, &mut findings).map_err(unexpected)?;
    }
    Ok(findings.into_iter().collect())
}

/// What Cargo builds. `resolve.nodes` also lists packages reachable only
/// through a weak feature, like `dep?/x`, and nothing builds those.
///
/// `cargo tree --target <triple>` settles features for that platform, but it
/// matches build scripts, proc macros, and their dependencies against this
/// machine instead of the target. So the host side runs `cargo tree` once for
/// each host, with this program standing in for rustc and telling Cargo it
/// runs on that host. It joins what every host builds, for every target, so
/// it can only reject too much.
#[derive(Clone, Copy)]
struct Built<'a> {
    target_side: &'a HashSet<String>,
    host_side: &'a HashSet<String>,
}

/// A line no package matches means Cargo's format moved, and a package that
/// fails to match would escape the floor.
pub fn check_known(built: &HashSet<String>, known: &HashSet<String>) -> Result<(), Problem> {
    match built.iter().find(|key| !known.contains(*key)) {
        Some(key) => Err(Problem(format!(
            "`cargo tree` names a package `cargo metadata` doesn't: `{key}`"
        ))),
        None => Ok(()),
    }
}

pub fn read_metadata(root: &Path, target: Option<&str>) -> Result<Json, Problem> {
    let mut command = Command::new("cargo");
    command.args([
        "metadata",
        "--format-version",
        "1",
        "--locked",
        "--all-features",
    ]);
    if let Some(target) = target {
        command.args(["--filter-platform", target]);
    }
    let output = command
        .current_dir(root)
        .output()
        .map_err(|e| Problem(format!("couldn't run `cargo metadata`: {e}")))?;
    if !output.status.success() {
        return Err(Problem(format!(
            "`cargo metadata` failed for {}: {}",
            target.unwrap_or("all platforms"),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    json::parse(&String::from_utf8_lossy(&output.stdout))
        .map_err(|e| Problem(format!("couldn't read `cargo metadata` output: {e}")))
}

/// Returns the key of every package Cargo builds for `targets`, on `host` if
/// one is given, or else on this machine.
fn packages_cargo_builds(
    root: &Path,
    targets: &[&str],
    host: Option<&str>,
) -> Result<HashSet<String>, Problem> {
    let mut command = Command::new("cargo");
    command.args([
        "tree",
        "--locked",
        "--workspace",
        "--all-features",
        "--edges",
        "normal,build,dev",
        "--prefix",
        "none",
        "--format",
        "{p}",
    ]);
    for target in targets {
        command.args(["--target", target]);
    }
    if let Some(host) = host {
        let this =
            env::current_exe().map_err(|e| Problem(format!("couldn't find this program: {e}")))?;
        let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        command
            .env("RUSTC", this)
            .env(RUSTC_VAR, rustc)
            .env(HOST_VAR, host)
            // Cargo caches what rustc says by its path and arguments, which
            // don't change with the host.
            .env("CARGO_CACHE_RUSTC_INFO", "0")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER");
    }
    let output = command
        .current_dir(root)
        .output()
        .map_err(|e| Problem(format!("couldn't run `cargo tree`: {e}")))?;
    if !output.status.success() {
        return Err(Problem(format!(
            "`cargo tree` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(tree_line_key)
        .collect()
}

/// Runs rustc for Cargo when `packages_cargo_builds` asks this program to
/// stand in for it. Cargo learns the host's name from `rustc -vV`, and its
/// `cfg` values from a `--print` with no `--target`, so this answers both for
/// the host it was given. Returns `None` when it wasn't asked.
pub fn stand_in_for_rustc() -> Option<ExitCode> {
    let host = env::var_os(HOST_VAR)?;
    let rustc = env::var_os(RUSTC_VAR).unwrap_or_else(|| "rustc".into());
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();
    let asks_about_a_target = args
        .iter()
        .any(|arg| arg.to_string_lossy().starts_with("--print"));
    let names_a_target = args
        .iter()
        .any(|arg| arg == "--target" || arg.to_string_lossy().starts_with("--target="));
    if asks_about_a_target && !names_a_target {
        args.extend(["--target".into(), host.clone()]);
    }
    let asks_for_the_version = args.iter().any(|arg| arg == "-vV");
    let output = match Command::new(rustc).args(args).env_remove(HOST_VAR).output() {
        Ok(output) => output,
        Err(e) => {
            eprintln!("error: couldn't run rustc: {e}");
            return Some(ExitCode::from(2));
        }
    };
    let mut stdout = output.stdout;
    if asks_for_the_version {
        let host = format!("host: {}", host.to_string_lossy());
        let text = String::from_utf8_lossy(&stdout)
            .lines()
            .map(|line| {
                if line.starts_with("host: ") {
                    &host
                } else {
                    line
                }
            })
            .fold(String::new(), |text, line| text + line + "\n");
        stdout = text.into_bytes();
    }
    let written = std::io::stdout()
        .write_all(&stdout)
        .and_then(|()| std::io::stderr().write_all(&output.stderr));
    Some(match (written, output.status.code()) {
        (Ok(()), Some(0)) => ExitCode::SUCCESS,
        (Ok(()), Some(code)) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        _ => ExitCode::from(1),
    })
}

/// Turns `name v1.0.0 (proc-macro) (source) (*)` into the key `package_key`
/// makes for the same package.
pub fn tree_line_key(line: &str) -> Result<String, Problem> {
    let unexpected = || Problem(format!("unexpected `cargo tree` line: `{line}`"));
    let line = line.strip_suffix(" (*)").unwrap_or(line);
    let (name, rest) = line.split_once(" v").ok_or_else(unexpected)?;
    let rest = rest.replacen(" (proc-macro)", "", 1);
    let rest = rest.split(" (registry `").next().unwrap_or(&rest);
    if name.is_empty() || rest.is_empty() {
        return Err(unexpected());
    }
    Ok(format!("{name} {rest}"))
}

/// Identifies a package by source as well as name and version, because one
/// tree can hold the same name and version from two sources. It follows how
/// `cargo tree` prints a source. All registries share a key, because `cargo
/// tree` prints a registry's name and metadata its URL. Sharing can only
/// reject too much.
pub fn package_key(package: &Json) -> Result<String, String> {
    let label = format!("{} {}", text(package, "name")?, text(package, "version")?);
    let source = field(package, "source")?.as_str();
    Ok(match source {
        None => {
            let manifest = Path::new(text(package, "manifest_path")?);
            let directory = manifest.parent().ok_or("a manifest has no parent")?;
            format!("{label} ({})", directory.display())
        }
        Some(source) if source.starts_with("registry+") || source.starts_with("sparse+") => label,
        Some(source) => {
            let (base, commit) = source
                .strip_prefix("git+")
                .and_then(|url| url.rsplit_once('#'))
                .ok_or_else(|| format!("unknown source `{source}`"))?;
            format!("{label} ({base}#{})", commit.get(..8).unwrap_or(commit))
        }
    })
}

/// Reads `<name> <version> <reason>` lines into `name version` keys.
fn read_audit_list(root: &Path) -> Result<HashSet<String>, Problem> {
    let path = root.join(AUDIT_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(Problem(format!("couldn't read {AUDIT_FILE}: {e}"))),
    };
    let mut audited = HashSet::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (Some(name), Some(version), Some(_reason)) => {
                audited.insert(format!("{name} {version}"));
            }
            _ => {
                return Err(Problem(format!(
                    "{AUDIT_FILE}:{}: expected `<name> <version> <reason>`, got `{line}`",
                    index + 1
                )));
            }
        }
    }
    Ok(audited)
}

fn field<'a>(value: &'a Json, key: &str) -> Result<&'a Json, String> {
    value.get(key).ok_or_else(|| format!("missing `{key}`"))
}

pub fn text<'a>(value: &'a Json, key: &str) -> Result<&'a str, String> {
    field(value, key)?
        .as_str()
        .ok_or_else(|| format!("`{key}` isn't a string"))
}

pub fn list<'a>(value: &'a Json, key: &str) -> Result<&'a [Json], String> {
    field(value, key)?
        .as_arr()
        .ok_or_else(|| format!("`{key}` isn't a list"))
}

fn inspect(
    metadata: &Json,
    audited: &HashSet<String>,
    built: Built<'_>,
    findings: &mut BTreeSet<String>,
) -> Result<(), String> {
    let mut packages = HashMap::new();
    for package in list(metadata, "packages")? {
        packages.insert(text(package, "id")?, package);
    }
    let mut members = HashSet::new();
    for member in list(metadata, "workspace_members")? {
        members.insert(member.as_str().ok_or("a member isn't a string")?);
    }
    let mut edges: HashMap<&str, Vec<(&str, DepKind)>> = HashMap::new();
    for node in list(field(metadata, "resolve")?, "nodes")? {
        let mut deps = Vec::new();
        for dep in list(node, "deps")? {
            let pkg = text(dep, "pkg")?;
            let kinds = list(dep, "dep_kinds")?;
            if kinds.is_empty() {
                return Err(format!("`{pkg}` has no `dep_kinds`"));
            }
            for kind in kinds {
                let dep_kind = match field(kind, "kind")? {
                    Json::Null => DepKind::Normal,
                    Json::Str(s) if s == "build" => DepKind::Build,
                    Json::Str(s) if s == "dev" => DepKind::Dev,
                    Json::Str(s) => return Err(format!("unknown dep kind `{s}`")),
                    _ => return Err("`kind` isn't a string or null".to_string()),
                };
                deps.push((pkg, dep_kind));
            }
        }
        edges.insert(text(node, "id")?, deps);
    }

    let mut seen = HashSet::new();
    let mut reached: HashMap<&str, Reach> = HashMap::new();
    let start = Walk {
        at_root: true,
        on_host: false,
        in_compositor: false,
        in_ap: false,
        in_dev_or_fuzz: false,
    };
    let mut stack: Vec<(&str, Walk)> = members.iter().map(|id| (*id, start)).collect();
    while let Some((id, mut walk)) = stack.pop() {
        if !seen.insert((id, walk)) {
            continue;
        }
        let package = packages
            .get(id)
            .ok_or_else(|| format!("no package for `{id}`"))?;
        walk.on_host = walk.on_host || has_target_kind(package, "proc-macro")?;
        let mut is_fuzz_root = false;
        if members.contains(id) {
            let name = text(package, "name")?;
            walk.in_compositor = walk.in_compositor || name == COMPOSITOR;
            walk.in_ap = walk.in_ap || name == "ap";
            is_fuzz_root = walk.at_root && name == FUZZ;
        }
        let side = if walk.on_host {
            built.host_side
        } else {
            built.target_side
        };
        if !side.contains(&package_key(package)?) {
            continue;
        }
        let reach = reached.entry(id).or_default();
        reach.outside_compositor = reach.outside_compositor || !walk.in_compositor;
        reach.in_ap = reach.in_ap || walk.in_ap;
        reach.outside_dev_or_fuzz = reach.outside_dev_or_fuzz || !walk.in_dev_or_fuzz;
        if let Some(deps) = edges.get(id) {
            for &(dep, kind) in deps {
                // Cargo builds dev-dependencies only for the workspace member
                // being tested, never transitively through another crate.
                if kind == DepKind::Dev && !walk.at_root {
                    continue;
                }
                let next = Walk {
                    at_root: false,
                    on_host: walk.on_host || kind == DepKind::Build,
                    in_dev_or_fuzz: walk.in_dev_or_fuzz
                        || kind == DepKind::Dev
                        || (is_fuzz_root && kind == DepKind::Normal),
                    ..walk
                };
                stack.push((dep, next));
            }
        }
    }
    for (id, reach) in reached {
        let package = packages
            .get(id)
            .ok_or_else(|| format!("no package for `{id}`"))?;
        inspect_package(package, members.contains(id), reach, audited, findings)?;
    }
    Ok(())
}

/// The kind of a dependency edge in `cargo metadata`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DepKind {
    Normal,
    Build,
    Dev,
}

/// Where a walk from a workspace member has come through.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Walk {
    at_root: bool,
    on_host: bool,
    in_compositor: bool,
    in_ap: bool,
    in_dev_or_fuzz: bool,
}

/// How the walks reached a package.
#[derive(Clone, Copy, Default)]
struct Reach {
    /// Some path to it doesn't come through the compositor.
    outside_compositor: bool,
    /// Some path to it comes through `ap`.
    in_ap: bool,
    /// Some path to it doesn't start with a dev-dependency or a normal
    /// dependency of `crates/fuzz`.
    outside_dev_or_fuzz: bool,
}

fn has_target_kind(package: &Json, wanted: &str) -> Result<bool, String> {
    for target in list(package, "targets")? {
        for kind in list(target, "kind")? {
            if kind.as_str() == Some(wanted) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn inspect_package(
    package: &Json,
    is_ours: bool,
    reach: Reach,
    audited: &HashSet<String>,
    findings: &mut BTreeSet<String>,
) -> Result<(), String> {
    let name = text(package, "name")?;
    let version = text(package, "version")?;
    let label = format!("{name} {version}");
    let compositor_only = COMPOSITOR_ONLY.contains(&name);
    let excepted = compositor_only && !reach.outside_compositor;
    let oracle_asm = ORACLE_ASM_FILES
        .iter()
        .find(|(package, _)| *package == name)
        .map(|(_, extensions)| *extensions);

    if reach.in_ap && NOT_IN_AP.contains(&name) {
        findings.insert(format!(
            "{label}: is in ap's tree, and links C, which a static binary can't. Only crates/{COMPOSITOR} may depend on it"
        ));
    } else if compositor_only && reach.outside_compositor {
        findings.insert(format!(
            "{label}: only crates/{COMPOSITOR} may depend on it. Remove what else does"
        ));
    }
    if oracle_asm.is_some() && reach.outside_dev_or_fuzz {
        findings.insert(format!(
            "{label}: only dev-dependencies or crates/{FUZZ} may depend on it. Remove what else does"
        ));
    }
    if C_BUILDERS.contains(&name) && !excepted {
        findings.insert(format!(
            "{label}: builds C or binds to it. Remove what depends on it"
        ));
    }
    if package.get("links").and_then(Json::as_str).is_some() {
        findings.insert(format!(
            "{label}: has a `links` key, so it links native code. Remove it"
        ));
    }

    let has_build_script = has_target_kind(package, "custom-build")?;
    if has_build_script && is_ours {
        findings.insert(format!(
            "{label}: our own crates can't have a build script. Remove it"
        ));
    } else if has_build_script && !audited.contains(&label) {
        findings.insert(format!(
            "{label}: has a build script nobody has audited. Read it, then add `{label} <reason>` to {AUDIT_FILE}"
        ));
    }

    let manifest = Path::new(text(package, "manifest_path")?);
    let directory = manifest.parent().ok_or("a manifest has no parent")?;
    let allowed = oracle_asm
        .filter(|_| !reach.outside_dev_or_fuzz)
        .or_else(|| {
            COMPOSITOR_C_FILES
                .iter()
                .find(|(package, _)| excepted && *package == name)
                .map(|(_, extensions)| *extensions)
        })
        .unwrap_or(&[]);
    let mut visited = HashSet::new();
    find_foreign_files(directory, true, &label, allowed, findings, &mut visited)
        .map_err(|e| e.to_string())
}

/// Whether a file is C, assembly, or a prebuilt library, unless its extension
/// is `allowed` in the case given there. A shared library's versioned name is
/// never allowed.
fn is_foreign(name: &str, allowed: &[&str]) -> bool {
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    let foreign = extension.is_some_and(|e| {
        LOWER_CASE_EXTENSIONS.contains(&e)
            || FOREIGN_EXTENSIONS
                .iter()
                .any(|foreign| foreign.eq_ignore_ascii_case(e))
    });
    name.contains(".so.") || foreign && !extension.is_some_and(|e| allowed.contains(&e))
}

/// Follows symbolic links, so a linked file or directory can't hide native
/// code. Only the top of a package can hold Cargo's output or a git directory.
fn find_foreign_files(
    directory: &Path,
    is_top: bool,
    label: &str,
    allowed: &[&str],
    findings: &mut BTreeSet<String>,
    visited: &mut HashSet<PathBuf>,
) -> std::io::Result<()> {
    if !visited.insert(fs::canonicalize(directory)?) {
        return Ok(());
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let Ok(kind) = fs::metadata(&path) else {
            continue; // A broken link has no content to inspect.
        };
        if kind.is_dir() {
            if !(is_top && (name == "target" || name == ".git")) {
                find_foreign_files(&path, false, label, allowed, findings, visited)?;
            }
        } else if kind.is_file() && name.to_str().is_some_and(|n| is_foreign(n, allowed)) {
            findings.insert(format!(
                "{label}: contains {}, which is C, assembly, or a prebuilt library",
                path.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_of(source: &str) -> String {
        let package = format!(
            r#"{{"name":"cc","version":"1.0.0","manifest_path":"/x/Cargo.toml","source":{source}}}"#
        );
        package_key(&json::parse(&package).unwrap()).unwrap()
    }

    #[test]
    fn a_tree_line_and_its_package_share_a_key() {
        for (line, source) in [
            (
                "cc v1.0.0",
                r#""registry+https://github.com/rust-lang/crates.io-index""#,
            ),
            (
                "cc v1.0.0 (registry `alt`)",
                r#""registry+https://alt.example/index""#,
            ),
            (
                "cc v1.0.0 (registry `alt`)",
                r#""sparse+https://alt.example/index/""#,
            ),
            (
                "cc v1.0.0 (proc-macro) (registry `alt`) (*)",
                r#""sparse+https://alt.example/""#,
            ),
            (
                "cc v1.0.0 (file:///g?branch=m#0123abcd)",
                r#""git+file:///g?branch=m#0123abcdef""#,
            ),
            ("cc v1.0.0 (/x)", "null"),
        ] {
            assert_eq!(tree_line_key(line).ok(), Some(key_of(source)), "{line}");
        }
    }

    /// A dependency edge `(from, to, kind)` for `findings_for`, where `kind` is
    /// `normal`, `build`, or `dev`.
    type Edge<'a> = (&'a str, &'a str, &'a str);

    /// A made-up workspace of `ap`, the compositor, `vmm`, `av1`, and `fuzz`,
    /// with `edges` as `(from, to, kind)`, where kind is `normal`, `build`, or
    /// `dev`. Each package has a directory of its own under the system's
    /// temporary directory, and `files` are paths in those directories, such
    /// as `smithay/probe.c`.
    fn findings_for(name: &str, edges: &[Edge<'_>], files: &[&str]) -> Vec<String> {
        let root = env::temp_dir().join(format!("xtask-floors-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut names: Vec<&str> = vec!["ap", COMPOSITOR, "vmm", "av1", FUZZ];
        for (from, to, _) in edges {
            names.extend([*from, *to]);
        }
        names.sort_unstable();
        names.dedup();
        let members = ["ap", COMPOSITOR, "vmm", "av1", FUZZ];
        let mut packages = Vec::new();
        let mut built = HashSet::new();
        for name in &names {
            let directory = root.join(name);
            fs::create_dir_all(&directory).unwrap();
            let source = if members.contains(name) {
                "null"
            } else {
                r#""registry+https://github.com/rust-lang/crates.io-index""#
            };
            let package = format!(
                r#"{{"id":"{name}","name":"{name}","version":"1.0.0","source":{source},"manifest_path":"{}","targets":[{{"kind":["lib"]}}]}}"#,
                directory.join("Cargo.toml").display()
            );
            built.insert(package_key(&json::parse(&package).unwrap()).unwrap());
            packages.push(package);
        }
        let nodes: Vec<String> = names
            .iter()
            .map(|name| {
                let deps: Vec<String> = edges
                    .iter()
                    .filter(|(from, _, _)| from == name)
                    .map(|(_, to, kind)| {
                        let kind = match *kind {
                            "normal" => "null",
                            "build" => r#""build""#,
                            "dev" => r#""dev""#,
                            other => panic!("unknown dep kind `{other}`"),
                        };
                        format!(r#"{{"pkg":"{to}","dep_kinds":[{{"kind":{kind}}}]}}"#)
                    })
                    .collect();
                format!(r#"{{"id":"{name}","deps":[{}]}}"#, deps.join(","))
            })
            .collect();
        let metadata = format!(
            r#"{{"packages":[{}],"workspace_members":["ap","{COMPOSITOR}","vmm","av1","{FUZZ}"],"resolve":{{"nodes":[{}]}}}}"#,
            packages.join(","),
            nodes.join(",")
        );
        for file in files {
            let path = root.join(file);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, "").unwrap();
        }
        let built = Built {
            target_side: &built,
            host_side: &built,
        };
        let mut findings = BTreeSet::new();
        inspect(
            &json::parse(&metadata).unwrap(),
            &HashSet::new(),
            built,
            &mut findings,
        )
        .unwrap();
        fs::remove_dir_all(&root).unwrap();
        findings.into_iter().collect()
    }

    /// Smithay's tree as the compositor builds it.
    const COMPOSITOR_TREE: [Edge<'static>; 5] = [
        (COMPOSITOR, "smithay", "normal"),
        ("smithay", "xkbcommon", "normal"),
        ("smithay", "wayland-backend", "normal"),
        ("wayland-backend", "cc", "build"),
        ("wayland-backend", "wayland-sys", "normal"),
    ];

    #[test]
    fn the_compositor_may_reach_the_c_that_harness_md_names() {
        let mut tree = COMPOSITOR_TREE.to_vec();
        tree.push(("wayland-sys", "pkg-config", "build"));
        // The foreign files that the pinned crates hold.
        let files = [
            "smithay/test_gbm_bo_get_fd_for_plane.c",
            "wayland-backend/log_shim.c",
            "cc/detect_compiler_family.c",
            "cc/detect_cpp_stdlib.cpp",
        ];
        let findings = findings_for("compositor", &tree, &files);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn the_compositor_may_reach_no_other_c() {
        let mut tree = COMPOSITOR_TREE.to_vec();
        tree.push(("wayland-sys", "cmake", "build"));
        let findings = findings_for(
            "other-c",
            &tree,
            &["wayland-sys/probe.c", "xkbcommon/probe.c"],
        );
        assert!(
            findings
                .iter()
                .any(|f| f.starts_with("cmake 1.0.0: builds C")),
            "{findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.starts_with("wayland-sys 1.0.0: contains")),
            "{findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|f| f.starts_with("xkbcommon 1.0.0: contains")),
            "{findings:?}"
        );
    }

    #[test]
    fn the_compositor_may_reach_no_other_foreign_file() {
        let files = [
            "smithay/probe.S",
            "smithay/probe.cpp",
            "wayland-backend/libshim.a",
            "cc/detect.h",
            "cc/libx.so.c",
        ];
        let findings = findings_for("not-c", &COMPOSITOR_TREE, &files);
        let found: Vec<&str> = findings
            .iter()
            .filter_map(|f| f.split_once(": contains").map(|(label, _)| label))
            .collect();
        assert_eq!(
            found,
            [
                "cc 1.0.0",
                "cc 1.0.0",
                "smithay 1.0.0",
                "smithay 1.0.0",
                "wayland-backend 1.0.0"
            ],
            "{findings:?}"
        );
    }

    #[test]
    fn a_foreign_extension_counts_in_any_case_but_a_o_and_so() {
        let mut tree = COMPOSITOR_TREE.to_vec();
        tree.push(("vmm", "dep", "normal"));
        let found = [
            "dep/x.CPP",
            "dep/x.ASM",
            "dep/X.DLL",
            "dep/libx.so.1",
            // The exception allows an extension only in the case it names.
            "cc/x.CPP",
            "smithay/x.C",
        ];
        // A library's or an object's extension counts only in lower case.
        let not_found = ["dep/A.sample.A", "dep/x.O", "dep/x.SO", "dep/liby.SO.1"];
        let mut files = found.to_vec();
        files.extend(not_found);
        files.push("cc/detect_cpp_stdlib.cpp");
        let findings = findings_for("case", &tree, &files);
        let contains: Vec<&String> = findings
            .iter()
            .filter(|f| f.contains(": contains "))
            .collect();
        assert_eq!(contains.len(), found.len(), "{findings:?}");
        for file in found {
            let end = format!("/{file}, which is C, assembly, or a prebuilt library");
            assert!(
                contains.iter().any(|f| f.ends_with(&end)),
                "{file}: {findings:?}"
            );
        }
    }

    #[test]
    fn ap_holds_neither_smithay_nor_xkbcommon() {
        // Smithay reaches xkbcommon, and the compositor reaches both.
        for (reached, kind, held) in [
            ("smithay", "normal", &NOT_IN_AP[..]),
            ("smithay", "build", &NOT_IN_AP[..]),
            ("xkbcommon", "normal", &["xkbcommon"][..]),
            (COMPOSITOR, "normal", &NOT_IN_AP[..]),
        ] {
            let mut tree = COMPOSITOR_TREE.to_vec();
            tree.push(("ap", reached, kind));
            let findings = findings_for(&format!("ap-{reached}-{kind}"), &tree, &[]);
            let in_ap: Vec<&String> = findings
                .iter()
                .filter(|f| f.contains(": is in ap's tree"))
                .collect();
            assert_eq!(in_ap.len(), held.len(), "{reached}: {findings:?}");
            for name in held {
                let prefix = format!("{name} 1.0.0: is in ap's tree");
                assert!(
                    in_ap.iter().any(|f| f.starts_with(&prefix)),
                    "{reached}: {findings:?}"
                );
            }
        }
    }

    #[test]
    fn only_the_compositor_may_reach_its_exceptions() {
        for name in COMPOSITOR_ONLY {
            let mut tree = COMPOSITOR_TREE.to_vec();
            tree.push(("vmm", name, "normal"));
            let file = format!("{name}/probe.c");
            let findings = findings_for(&format!("vmm-{name}"), &tree, &[&file]);
            assert!(
                findings
                    .iter()
                    .any(|f| f.starts_with(&format!("{name} 1.0.0: only crates/{COMPOSITOR}"))),
                "{name}: {findings:?}"
            );
            // The C files it may hold through the compositor are findings too.
            if COMPOSITOR_C_FILES
                .iter()
                .any(|(package, _)| *package == name)
            {
                let prefix = format!("{name} 1.0.0: contains");
                assert!(
                    findings.iter().any(|f| f.starts_with(&prefix)),
                    "{name}: {findings:?}"
                );
            }
        }
    }

    /// The assembly files that `nanocodec-dsp` includes with `global_asm!`.
    const NANOCODEC_DSP_FILES: [&str; 4] = [
        "nanocodec-dsp/src/av1_film_grain/kernels/high_sve2.S",
        "nanocodec-dsp/src/av1_inverse/dav1d_itx_neon.s",
        "nanocodec-dsp/src/av1_inverse/dav1d_itx_neon_macho.s",
        "nanocodec-dsp/src/sao/sve2_high.S",
    ];

    #[test]
    fn nanocodec_dsp_may_hold_assembly_only_as_a_dev_dependency() {
        let tree = [
            ("av1", "nanocodec", "dev"),
            ("nanocodec", "nanocodec-dsp", "normal"),
        ];
        let findings = findings_for("nanocodec-dev", &tree, &NANOCODEC_DSP_FILES);
        assert!(findings.is_empty(), "{findings:?}");

        // Other crates under dev-dependencies still can't hold assembly files.
        let other = [("av1", "other", "dev")];
        let findings = findings_for("other-dev-asm", &other, &["other/a.s", "other/b.S"]);
        assert_eq!(findings.len(), 2, "{findings:?}");
    }

    #[test]
    fn fuzz_may_reach_nanocodec_dsp_assembly_as_a_normal_dependency() {
        let tree = [
            (FUZZ, "nanocodec", "normal"),
            ("nanocodec", "nanocodec-dsp", "normal"),
        ];
        let findings = findings_for("nanocodec-fuzz", &tree, &NANOCODEC_DSP_FILES);
        assert!(findings.is_empty(), "{findings:?}");

        let direct = [(FUZZ, "nanocodec-dsp", "normal")];
        let findings = findings_for("nanocodec-fuzz-direct", &direct, &NANOCODEC_DSP_FILES);
        assert!(findings.is_empty(), "{findings:?}");

        let combined = [
            (FUZZ, "av1", "normal"),
            (FUZZ, "nanocodec", "normal"),
            ("av1", "nanocodec", "dev"),
            ("nanocodec", "nanocodec-dsp", "normal"),
        ];
        let findings = findings_for("nanocodec-fuzz-and-dev", &combined, &NANOCODEC_DSP_FILES);
        assert!(findings.is_empty(), "{findings:?}");

        // Other crates under fuzz still can't hold assembly files.
        let other = [(FUZZ, "other", "normal")];
        let findings = findings_for("other-fuzz-asm", &other, &["other/a.s", "other/b.S"]);
        assert_eq!(findings.len(), 2, "{findings:?}");
    }

    #[test]
    fn ap_depending_normally_on_av1_keeps_nanocodec_dsp_dev_only() {
        let tree = [
            ("ap", "av1", "normal"),
            ("av1", "nanocodec", "dev"),
            ("nanocodec", "nanocodec-dsp", "normal"),
        ];
        let findings = findings_for("ap-av1-nanocodec", &tree, &NANOCODEC_DSP_FILES);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn nanocodec_dsp_fails_under_normal_or_build_dependencies() {
        let cases: &[(&str, &[Edge<'_>])] = &[
            (
                "av1-normal",
                &[
                    ("av1", "nanocodec", "normal"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
            (
                "av1-build",
                &[
                    ("av1", "nanocodec", "build"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
            (
                "fuzz-build",
                &[
                    (FUZZ, "nanocodec", "build"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
            ("fuzz-direct-build", &[(FUZZ, "nanocodec-dsp", "build")]),
            ("direct-normal", &[("vmm", "nanocodec-dsp", "normal")]),
            ("direct-build", &[("vmm", "nanocodec-dsp", "build")]),
            (
                "mixed-dev-and-normal",
                &[
                    ("av1", "nanocodec", "dev"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                    ("ap", "nanocodec", "normal"),
                ],
            ),
            (
                "mixed-fuzz-and-ap-normal",
                &[
                    (FUZZ, "nanocodec", "normal"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                    ("ap", "nanocodec", "normal"),
                ],
            ),
            (
                "ap-via-av1-normal",
                &[
                    ("ap", "av1", "normal"),
                    ("av1", "nanocodec", "normal"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
            (
                "ap-via-fuzz-normal",
                &[
                    ("ap", FUZZ, "normal"),
                    (FUZZ, "nanocodec", "normal"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
            (
                "fuzz-via-av1-normal",
                &[
                    (FUZZ, "av1", "normal"),
                    ("av1", "nanocodec", "normal"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
            (
                "compositor-normal",
                &[(COMPOSITOR, "nanocodec-dsp", "normal")],
            ),
        ];
        for (name, tree) in cases {
            let findings =
                findings_for(&format!("nanocodec-bad-{name}"), tree, &NANOCODEC_DSP_FILES);
            assert!(
                findings.iter().any(|f| {
                    f.starts_with("nanocodec-dsp 1.0.0: only dev-dependencies or crates/fuzz")
                }),
                "{name}: {findings:?}"
            );
            let contains = findings
                .iter()
                .filter(|f| f.starts_with("nanocodec-dsp 1.0.0: contains "))
                .count();
            assert_eq!(contains, NANOCODEC_DSP_FILES.len(), "{name}: {findings:?}");
        }
        // Even with no foreign files, a normal dependency on `nanocodec-dsp` fails.
        let findings = findings_for(
            "nanocodec-bad-no-files",
            &[("vmm", "nanocodec-dsp", "normal")],
            &[],
        );
        assert_eq!(
            findings,
            [
                "nanocodec-dsp 1.0.0: only dev-dependencies or crates/fuzz may depend on it. Remove what else does"
            ]
        );
    }

    #[test]
    fn nanocodec_dsp_may_hold_no_other_foreign_file() {
        let trees: &[(&str, &[Edge<'_>])] = &[
            (
                "dev",
                &[
                    ("av1", "nanocodec", "dev"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
            (
                "fuzz",
                &[
                    (FUZZ, "nanocodec", "normal"),
                    ("nanocodec", "nanocodec-dsp", "normal"),
                ],
            ),
        ];
        let bad = [
            "nanocodec-dsp/probe.c",
            "nanocodec-dsp/probe.h",
            "nanocodec-dsp/probe.asm",
            "nanocodec-dsp/libdsp.a",
            "nanocodec-dsp/libdsp.so",
            "nanocodec-dsp/libdsp.so.1",
            "nanocodec-dsp/libdsp.so.s",
            "nanocodec-dsp/libdsp.dylib",
        ];
        let mut files = NANOCODEC_DSP_FILES.to_vec();
        files.extend(bad);
        for (name, tree) in trees {
            let findings = findings_for(&format!("nanocodec-other-foreign-{name}"), tree, &files);
            assert_eq!(findings.len(), bad.len(), "{name}: {findings:?}");
            for file in bad {
                let end = format!("/{file}, which is C, assembly, or a prebuilt library");
                assert!(
                    findings.iter().any(|f| f.ends_with(&end)),
                    "{name}/{file}: {findings:?}"
                );
            }
        }
    }
}
