//! `cargo xtask dist`: a release's archive for a host, which is the same
//! bytes each time one commit is built, and the script that installs it. It
//! also writes the notices that go with a Rust program in an OS layer.

use crate::workspace::{self, no_cargo};
use crate::{Problem, Verdict, base, bench, floors, guest, journey, lock};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The Linux host whose archive this builds on Linux, which
/// [`journey::build_ap`] builds statically.
const LINUX: &str = journey::STATIC_TARGET;
/// The macOS host whose archive this builds on macOS on Apple Silicon.
const MACOS: &str = "aarch64-apple-darwin";
/// The license that a crate can leave to the archive's own copy, because its
/// text is the same for everyone.
const OURS: &str = "Apache-2.0";
/// The musl that Rust's target links. Rust ships its code, but not its
/// notices, which are in [`LICENSES`].
const MUSL: &str = "musl-1.2.5";
/// The crate that has the text of every license as data, so only the ones at its
/// root cover it.
const SPDX: &str = "spdx";
/// The script that installs a release, once [`fill`] names the release in it.
const INSTALLER: &str = "install.sh";
/// Texts that nothing we build from ships.
const LICENSES: &str = "harness/licenses";
/// Size of one POSIX ustar block.
const BLOCK: usize = 512;
/// Exclusive upper bound of an 11-digit octal ustar field.
const MAX_OCTAL_11: u64 = 1 << 33;

/// What differs between the Linux and macOS release archives.
struct Host {
    /// The target triple in the archive's name.
    target: &'static str,
    /// The targets whose linked crates go into `NOTICES`.
    notice_targets: &'static [&'static str],
    /// The musl target whose `libc.a` is linked into `ap` or its embedded
    /// guest binary.
    musl: &'static str,
    /// The line in `install.sh` that holds this host's digest.
    digest: &'static str,
    /// The `target` and the `digest` of the release's other host.
    other: (&'static str, &'static str),
}

fn current_host() -> Result<Host, Problem> {
    if cfg!(all(target_os = "macos", not(target_arch = "aarch64"))) {
        return Err(Problem(
            "`cargo xtask dist` on macOS requires Apple Silicon (aarch64-apple-darwin)".to_string(),
        ));
    }
    Ok(if cfg!(target_os = "macos") {
        Host {
            target: MACOS,
            notice_targets: &[MACOS, guest::TARGET],
            musl: guest::TARGET,
            digest: "macos",
            other: (LINUX, "linux"),
        }
    } else {
        Host {
            target: LINUX,
            notice_targets: &[LINUX],
            musl: LINUX,
            digest: "linux",
            other: (MACOS, "macos"),
        }
    })
}

/// Builds the archive and its installer, and prints the archive's digest and
/// where it is. The installer has the other host's digest too when `sums` is
/// the `.sha256` file that this wrote there. Fails when `tag` isn't a tag of
/// `ap`'s version, `sums` is of anything else, or a crate in `ap` has no
/// license text.
pub fn run(tag: Option<&str>, sums: Option<&Path>) -> Result<Verdict, Problem> {
    let host = current_host()?;
    let root = workspace::root()?;
    let crates = crates_in(&root, "ap", &[], host.notice_targets)?;
    let version = crates
        .iter()
        .find(|package| package.name == "ap")
        .map(|package| package.version.as_str())
        .ok_or_else(|| Problem("`cargo tree` left out `ap`".to_string()))?;
    if let Some(tag) = tag.filter(|tag| !is_tag_of(tag, version)) {
        eprintln!("dist: the tag is {tag}, but the version in crates/ap/Cargo.toml is {version}");
        return Ok(Verdict::Fail);
    }
    let (target, line) = host.other;
    let theirs = match sums {
        None => String::new(),
        Some(sums) => {
            let name = format!("{}.tar.gz", archive_name(version, target));
            let Some(digest) = digest_of(&name, &read(sums)?) else {
                eprintln!(
                    "dist: {} doesn't hold the SHA-256 of {name}",
                    sums.display()
                );
                return Ok(Verdict::Fail);
            };
            digest
        }
    };
    // GitHub has a release's files under its tag.
    let tag = tag.map_or_else(|| format!("v{version}"), str::to_string);
    let installer = read(&root.join(INSTALLER))?;
    let license = read(&root.join("LICENSE"))?;
    let Some(mut notices) = Notices::of(&root, &root, &crates, &license)? else {
        return Ok(Verdict::Fail);
    };
    notices.add_static(&root, &license, host.musl)?;

    let _hold = lock::testing(&root)?;
    let target = lock::target(&root);
    let ap = journey::build_ap(&root, &target)?;
    let archive = pack(
        &root,
        &target.join("dist"),
        &archive_name(version, host.target),
        &ap,
        &license,
        &notices.text(
            "`ap` is built from these crates, the Rust standard library, LLVM's libunwind,\n\
             and musl. ",
            &crates,
        ),
    )?;
    let digest = bench::sha256(&archive)?;
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    // As `sha256sum --check` reads it, beside the archive.
    let sum = archive.with_file_name(format!("{name}.sha256"));
    write(&sum, &format!("{digest}  {name}\n"))?;
    let values = [
        ("tag", &*tag),
        ("version", version),
        (host.digest, &digest),
        (line, &theirs),
    ];
    write(
        &archive.with_file_name(INSTALLER),
        &fill(installer, &values)?,
    )?;
    println!("{digest}  {}", archive.display());
    Ok(Verdict::Pass)
}

