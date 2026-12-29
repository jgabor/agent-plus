//! Where the workspace is, and what is in it.

use crate::Problem;
use crate::json::{self, Json};
use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn no_cargo(error: io::Error) -> Problem {
    Problem(format!(
        "couldn't run `cargo`: {error}. Install Rust, or add cargo to PATH"
    ))
}

pub fn root() -> Result<PathBuf, Problem> {
    let output = Command::new("cargo")
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .output()
        .map_err(no_cargo)?;
    if !output.status.success() {
        return Err(Problem(format!(
            "not inside a Cargo workspace: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let manifest = String::from_utf8_lossy(&output.stdout);
    let manifest = Path::new(manifest.trim());
    let root = manifest
        .parent()
        .ok_or_else(|| Problem(format!("`{}` has no parent", manifest.display())))?;
    Ok(root.to_path_buf())
}

pub struct Package {
    pub name: String,
    pub directory: PathBuf,
    /// A test here is linked against a `fake-*` crate, so it earns no score.
    pub fake: bool,
    /// The workspace's packages that a build of this one compiles, itself
    /// included, in name order. Dev-dependencies aren't.
    pub built_from: Vec<String>,
    /// The workspace's packages that a build of its tests compiles: those it
    /// is built from, and its own dev-dependencies with what they are built
    /// from, in name order.
    pub tested_with: Vec<String>,
    /// What `cargo test` runs of it, in parts that each run alone. Each test
    /// program is one: the unit tests of its library, and of each of its
    /// binaries, examples, and benches that `cargo test` tests, and each of
    /// its integration tests. Its doc tests are the last.
    pub programs: Vec<Part>,
    /// The programs that its tests run in a guest.
    pub guest_programs: Vec<GuestPrograms>,
}

/// The binaries of one of the workspace's packages, which a package's tests run
/// in a guest, as `[workspace.metadata.guest-programs]` names them, such as
/// `guest = { fake-harness = "musl" }` for the tests of `guest`.
#[derive(Clone, Debug, PartialEq)]
pub struct GuestPrograms {
    pub package: String,
    /// The C library that they link: `musl`, for a static program, or `gnu`.
    pub links: String,
}

/// One part of a package's tests.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    /// The options of `cargo test` that select it.
    pub selects: Vec<String>,
    /// The file that its test program is built from, which cargo names it
    /// by, or none for the doc tests.
    pub source: Option<PathBuf>,
    /// Whether it needs a feature, so that `cargo test` can leave it out.
    pub needs_feature: bool,
}

struct Dependency {
    name: String,
    dev: bool,
}

/// The workspace's own packages, in the order Cargo reports them.
pub fn packages(root: &Path) -> Result<Vec<Package>, Problem> {
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()
        .map_err(no_cargo)?;
    if !output.status.success() {
        return Err(Problem(format!(
            "`cargo metadata` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let metadata = json::parse(&String::from_utf8_lossy(&output.stdout))
        .map_err(|e| Problem(format!("couldn't read `cargo metadata` output: {e}")))?;
    let unexpected = || Problem("unexpected `cargo metadata` output".to_string());
    let mut packages = Vec::new();
    let mut dependencies = HashMap::new();
    for package in metadata
        .get("packages")
        .and_then(Json::as_arr)
        .ok_or_else(unexpected)?
    {
        let name = package
            .get("name")
            .and_then(Json::as_str)
            .ok_or_else(unexpected)?;
        let manifest = package
            .get("manifest_path")
            .and_then(Json::as_str)
            .ok_or_else(unexpected)?;
        let directory = Path::new(manifest).parent().ok_or_else(unexpected)?;
        let mut declared = Vec::new();
        for dependency in package
            .get("dependencies")
            .and_then(Json::as_arr)
            .ok_or_else(unexpected)?
        {
            declared.push(Dependency {
                name: dependency
                    .get("name")
                    .and_then(Json::as_str)
                    .ok_or_else(unexpected)?
                    .to_string(),
                dev: dependency.get("kind").and_then(Json::as_str) == Some("dev"),
            });
        }
        dependencies.insert(name.to_string(), declared);
        packages.push(Package {
            name: name.to_string(),
            directory: directory.to_path_buf(),
            fake: false,
            built_from: Vec::new(),
            tested_with: Vec::new(),
            programs: programs(package).ok_or_else(unexpected)?,
            guest_programs: Vec::new(),
        });
    }
    let mut guest_programs = guest_programs(&metadata, |name| dependencies.contains_key(name))
        .map_err(|named| Problem(format!("`workspace.metadata.guest-programs`: {named}")))?;
    let own = |names: BTreeSet<&str>| -> Vec<String> {
        (names.into_iter())
            .filter(|name| dependencies.contains_key(*name))
            .map(str::to_string)
            .collect()
    };
    for package in &mut packages {
        package.guest_programs = guest_programs.remove(&package.name).unwrap_or_default();
        let tested_with = linked(&package.name, &dependencies, true);
        package.fake = tested_with.iter().any(|name| name.starts_with("fake-"));
        package.tested_with = own(tested_with);
        package.built_from = own(linked(&package.name, &dependencies, false));
    }
    Ok(packages)
}

/// The parts of a package's tests, from its targets in `cargo metadata`, as
/// `Package::programs` says.
fn programs(package: &Json) -> Option<Vec<Part>> {
    let mut units = Vec::new();
    let mut tests = Vec::new();
    let mut doc = false;
    for target in package.get("targets")?.as_arr()? {
        let name = target.get("name")?.as_str()?;
        let kinds = target.get("kind")?.as_arr()?;
        let is = |kind: &str| kinds.iter().any(|k| k.as_str() == Some(kind));
        let select = if is("custom-build") {
            continue;
        } else if let Some(kind) = ["bin", "example", "bench", "test"]
            .into_iter()
            .find(|k| is(k))
        {
            kind
        } else {
            doc = target.get("doctest")?.as_bool()?;
            "lib"
        };
        if !target.get("test")?.as_bool()? {
            continue;
        }
        let part = Part {
            selects: match select {
                "lib" => vec!["--lib".to_string()],
                kind => vec![format!("--{kind}"), name.to_string()],
            },
            source: Some(PathBuf::from(target.get("src_path")?.as_str()?)),
            needs_feature: target
                .get("required-features")
                .and_then(Json::as_arr)
                .is_some_and(|features| !features.is_empty()),
        };
        if select == "test" {
            tests.push(part);
        } else {
            units.push(part);
        }
    }
    let mut programs = units;
    programs.extend(tests);
    if doc {
        programs.push(Part {
            selects: vec!["--doc".to_string()],
            source: None,
            needs_feature: false,
        });
    }
    Some(programs)
}

/// The guest programs of each package that has any, from the output of `cargo
/// metadata`, as `GuestPrograms` says, or what is wrong with them. Cargo checks
/// no name there, so each has to be one that `is_ours` takes.
fn guest_programs(
    metadata: &Json,
    is_ours: impl Fn(&str) -> bool,
) -> Result<HashMap<String, Vec<GuestPrograms>>, String> {
    let named = (metadata.get("metadata")).and_then(|own| own.get("guest-programs"));
    let Some(named) = named else {
        return Ok(HashMap::new());
    };
    let table = |json: &Json| match json {
        Json::Obj(fields) => Ok(fields.clone()),
        _ => Err("it has to be a table of tables".to_string()),
    };
    let ours = |name: String| match is_ours(&name) {
        true => Ok(name),
        false => Err(format!("the workspace has no package `{name}`")),
    };
    let mut found = HashMap::new();
    for (tests, programs) in table(named)? {
        let mut run = Vec::new();
        for (package, links) in table(&programs)? {
            let links = (links.as_str())
                .filter(|links| ["musl", "gnu"].contains(links))
                .ok_or_else(|| format!("`{package}` has to be `musl` or `gnu`"))?;
            run.push(GuestPrograms {
                package: ours(package)?,
                links: links.to_string(),
            });
        }
        found.insert(ours(tests)?, run);
    }
    Ok(found)
}

/// The packages linked into a package, itself included. With `own_dev`,
/// its dev-dependencies are too, as in its tests, but never those of the
/// packages it depends on.
fn linked<'a>(
    package: &'a str,
    dependencies: &'a HashMap<String, Vec<Dependency>>,
    own_dev: bool,
) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![(package, own_dev)];
    while let Some((name, include_dev)) = pending.pop() {
        if !seen.insert(name) {
            continue;
        }
        for dependency in dependencies.get(name).into_iter().flatten() {
            if include_dev || !dependency.dev {
                pending.push((&dependency.name, false));
            }
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::{GuestPrograms, guest_programs, programs};
    use crate::json;

    fn target(kind: &str, name: &str, test: bool, doctest: bool) -> String {
        format!(
            "{{\"kind\":[\"{kind}\"],\"name\":\"{name}\",\"test\":{test},\"doctest\":{doctest},\"src_path\":\"/p/{kind}/{name}.rs\"}}"
        )
    }

    /// The options that select each part.
    fn parts(targets: &[String]) -> Vec<Vec<String>> {
        let package = format!("{{\"targets\":[{}]}}", targets.join(","));
        let parts = programs(&json::parse(&package).unwrap()).unwrap();
        parts.into_iter().map(|part| part.selects).collect()
    }

    #[test]
    fn each_test_program_is_a_part_and_the_doc_tests_one_more() {
        let found = parts(&[
            target("lib", "ap", true, true),
            target("bin", "ap", true, false),
            target("bin", "probe", true, false),
            target("test", "build", true, false),
            target("test", "run", true, false),
        ]);
        assert_eq!(
            found,
            [
                vec!["--lib"],
                vec!["--bin", "ap"],
                vec!["--bin", "probe"],
                vec!["--test", "build"],
                vec!["--test", "run"],
                vec!["--doc"],
            ]
        );
    }

    #[test]
    fn what_cargo_test_does_not_run_is_no_part() {
        let found = parts(&[
            target("bin", "xtask", true, false),
            target("bin", "tool", false, false),
            target("lib", "quiet", false, false),
            target("test", "off", false, false),
            target("example", "demo", false, false),
            target("bench", "speed", false, false),
            target("custom-build", "build-script-build", false, false),
        ]);
        assert_eq!(found, [vec!["--bin", "xtask"]]);
    }

    #[test]
    fn the_workspace_names_the_guest_programs_and_what_each_links() {
        let found = |metadata: &str| {
            let metadata = format!("{{\"metadata\":{metadata}}}");
            guest_programs(&json::parse(&metadata).unwrap(), |name| {
                ["ap", "compositor", "t1"].contains(&name)
            })
        };
        assert!(found("null").unwrap().is_empty());
        assert!(found("{\"other\":1}").unwrap().is_empty());
        let named = |package: &str, links: &str| GuestPrograms {
            package: package.to_string(),
            links: links.to_string(),
        };
        let programs = "{\"guest-programs\":{\"t1\":{\"ap\":\"musl\",\"compositor\":\"gnu\"}}}";
        assert_eq!(
            found(programs).unwrap()["t1"],
            [named("ap", "musl"), named("compositor", "gnu")]
        );
        for (wrong, says) in [
            ("[\"t1\"]", "a table of tables"),
            ("{\"t1\":[\"ap\"]}", "a table of tables"),
            ("{\"t1\":{\"ap\":\"glibc\"}}", "`ap` has to be"),
            ("{\"t1\":{\"ap\":true}}", "`ap` has to be"),
            ("{\"t1\":{\"app\":\"musl\"}}", "no package `app`"),
            ("{\"t11\":{\"ap\":\"musl\"}}", "no package `t11`"),
        ] {
            let said = found(&format!("{{\"guest-programs\":{wrong}}}")).unwrap_err();
            assert!(said.contains(says), "{wrong}: {said}");
        }
    }

    #[test]
    fn an_example_or_bench_that_cargo_test_tests_is_a_part() {
        let found = parts(&[
            target("example", "demo", true, false),
            target("bench", "speed", true, false),
        ]);
        assert_eq!(found, [vec!["--example", "demo"], vec!["--bench", "speed"]]);
    }
}