/// Prints the notices of the `package` in the workspace at `source`, built for
/// this machine with the `cargo` arguments `features`, which the scripts in
/// `guest/os/` put in an OS layer. It links the C library and the unwinder of
/// the guest's Debian, so they aren't in it. Fails when a crate in it has no
/// license text.
pub fn run_notices(source: &Path, package: &str, features: &[&str]) -> Result<Verdict, Problem> {
    let root = workspace::root()?;
    let source = root.join(source);
    let target = format!("{}-unknown-linux-gnu", std::env::consts::ARCH);
    let crates = crates_in(&source, package, features, &[&target])?;
    let license = read(&root.join("LICENSE"))?;
    let Some(notices) = Notices::of(&root, &source, &crates, &license)? else {
        return Ok(Verdict::Fail);
    };
    // The MPL, which some crates in uv have, asks to say where their source is.
    let about = format!(
        "`{package}` is built from these crates, and the Rust standard library. The source\n\
         of each crate that isn't its own is on https://crates.io, at its version.\n"
    );
    print!("{}", notices.text(&about, &crates));
    Ok(Verdict::Pass)
}

/// The archive's name before `.tar.gz`, which is its one directory's too.
fn archive_name(version: &str, target: &str) -> String {
    format!("ap-{version}-{target}")
}

/// The digest in `sums`, if that is the `.sha256` file of the archive `name`.
fn digest_of(name: &str, sums: &str) -> Option<String> {
    let digest = sums.strip_suffix(&format!("  {name}\n"))?;
    let is_hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    (digest.len() == 64 && digest.bytes().all(is_hex)).then(|| digest.to_string())
}

/// Whether `tag` is the tag of `version`, or of a candidate for it, such as
/// `v0.1.0-rc.1` for `0.1.0`.
fn is_tag_of(tag: &str, version: &str) -> bool {
    let rest = tag.strip_prefix('v').and_then(|t| t.strip_prefix(version));
    match rest {
        Some("") => true,
        Some(rest) => rest
            .strip_prefix("-rc.")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        None => false,
    }
}

/// The installer, with each of `values` on the one line that sets its name to
/// nothing. No value has a character that a shell reads as more than itself.
fn fill(mut installer: String, values: &[(&str, &str)]) -> Result<String, Problem> {
    for (name, value) in values {
        let empty = format!("\n{name}=\n");
        if installer.matches(&empty).count() != 1 {
            return Err(Problem(format!(
                "{INSTALLER} needs one line that is `{name}=`"
            )));
        }
        installer = installer.replace(&empty, &format!("\n{name}={value}\n"));
    }
    Ok(installer)
}

struct Package {
    name: String,
    version: String,
    /// Its license, as an SPDX expression.
    license: Option<String>,
    directory: PathBuf,
}

/// The crates whose code is in a `program` of the workspace at `root` that is
/// built for `targets`, with the `cargo` arguments `features`, deduplicated
/// and in name order. A proc macro, a build script, and what they use run only
/// while the program builds. Of those, a crate named `<library>-src` holds the
/// C source that a build script compiles into the program, as `openssl-src`
/// does.
fn crates_in(
    root: &Path,
    program: &str,
    features: &[&str],
    targets: &[&str],
) -> Result<Vec<Package>, Problem> {
    let mut built = HashSet::new();
    let is_source = |key: &String| key.split(' ').next().is_some_and(|n| n.ends_with("-src"));
    for target in targets {
        let tree = |edges: &str| {
            let output = Command::new("cargo")
                .args(["tree", "--locked", "--package", program, "--target", target])
                .args(["--edges", edges, "--prefix", "none", "--format", "{p}"])
                .args(features)
                .current_dir(root)
                .output()
                .map_err(no_cargo)?;
            if !output.status.success() {
                return Err(Problem(format!(
                    "`cargo tree` failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| !line.is_empty())
                .map(floors::tree_line_key)
                .collect::<Result<HashSet<_>, _>>()
        };
        built.extend(tree("normal,no-proc-macro")?);
        built.extend(
            tree("normal,build,no-proc-macro")?
                .into_iter()
                .filter(is_source),
        );
    }
    let filter = (targets.len() == 1).then(|| targets[0]);
    let metadata = floors::read_metadata(root, filter)?;
    let unexpected = |e: String| Problem(format!("unexpected `cargo metadata` output: {e}"));
    let mut known = HashSet::new();
    let mut crates = Vec::new();
    for package in floors::list(&metadata, "packages").map_err(unexpected)? {
        let text = |key: &str| floors::text(package, key).map_err(unexpected);
        let key = floors::package_key(package).map_err(unexpected)?;
        if built.contains(&key) {
            crates.push(Package {
                name: text("name")?.to_string(),
                version: text("version")?.to_string(),
                license: text("license").ok().map(str::to_string),
                directory: Path::new(text("manifest_path")?).with_file_name(""),
            });
        }
        known.insert(key);
    }
    floors::check_known(&built, &known)?;
    crates.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    Ok(crates)
}

/// The license texts of a crate, each with the path of its file. There are
/// none unless one covers the whole crate: a license file at its root, which
/// can have the name of the license, as `MPL-2.0.txt` does, or for a crate that
/// ships none, the one that [`LICENSES`] has from its repository for this
/// version, or `ours`, when it offers our license. Files deeper in it cover
/// what it took from elsewhere.
fn license_texts(
    root: &Path,
    package: &Package,
    ours: &str,
) -> Result<Vec<(String, String)>, Problem> {
    let mut files = Vec::new();
    find_notices(&package.directory, "", &mut files)?;
    if package.name == SPDX {
        files.retain(|file| !file.contains('/'));
    }
    let licenses = package.license.as_deref().unwrap_or_default();
    let mut named: Vec<_> = licenses
        .split([' ', '/', '(', ')'])
        .map(|license| format!("{license}.txt"))
        .filter(|file| package.directory.join(file).exists())
        .collect();
    let covered = !named.is_empty() || files.iter().any(|file| covers_the_crate(file));
    files.append(&mut named);
    files.sort();
    files.dedup();
    let mut texts = Vec::new();
    if !covered {
        let kept = root
            .join(LICENSES)
            .join(format!("{}-{}.txt", package.name, package.version));
        if kept.exists() {
            texts.push(("LICENSE in its repository".to_string(), read(&kept)?));
        } else if offers_ours(licenses) {
            texts.push((OURS.to_string(), ours.to_string()));
        } else {
            return Ok(texts);
        }
    }
    for file in files {
        let text = read(&package.directory.join(&file))?;
        if !file.ends_with(".xml") {
            texts.push((file, text));
        } else if let Some(notice) = protocol_notice(&text) {
            texts.push((file, notice));
        }
    }
    Ok(texts)
}

/// The notice inside a Wayland protocol, which a crate generates code from.
/// A CDATA section holds its text as it is, with no tags or entities.
fn protocol_notice(xml: &str) -> Option<String> {
    let (_, rest) = xml.split_once("<copyright>")?;
    let (notice, _) = rest.split_once("</copyright>")?;
    let literal = (notice.trim().strip_prefix("<![CDATA[")).and_then(|n| n.strip_suffix("]]>"));
    Some(literal.map_or_else(|| plain(notice), str::to_string))
}

/// Whether `license`, an SPDX expression or Cargo's older form with `/`, lets
/// you choose ours alone. One with parentheses doesn't count.
fn offers_ours(license: &str) -> bool {
    !license.contains('(')
        && license
            .split(" OR ")
            .flat_map(|part| part.split('/'))
            .any(|part| part.trim() == OURS)
}

/// Whether the file at `path` from a crate's root is the crate's license, and
/// not the settings or the script of a tool that checks licenses.
fn covers_the_crate(path: &str) -> bool {
    let extension = Path::new(path).extension().and_then(OsStr::to_str);
    !path.contains('/')
        && !path.starts_with('.')
        && matches!(extension, None | Some("md" | "txt"))
        && is_license(path)
}

/// Adds the files under `directory` that hold a license or a notice, or can, as
/// a protocol's XML does, each by its path from the crate's root, where `within`
/// is the directory's. No crate is built from its `tests/`.
fn find_notices(directory: &Path, within: &str, files: &mut Vec<String>) -> Result<(), Problem> {
    let problem = |e: io::Error| Problem(format!("couldn't read {}: {e}", directory.display()));
    for entry in fs::read_dir(directory).map_err(problem)? {
        let entry = entry.map_err(problem)?;
        let path = format!("{within}{}", entry.file_name().to_string_lossy());
        let kind = entry.file_type().map_err(problem)?;
        if kind.is_dir() {
            if path != "tests" {
                find_notices(&entry.path(), &format!("{path}/"), files)?;
            }
        } else if path.ends_with(".xml")
            || !path.ends_with(".rs") && (is_license(&path) || is_notice(&path))
        {
            files.push(path);
        }
    }
    Ok(())
}

/// Whether the file at `path`, or a directory it is in, is named as a license.
fn is_license(path: &str) -> bool {
    let path = path.to_uppercase();
    ["LICENSE", "LICENCE", "COPYING"]
        .iter()
        .any(|word| path.contains(word))
}

/// Whether the file at `path` says who a license is from.
fn is_notice(path: &str) -> bool {
    let path = path.to_uppercase();
    ["NOTICE", "COPYRIGHT", "AUTHORS"]
        .iter()
        .any(|word| path.contains(word))
}

/// License texts, each once, with what it covers.
#[derive(Default)]
struct Notices(Vec<(Vec<String>, String)>);

impl Notices {
    /// The texts of `crates`, and of the Rust standard library, which every
    /// program has in it, from the toolchain that builds `source`. There are
    /// none when a crate has no text, which this names.
    fn of(
        root: &Path,
        source: &Path,
        crates: &[Package],
        ours: &str,
    ) -> Result<Option<Notices>, Problem> {
        let mut notices = Notices::default();
        let bare = notices.add_crates(root, crates, ours)?;
        if !bare.is_empty() {
            for Package { name, version, .. } in bare {
                eprintln!("dist: the crate {name} {version} has no license text");
            }
            return Ok(None);
        }
        let library = read(&sysroot(source)?.join("share/doc/rust/COPYRIGHT-library.html"))?;
        notices.add(
            "the Rust standard library, and the crates in it".to_string(),
            &plain(&library),
        );
        Ok(Some(notices))
    }

    fn add(&mut self, covers: String, text: &str) {
        let text = text.replace("\r\n", "\n");
        let text = text.trim_matches('\n');
        match self.0.iter_mut().find(|(_, known)| known == text) {
            Some((covered, _)) => covered.push(covers),
            None => self.0.push((vec![covers], text.to_string())),
        }
    }

    /// Adds the texts of `crates`, and returns each crate that has none.
    fn add_crates<'a>(
        &mut self,
        root: &Path,
        crates: &'a [Package],
        ours: &str,
    ) -> Result<Vec<&'a Package>, Problem> {
        let mut bare = Vec::new();
        for package in crates {
            let texts = license_texts(root, package, ours)?;
            if texts.is_empty() {
                bare.push(package);
            }
            for (file, text) in texts {
                self.add(
                    format!("{} {} ({file})", package.name, package.version),
                    &text,
                );
            }
        }
        Ok(bare)
    }

    /// Adds the texts of what the toolchain links into a static program, beside
    /// the standard library. LLVM's license is ours, with an exception.
    fn add_static(&mut self, root: &Path, ours: &str, musl_target: &str) -> Result<(), Problem> {
        let toolchain = sysroot(root)?;
        let exception = read(&toolchain.join("share/doc/rust/licenses/LLVM-exception.txt"))?;
        self.add(format!("LLVM's libunwind ({OURS})"), ours);
        self.add("LLVM's libunwind (LLVM-exception)".to_string(), &exception);
        let (_, version) = MUSL.split_once('-').expect("MUSL has a version");
        let musl = toolchain.join(format!(
            "lib/rustlib/{musl_target}/lib/self-contained/libc.a"
        ));
        if !read(&musl)?.contains(&format!("{version}\0")) {
            return Err(Problem(format!(
                "{} isn't {MUSL}, so {LICENSES}/ needs the COPYRIGHT of the musl it is",
                musl.display()
            )));
        }
        let text = read(&root.join(LICENSES).join(format!("{MUSL}.txt")))?;
        self.add(MUSL.to_string(), &text);
        Ok(())
    }

    /// What a file of notices says. `about` is what a program is built from
    /// beside `crates`, up to the next word.
    fn text(&self, about: &str, crates: &[Package]) -> String {
        let mut out = format!("{about}The license texts follow, each after what it covers.\n\n");
        for package in crates {
            let license = package.license.as_deref().unwrap_or("see its text");
            out += &format!("{} {}: {license}\n", package.name, package.version);
        }
        for (covered, text) in &self.0 {
            out += &format!("\n{}\n", "=".repeat(78));
            for covers in covered {
                out += &format!("{covers}\n");
            }
            out += &format!("{}\n\n{text}\n", "-".repeat(78));
        }
        out
    }
}

/// The text of an HTML page that Rust's own tool wrote, or of an XML element,
/// with no more than one blank line in a row.
fn plain(html: &str) -> String {
    let mut text = String::new();
    let mut rest = html;
    while let Some((before, tag)) = rest.split_once('<') {
        text += before;
        rest = tag.split_once('>').map_or("", |(_, after)| after);
    }
    text += rest;
    for (entity, character) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&amp;", "&#38;"),
        ("&#60;", "<"),
        ("&#62;", ">"),
        ("&#34;", "\""),
        ("&#39;", "'"),
        // Last, so that what it writes isn't read as an entity.
        ("&#38;", "&"),
    ] {
        text = text.replace(entity, character);
    }
    let mut out = String::new();
    for line in text.lines().map(str::trim_end) {
        if !line.is_empty() || !out.ends_with("\n\n") {
            out += line;
            out.push('\n');
        }
    }
    out
}

/// Where the toolchain that builds `root` is.
fn sysroot(root: &Path) -> Result<PathBuf, Problem> {
    let output = Command::new("rustc")
        .args(["--print", "sysroot"])
        .current_dir(root)
        .output()
        .map_err(|e| Problem(format!("couldn't run `rustc`: {e}")))?;
    if !output.status.success() {
        return Err(Problem(format!(
            "`rustc --print sysroot` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim_end(),
    ))
}

fn read(path: &Path) -> Result<String, Problem> {
    let bytes =
        fs::read(path).map_err(|e| Problem(format!("couldn't read {}: {e}", path.display())))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn write(path: &Path, text: &str) -> Result<(), Problem> {
    fs::write(path, text).map_err(|e| Problem(format!("couldn't write {}: {e}", path.display())))
}

/// Builds one 512-byte POSIX ustar header with numeric owner `0/0`.
fn ustar_header(
    path: &str,
    mode: u32,
    size: u64,
    mtime: u64,
    kind: u8,
) -> Result<[u8; BLOCK], Problem> {
    let bytes = path.as_bytes();
    if bytes.len() > 100 {
        return Err(Problem(format!(
            "archive entry `{path}` exceeds ustar's 100-byte name limit"
        )));
    }
    if size >= MAX_OCTAL_11 {
        return Err(Problem(format!(
            "archive entry `{path}` is too large for ustar ({size} bytes)"
        )));
    }
    if mtime >= MAX_OCTAL_11 {
        return Err(Problem(format!(
            "commit timestamp {mtime} is out of ustar range"
        )));
    }
    let mut header = [0u8; BLOCK];
    header[..bytes.len()].copy_from_slice(bytes);
    header[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    header[136..148].copy_from_slice(format!("{mtime:011o}\0").as_bytes());
    header[148..156].copy_from_slice(b"        ");
    header[156] = kind;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let checksum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
    header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    Ok(header)
}

/// Writes one regular file entry to a ustar stream, padded to a 512-byte block.
fn write_ustar_file(
    out: &mut impl Write,
    path: &str,
    mode: u32,
    mtime: u64,
    size: u64,
    content: &mut impl Read,
) -> Result<(), Problem> {
    let header = ustar_header(path, mode, size, mtime, b'0')?;
    let problem = |e: io::Error| Problem(format!("couldn't write `{path}` to archive: {e}"));
    out.write_all(&header).map_err(problem)?;
    let copied = io::copy(content, out).map_err(problem)?;
    if copied != size {
        return Err(Problem(format!(
            "`{path}` changed size while packing ({copied} != {size})"
        )));
    }
    let rem = (size % BLOCK as u64) as usize;
    if rem != 0 {
        out.write_all(&[0u8; BLOCK][..BLOCK - rem])
            .map_err(problem)?;
    }
    Ok(())
}

/// Writes `<name>.tar.gz` in `dist`, which it empties first, with a directory
/// `name` that holds the release's files. What could differ from one build to
/// the next is fixed: the order, the owner, the modes, and the time, which is
/// the commit's. Writing POSIX ustar directly avoids GNU `tar` vs macOS
/// `bsdtar` differences and host extended attributes.
fn pack(
    root: &Path,
    dist: &Path,
    name: &str,
    ap: &Path,
    license: &str,
    notices: &str,
) -> Result<PathBuf, Problem> {
    let archive = dist.join(format!("{name}.tar.gz"));
    let problem = |e: io::Error| Problem(format!("couldn't write {}: {e}", archive.display()));
    if dist.exists() {
        fs::remove_dir_all(dist).map_err(problem)?;
    }
    fs::create_dir_all(dist).map_err(problem)?;
    let unsigned = "log.showSignature=false";
    let time = base::git_text(root, &["-c", unsigned, "log", "-1", "--format=%ct"])?;
    let mtime: u64 = time
        .trim()
        .parse()
        .map_err(|e| Problem(format!("couldn't parse commit time `{}`: {e}", time.trim())))?;
    let mut ap_file =
        File::open(ap).map_err(|e| Problem(format!("couldn't read {}: {e}", ap.display())))?;
    let ap_size = ap_file
        .metadata()
        .map_err(|e| Problem(format!("couldn't stat {}: {e}", ap.display())))?
        .len();
    let mut gzip = Command::new("gzip")
        .env_remove("GZIP")
        .args(["-9", "--no-name"])
        .stdin(Stdio::piped())
        .stdout(File::create(&archive).map_err(problem)?)
        .spawn()
        .map_err(problem)?;
    let write_result = (|| -> Result<(), Problem> {
        let mut stdin = gzip.stdin.take().expect("stdin is piped");
        let dir = ustar_header(&format!("{name}/"), 0o755, 0, mtime, b'5')?;
        stdin.write_all(&dir).map_err(problem)?;
        write_ustar_file(
            &mut stdin,
            &format!("{name}/LICENSE"),
            0o644,
            mtime,
            license.len() as u64,
            &mut license.as_bytes(),
        )?;
        write_ustar_file(
            &mut stdin,
            &format!("{name}/NOTICES"),
            0o644,
            mtime,
            notices.len() as u64,
            &mut notices.as_bytes(),
        )?;
        write_ustar_file(
            &mut stdin,
            &format!("{name}/ap"),
            0o755,
            mtime,
            ap_size,
            &mut ap_file,
        )?;
        stdin.write_all(&[0u8; BLOCK * 2]).map_err(problem)?;
        stdin.flush().map_err(problem)?;
        Ok(())
    })();
    let packed = gzip.wait().map_err(problem)?;
    write_result?;
    if !packed.success() {
        return Err(Problem(format!(
            "couldn't write {}: gzip {packed}",
            archive.display()
        )));
    }
    Ok(archive)
}

#[cfg(test)]
mod tests {
    use super::{
        LINUX, MACOS, MUSL, Notices, Package, covers_the_crate, crates_in, fill, is_tag_of,
        offers_ours, plain, protocol_notice, ustar_header,
    };
    use crate::{guest, workspace};
    use std::collections::HashSet;
    use std::{env, fs};

    #[test]
    fn a_tag_is_its_versions_or_a_candidates() {
        for tag in ["v0.1.0", "v0.1.0-rc.1", "v0.1.0-rc.12"] {
            assert!(is_tag_of(tag, "0.1.0"), "{tag}");
        }
        for tag in [
            "0.1.0",
            "v0.1.1",
            "v0.1.00",
            "v0.1",
            "v0.1.0-",
            "v0.1.0-rc.",
            "v0.1.0-rc.1a",
            "v0.1.0-beta.1",
            "",
        ] {
            assert!(!is_tag_of(tag, "0.1.0"), "{tag}");
        }
        assert!(is_tag_of("v0.1.0-rc.1", "0.1.0-rc.1"));
    }

    #[test]
    fn an_installer_has_one_line_for_each_value() {
        let values = [("tag", "v1"), ("linux", "abc")];
        let filled = fill("#\ntag=\nlinux=\n$tag\n".to_string(), &values);
        assert_eq!(filled.unwrap(), "#\ntag=v1\nlinux=abc\n$tag\n");
        for script in ["#\ntag=\n", "#\ntag=\nlinux=\nlinux=x\n\nlinux=\n"] {
            let refused = fill(script.to_string(), &values).unwrap_err();
            assert_eq!(refused.0, "install.sh needs one line that is `linux=`");
        }
    }

    #[test]
    fn a_license_offers_ours_only_when_ours_alone_is_enough() {
        for license in [
            "Apache-2.0",
            "MIT OR Apache-2.0",
            "MIT/Apache-2.0",
            "MIT / Apache-2.0",
        ] {
            assert!(offers_ours(license), "{license}");
        }
        for license in [
            "MIT",
            "MIT AND Apache-2.0",
            "MIT OR Apache-2.0 AND Zlib",
            "Apache-2.0 WITH LLVM-exception",
            "(MIT OR Apache-2.0 OR Zlib) AND Unicode-3.0",
        ] {
            assert!(!offers_ours(license), "{license}");
        }
    }

    #[test]
    fn a_tools_settings_are_no_license() {
        for path in [
            "LICENSE",
            "MIT-LICENSE",
            "LICENSE-0BSD.txt",
            "COPYING",
            "license.md",
        ] {
            assert!(covers_the_crate(path), "{path}");
        }
        for path in [
            ".licenserc.yaml",
            ".license",
            "check-licenses.sh",
            "AUTHORS",
            "a/LICENSE",
        ] {
            assert!(!covers_the_crate(path), "{path}");
        }
    }

    #[test]
    fn a_protocols_notice_can_be_in_a_cdata_section() {
        let notice = |held| protocol_notice(&format!("<copyright>{held}</copyright>")).unwrap();
        assert_eq!(notice("\n  A &amp; B\n"), "\n  A & B\n");
        assert_eq!(
            notice("\n<![CDATA[\n  A <a@b.c> &amp;\n]]>\n"),
            "\n  A <a@b.c> &amp;\n"
        );
    }

    #[test]
    fn a_text_is_given_once_with_everything_it_covers() {
        let mut notices = Notices::default();
        notices.add("a 1".to_string(), "\nOne.\r\nTwo.\r\n");
        notices.add("b 1".to_string(), "Three.");
        notices.add("c 1".to_string(), "One.\nTwo.");
        let text = notices.text("", &[]);
        assert_eq!(text.matches("One.\nTwo.\n").count(), 1, "{text}");
        assert!(text.contains("=\na 1\nc 1\n-"), "{text}");
        assert!(text.contains("=\nb 1\n-"), "{text}");
    }

    #[test]
    fn the_keymap_the_keysyms_and_the_protocols_in_ap_have_their_notices() {
        let root = workspace::root().unwrap();
        let crates = crates_in(&root, "ap", &[], &[LINUX]).unwrap();
        let mut notices = Notices::default();
        let bare = notices.add_crates(&root, &crates, "Ours.").unwrap();
        let bare: Vec<_> = bare.iter().map(|package| &package.name).collect();
        assert!(bare.is_empty(), "{bare:?}");
        for (name, file, words) in [
            ("vmm", "src/us.xkb.LICENSE", "Erdal Ronahî\n"),
            ("vmm", "src/us.xkb.LICENSE", "2002 Stanislav Brabec "),
            (
                "vmm",
                "src/keysyms.txt.LICENSE",
                "names of Hewlett Packard\n",
            ),
            ("wayrs-client", "wayland.xml", "2012-2013 Collabora, Ltd.\n"),
            (
                "wayrs-protocols",
                "wayland-protocols/stable/xdg-shell/xdg-shell.xml",
                "2015-2017 Samsung Electronics Co., Ltd\n",
            ),
        ] {
            let given = notices.0.iter().any(|(covered, text)| {
                text.contains(words)
                    && covered.iter().any(|covers| {
                        covers.starts_with(&format!("{name} "))
                            && covers.ends_with(&format!(" ({file})"))
                    })
            });
            assert!(given, "{name} {file}");
        }
    }

    #[test]
    fn macos_host_and_guest_ap_crates_are_deduplicated_and_all_have_notices() {
        let root = workspace::root().unwrap();
        let crates = crates_in(&root, "ap", &[], &[MACOS, guest::TARGET]).unwrap();
        let mut seen = HashSet::new();
        for package in &crates {
            assert!(
                seen.insert((&package.name, &package.version, &package.directory)),
                "duplicate package {} {}",
                package.name,
                package.version
            );
        }
        let names: HashSet<&str> = crates.iter().map(|p| p.name.as_str()).collect();
        for required in [
            "ap",
            "applevisor-sys",
            "vm-fdt",
            "vm-superio",
            "vmm",
            "wayrs-client",
            "wayrs-protocols",
        ] {
            assert!(names.contains(required), "missing {required}");
        }
        let mut notices = Notices::default();
        let bare = notices.add_crates(&root, &crates, "Ours.").unwrap();
        let bare: Vec<_> = bare.iter().map(|package| &package.name).collect();
        assert!(bare.is_empty(), "{bare:?}");
    }

    #[test]
    fn ustar_header_enforces_name_size_and_mtime_limits() {
        let limit = super::MAX_OCTAL_11;
        assert!(ustar_header(&"a".repeat(100), 0o644, limit - 1, limit - 1, b'0').is_ok());
        assert!(ustar_header(&"a".repeat(101), 0o644, 0, 0, b'0').is_err());
        assert!(ustar_header("a", 0o644, limit, 0, b'0').is_err());
        assert!(ustar_header("a", 0o644, 0, limit, b'0').is_err());
    }

    #[test]
    fn each_crate_in_seal_has_a_text_and_cookie_factorys_is_kept_here() {
        let root = workspace::root().unwrap();
        let crates = crates_in(&root, "seal", &[], &[LINUX]).unwrap();
        let notices = Notices::of(&root, &root, &crates, "Ours.").unwrap();
        let notices = notices.expect("each crate has a text").0;
        let covers = "cookie-factory 0.3.3 (LICENSE in its repository)".to_string();
        let kept = notices
            .iter()
            .find(|(covered, _)| covered.contains(&covers));
        let (_, text) = kept.expect("cookie-factory has the text we keep");
        assert!(text.starts_with("Copyright (c) 2017-2023 Geoffroy Couprie\n\nPermission is "));
        assert!(text.ends_with("DEALINGS IN THE SOFTWARE."), "{text}");
    }

    #[test]
    fn the_compositors_notices_have_each_crate_in_it_and_no_musl() {
        let root = workspace::root().unwrap();
        for target in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"] {
            let crates = crates_in(&root, "compositor", &[], &[target]).unwrap();
            let notices = Notices::of(&root, &root, &crates, "Ours.").unwrap();
            let text = notices.expect("each crate has a text").text("", &crates);
            for words in [
                "\ncompositor 0.0.0: Apache-2.0\n",
                "\nsmithay 0.7.0: MIT\n",
                "SPDX-FileCopyrightText: 2015 Martin Gräßlin\n",
            ] {
                assert!(text.contains(words), "{target} {words:?}");
            }
            assert!(!text.contains(MUSL), "{target}");
        }
    }

    /// A workspace like those of the programs in the standard OS layer. Its
    /// build script compiles the C source in `lib-src`, and only one of its
    /// features brings `extra`.
    #[test]
    fn another_workspaces_program_has_its_features_and_the_c_source_in_it() {
        let root = env::temp_dir().join(format!("xtask-dist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let mut lock = "version = 4\n".to_string();
        for (name, license, file, dependencies) in [
            ("bare", "MIT", "README", ""),
            ("extra", "MPL-2.0 AND (MIT OR MPL-2.0)", "MPL-2.0.txt", ""),
            ("lib-src", "MIT", "LICENSE", ""),
            (
                "program",
                "MIT",
                "LICENSE",
                "[features]\nmore = [\"dep:extra\"]\n\
                 [dependencies]\nspdx = { path = \"../spdx\" }\n\
                 extra = { path = \"../extra\", optional = true }\n\
                 [build-dependencies]\nlib-src = { path = \"../lib-src\" }\n\
                 tool = { path = \"../tool\" }\n",
            ),
            ("spdx", "Apache-2.0", "text/LICENSE", ""),
            ("tool", "MIT", "LICENSE", ""),
        ] {
            let package = root.join(name);
            fs::create_dir_all(package.join("src")).unwrap();
            fs::write(package.join("src/lib.rs"), "").unwrap();
            let file = package.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, format!("The text of {name}.")).unwrap();
            let manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nlicense = \"{license}\"\n\
                 build = false\n{dependencies}"
            );
            fs::write(package.join("Cargo.toml"), manifest).unwrap();
            lock += &format!("\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\n");
            if name == "program" {
                lock += "dependencies = [\"extra\", \"lib-src\", \"spdx\", \"tool\"]\n";
            }
        }
        fs::write(root.join("Cargo.lock"), lock).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"*\"]\n",
        )
        .unwrap();

        let crates = |package: &str, features: &[&str]| -> Vec<Package> {
            crates_in(&root, package, features, &[LINUX]).unwrap()
        };
        let plain = crates("program", &[]);
        let plain: Vec<_> = plain.iter().map(|package| &package.name).collect();
        assert_eq!(plain, ["lib-src", "program", "spdx"]);
        let with_extra = crates("program", &["--features", "more"]);
        let mut notices = Notices::default();
        let bare = notices.add_crates(&root, &with_extra, "Ours.").unwrap();
        assert!(bare.is_empty());
        let given: Vec<_> = notices
            .0
            .iter()
            .map(|(covers, text)| (covers.join(", "), text.as_str()))
            .collect();
        assert_eq!(
            given,
            [
                (
                    "extra 1.0.0 (MPL-2.0.txt)".to_string(),
                    "The text of extra."
                ),
                (
                    "lib-src 1.0.0 (LICENSE)".to_string(),
                    "The text of lib-src."
                ),
                (
                    "program 1.0.0 (LICENSE)".to_string(),
                    "The text of program."
                ),
                ("spdx 1.0.0 (Apache-2.0)".to_string(), "Ours."),
            ]
        );
        let bare = Notices::of(&root, &root, &crates("bare", &[]), "Ours.").unwrap();
        assert!(bare.is_none(), "a crate with no text fails");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_page_keeps_its_text_and_its_brackets() {
        let page = "<h3>a-1</h3>\n\n\n  <p><b>By:</b> A &#60;a@example.com&#62;</p>\n\
                    <pre>\n&#34;As is&#34;, it&#39;s &#38;#60; &amp;lt; &lt;&#38;amp;&gt;</pre>";
        assert_eq!(
            plain(page),
            "a-1\n\n  By: A <a@example.com>\n\n\"As is\", it's &#60; &lt; <&amp;>\n"
        );
    }
}
