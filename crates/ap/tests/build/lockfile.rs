use ap::lock::Recorded;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::credentials::{SIGNED_IN, credential_helper, rebuild_hits};
use super::harness::{Settling, anthropic, listed, own};
use super::repo::{check_clone, with_repo};
use super::*;

#[test]
fn a_bad_lockfile_fails() {
    let scratch = Scratch::new("harness-bad-lock");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    for lock in [
        "HARNESS claude 0.0.0\n",
        "HARNESS claude 0.0.0 abc\n",
        "HARNESS cursor 0.0.0 0000000000000000000000000000000000000000000000000000000000000000\n",
        "NOPE x\n",
    ] {
        fs::write(dir.join("Agentfile.lock"), lock).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{lock}");
        let message = stderr(&output);
        assert!(
            message.starts_with("Agentfile.lock:1: "),
            "{lock}: {message}"
        );
    }
    let sha256 = common::digest(common::HARNESS);
    fs::write(
        dir.join("Agentfile.lock"),
        format!("HARNESS claude 0.0.0 {sha256}\nHARNESS claude 0.0.0 {sha256}\n"),
    )
    .unwrap();
    let message = stderr(&scratch.ap(&dir, &["build"]));
    assert!(message.starts_with("Agentfile.lock:2: "), "{message}");
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn a_lock_for_another_version_or_harness_resolves_again() {
    let digest = common::digest(common::HARNESS);
    for (name, lock) in [
        ("settle-version", format!("HARNESS claude 2.1.3 {digest}\n")),
        (
            "settle-harness",
            format!("HARNESS codex 2.1.311 {digest}\n"),
        ),
    ] {
        let server = anthropic(&digest);
        let settling = Settling::new(name, "AGENT claude:2.1.311\nOS minimal\n");
        fs::write(settling.dir.join("Agentfile.lock"), lock).unwrap();
        assert!(settling.settle(&server).unwrap(), "{name}");
        assert_eq!(
            settling.lockfile().unwrap(),
            format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest)),
            "{name}"
        );
    }
}

/// A `HARNESS` line's digests are each architecture's, after its name, and
/// one with no name is x86_64's, from a lockfile that held no other.
#[test]
fn a_lock_reads_and_writes_the_harness_for_each_architecture() {
    let [a, b, c] = ["a", "b", "c"].map(|letter| letter.repeat(64));
    let digest = |digest: &str| Recorded::Digest(digest.to_string());
    let codex = |program, code_mode_host, bwrap| Files {
        program,
        code_mode_host,
        bwrap,
    };
    let other = |program| codex(program, Recorded::Unpublished, Recorded::Unpublished);
    let (none, unsaid) = (Recorded::Unpublished, Recorded::Unrecorded);
    let absent = codex(unsaid.clone(), unsaid.clone(), unsaid.clone());
    for (line, x86_64, arm64, written) in [
        (
            format!("codex 1.2.3 arm64 {b} - {c} x86_64 {a} {b} {c}"),
            codex(digest(&a), digest(&b), digest(&c)),
            codex(digest(&b), none.clone(), digest(&c)),
            format!("codex 1.2.3 x86_64 {a} {b} {c} arm64 {b} - {c}"),
        ),
        (
            format!("codex 1.2.3 {a} {b}"),
            codex(digest(&a), digest(&b), unsaid.clone()),
            absent.clone(),
            format!("codex 1.2.3 x86_64 {a} {b}"),
        ),
        (
            format!("codex 1.2.3 {a} arm64 -"),
            codex(digest(&a), unsaid.clone(), unsaid.clone()),
            codex(none.clone(), unsaid.clone(), unsaid.clone()),
            format!("codex 1.2.3 x86_64 {a} arm64 -"),
        ),
        (
            format!("claude 1.2.3 arm64 {b}"),
            absent.clone(),
            other(digest(&b)),
            format!("claude 1.2.3 arm64 {b}"),
        ),
        (
            format!("claude 1.2.3 {a}"),
            other(digest(&a)),
            absent.clone(),
            format!("claude 1.2.3 x86_64 {a}"),
        ),
        (
            format!("claude 1.2.3 x86_64 - arm64 {b}"),
            other(none.clone()),
            other(digest(&b)),
            format!("claude 1.2.3 x86_64 - arm64 {b}"),
        ),
    ] {
        let lock = ap::lock::Lock::read(&format!("HARNESS {line}\n")).unwrap();
        let files = &lock.harness.as_ref().unwrap().files;
        assert_eq!((&files.x86_64, &files.arm64), (&x86_64, &arm64), "{line}");
        assert_eq!(lock.text(), format!("LOCK 1\nHARNESS {written}\n"));
    }
    for bad in [
        "claude 1.2.3".to_string(),
        "claude 1.2.3 -".to_string(),
        "claude 1.2.3 x86_64".to_string(),
        "claude 1.2.3 x86_64 - arm64 -".to_string(),
        "codex 1.2.3 x86_64 - - -".to_string(),
        format!("claude 1.2.3 x86_64 {a} arm64"),
        format!("claude 1.2.3 x86_64 arm64 {a}"),
        format!("claude 1.2.3 x86_64 {a} x86_64 {a}"),
        format!("claude 1.2.3 {a} x86_64 {a}"),
        format!("claude 1.2.3 riscv64 {a}"),
        format!("claude 1.2.3 {a} {b}"),
        format!("claude 1.2.3 {a} -"),
        format!("claude 1.2.3 x86_64 {a} arm64 {b} -"),
        format!("codex 1.2.3 {a} 00ff"),
        format!("codex 1.2.3 {a} {b} 00ff"),
        format!("codex 1.2.3 {a} {b} {c} {c}"),
        format!("codex 1.2.3 x86_64 {a} arm64 {a} {b} {c} {c}"),
    ] {
        let error = ap::lock::Lock::read(&format!("HARNESS {bad}\n")).unwrap_err();
        assert_eq!(error.line, 1, "{bad}");
    }
}

/// A release of a harness, and what its publisher publishes in it for Linux.
struct Released {
    harness: &'static str,
    version: &'static str,
    /// Where the publisher lists the files of the version, and their digests.
    listing: &'static str,
    /// Where it has each file that a guest of the architecture is installed
    /// from, in the order of the lockfile.
    x86_64: &'static [&'static str],
    arm64: &'static [&'static str],
}

const RELEASED: [Released; 4] = [
    Released {
        harness: "claude",
        version: "2.1.311",
        listing: "/claude-code-releases/2.1.311/manifest.json",
        x86_64: &["/claude-code-releases/2.1.311/linux-x64/claude"],
        arm64: &["/claude-code-releases/2.1.311/linux-arm64/claude"],
    },
    Released {
        harness: "codex",
        version: "0.169.0",
        listing: "/repos/openai/codex/releases/tags/rust-v0.169.0",
        x86_64: &[
            "/openai/codex/releases/download/rust-v0.169.0/codex-x86_64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-x86_64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/bwrap-x86_64-unknown-linux-musl.zst",
        ],
        arm64: &[
            "/openai/codex/releases/download/rust-v0.169.0/codex-aarch64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-aarch64-unknown-linux-musl.zst",
            "/openai/codex/releases/download/rust-v0.169.0/bwrap-aarch64-unknown-linux-musl.zst",
        ],
    },
    Released {
        harness: "antigravity",
        version: "1.5.30",
        listing: "/repos/google-antigravity/antigravity-cli/releases/tags/1.5.30",
        x86_64: &[
            "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_x64.tar.gz",
        ],
        arm64: &[
            "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_arm64.tar.gz",
        ],
    },
    Released {
        harness: "opencode",
        version: "2.5.1",
        listing: "/repos/anomalyco/opencode/releases/tags/v2.5.1",
        x86_64: &["/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-x64.tar.gz"],
        arm64: &["/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-arm64.tar.gz"],
    },
];

impl Released {
    fn files(&self, arch: Arch) -> &'static [&'static str] {
        match arch {
            Arch::X86_64 => self.x86_64,
            Arch::Arm64 => self.arm64,
        }
    }

    /// The digest of the file at `path`, which holds its own path.
    fn digest(path: &str) -> String {
        common::digest(path.as_bytes())
    }

    /// Serves the release as its publisher does, without the file at `lacks`.
    fn serve(&self, lacks: Option<&str>) -> common::Server {
        self.serve_listing(lacks, None)
    }

    /// Serves the release as [`Released::serve`] does, and lists the file at
    /// `bare` with no digest.
    fn serve_listing(&self, lacks: Option<&str>, bare: Option<&str>) -> common::Server {
        let files: Vec<&'static str> = (self.x86_64.iter().chain(self.arm64).copied())
            .filter(|path| Some(*path) != lacks)
            .collect();
        let entries = files.iter().map(|path| {
            let digest = match bare == Some(*path) {
                true => String::new(),
                false => Released::digest(path),
            };
            let mut names = path.rsplit('/');
            let name = names.next().unwrap();
            match self.harness {
                "claude" => format!(r#""{}": {{"checksum": "{digest}"}}"#, names.next().unwrap()),
                _ => format!(r#"{{"name": "{name}", "digest": "sha256:{digest}"}}"#),
            }
        });
        let entries = entries.collect::<Vec<_>>().join(", ");
        let tag = self.listing.rsplit('/').next().unwrap();
        let listed = match self.harness {
            "claude" => format!(r#"{{"platforms": {{{entries}}}}}"#),
            _ => format!(r#"{{"tag_name": "{tag}", "assets": [{entries}]}}"#),
        };
        let listing = (self.listing, common::ok(listed.as_bytes()));
        common::Server::start(move |_| {
            let files = files
                .iter()
                .map(|path| (*path, common::ok(path.as_bytes())));
            std::iter::once(listing).chain(files).collect()
        })
    }

    /// What the lockfile records of the release for `arch`, which `lacks` a
    /// file.
    fn recorded(&self, arch: Arch, lacks: Option<&str>) -> String {
        let files = self.files(arch).iter().map(|path| match lacks {
            Some(lacked) if lacked == *path => "-".to_string(),
            _ => Released::digest(path),
        });
        format!("{} {}", arch.name(), files.collect::<Vec<_>>().join(" "))
    }

    /// The lockfile that records `fields` of the release.
    fn lock(&self, fields: &str) -> String {
        format!(
            "LOCK 1\nHARNESS {} {} {fields}\n",
            self.harness, self.version
        )
    }

    /// The lockfile that records the release for both architectures, which
    /// `lacks` a file.
    fn whole(&self, lacks: Option<&str>) -> String {
        self.lock(&Arch::ALL.map(|arch| self.recorded(arch, lacks)).join(" "))
    }

    /// A project with the release as its harness, which settles for a guest of
    /// `arch`, from `lock` if there is one. Calls can share a `name`.
    fn settling(&self, name: &str, arch: Arch, lock: Option<&str>) -> Settling {
        let agentfile = format!("AGENT {}:{}\nOS minimal\n", self.harness, self.version);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let call = CALLS.fetch_add(1, Ordering::Relaxed);
        let name = format!("{name}-{}-{call}", self.harness);
        let mut settling = Settling::new(&name, &agentfile);
        settling.arch = arch;
        if let Some(lock) = lock {
            fs::write(settling.dir.join("Agentfile.lock"), lock).unwrap();
        }
        settling
    }
}

/// The two architectures, each as a guest's, with the other one.
const GUESTS: [(Arch, Arch); 2] = [(Arch::X86_64, Arch::Arm64), (Arch::Arm64, Arch::X86_64)];

// spec(Build): For each file that the harness is installed from, and for each layer of the OS image, the lockfile records a digest for x86_64 and one for arm64, whichever your host is.
// spec(Build): `ap build` downloads the harness and the OS image for its own architecture only.
#[test]
fn a_build_locks_every_harness_for_both_architectures_and_downloads_its_own() {
    for release in &RELEASED {
        for (arch, _) in GUESTS {
            let server = release.serve(None);
            let settling = release.settling("arches", arch, None);
            assert!(settling.settle(&server).unwrap());
            assert_eq!(settling.lockfile().unwrap(), release.whole(None));
            let own = release.files(arch);
            assert_eq!(Settling::paths(&server)[0], release.listing);
            assert_eq!(&Settling::paths(&server)[1..], own);
            let mut digests: Vec<String> = own.iter().map(|path| Released::digest(path)).collect();
            digests.sort();
            assert_eq!(settling.cached(), digests);
            // The next build has nothing to ask for.
            assert!(!settling.settle(&server).unwrap());
            assert_eq!(server.requests(), 1 + own.len());
        }
    }
}

// spec(Build): A lockfile that has a digest for only one architecture gets the other's at the next build, for the version it records, and keeps the one it has.
#[test]
fn a_lock_for_one_architecture_gets_the_other_ones_digests() {
    for release in &RELEASED {
        for (arch, _) in GUESTS {
            for (recorded, _) in GUESTS {
                let one = release.recorded(recorded, None);
                let mut locks = vec![release.lock(&one)];
                // A lockfile from before it named an architecture held x86_64's.
                locks.extend(one.strip_prefix("x86_64 ").map(|one| release.lock(one)));
                for lock in locks {
                    let server = release.serve(None);
                    let settling = release.settling("arches-one", arch, Some(&lock));
                    // The channel moves to no other version.
                    let agentfile = format!("AGENT {}\nOS minimal\n", release.harness);
                    fs::write(settling.dir.join("Agentfile"), agentfile).unwrap();
                    assert!(settling.settle(&server).unwrap(), "{lock}");
                    assert_eq!(settling.lockfile().unwrap(), release.whole(None), "{lock}");
                    assert_eq!(Settling::paths(&server)[0], release.listing);
                    assert_eq!(&Settling::paths(&server)[1..], release.files(arch));
                }
            }
        }
    }
}

/// A release whose files its publisher replaced gives a lockfile no digest,
/// because the lockfile's two architectures would then be two builds of it.
// spec(Build): A lockfile that has a digest for only one architecture gets the other's at the next build, for the version it records, and keeps the one it has.
#[test]
fn a_release_that_changed_gives_a_lock_no_digest() {
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            let server = release.serve(None);
            let earlier = common::digest(b"the file before");
            let replaced = |recorded: Arch| {
                let now = Released::digest(release.files(recorded)[0]);
                release.lock(&release.recorded(recorded, None).replace(&now, &earlier))
            };
            // The guest's own digests are enough, and the store has its layer.
            let lock = replaced(arch);
            let settling = release.settling("arches-replaced", arch, Some(&lock));
            assert!(!settling.settle_with(&server, true, false).unwrap());
            assert_eq!(settling.lockfile().unwrap(), lock);
            assert_eq!(Settling::paths(&server), [release.listing]);

            let lock = replaced(other);
            let settling = release.settling("arches-replaced", arch, Some(&lock));
            let error = settling.settle(&server).unwrap_err().to_string();
            assert!(error.contains(&format!("not the {earlier} ")), "{error}");
            assert!(error.contains(other.name()), "{error}");
            assert_eq!(settling.lockfile().unwrap(), lock);
            assert!(settling.cached().is_empty());
        }
    }
}

// spec(Build): When a build has no digest for its own architecture and can't get one, as when the harness's publisher has no file for it, the build fails, and says which file and which architecture.
// spec(Build): When the publisher has no file for the other architecture, the lockfile records `-` in place of its digest, and later builds on this architecture don't ask for it again.
#[test]
fn a_file_that_one_architecture_lacks_fails_the_build_only_there() {
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            for lacked in release.files(arch) {
                let server = release.serve(Some(lacked));
                let whole = release.whole(Some(lacked));
                let settling = release.settling("arches-lacked", arch, None);
                let error = settling.settle(&server).unwrap_err().to_string();
                let file = lacked.rsplit('/').next().unwrap();
                assert!(error.contains(file), "{error}");
                assert!(error.contains(&format!("for {}", arch.name())), "{error}");
                assert_eq!(settling.lockfile(), None);
                assert!(settling.cached().is_empty());

                let settling = release.settling("arches-lacked", other, None);
                assert!(settling.settle(&server).unwrap(), "{lacked}");
                assert_eq!(settling.lockfile().unwrap(), whole);
                let requests = server.requests();
                assert!(!settling.settle(&server).unwrap());
                assert_eq!(server.requests(), requests);

                // That lockfile fails the build that lacks the file too, until
                // the publisher adds it.
                let settling = release.settling("arches-lacked", arch, Some(&whole));
                let error = settling.settle(&server).unwrap_err().to_string();
                assert!(error.contains(file), "{error}");
                assert_eq!(settling.lockfile().unwrap(), whole);
                assert!(settling.settle(&release.serve(None)).unwrap());
                assert_eq!(settling.lockfile().unwrap(), release.whole(None));
            }
        }
    }
}

// spec(Build): When a build can't get the other architecture's digest, it goes on without it, and prints nothing about it.
// spec(Build): When a build has no digest for its own architecture and can't get one, as when the harness's publisher has no file for it, the build fails, and says which file and which architecture.
#[test]
fn a_publisher_that_cant_be_asked_stops_only_a_build_that_needs_its_answer() {
    let refused = b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
    let gone = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            for (reply, says) in [
                (refused.to_vec(), "status 503"),
                (common::ok(b"not JSON"), "sent a "),
                (gone.to_vec(), "status 404"),
            ] {
                let answered = reply == gone;
                let server = common::Server::start(move |_| vec![(release.listing, reply)]);
                let own = release.recorded(arch, None);
                let lock = release.lock(&own);
                let settling = release.settling("arches-unasked", arch, Some(&lock));
                let changed = settling.settle_with(&server, true, false).unwrap();
                assert_eq!(changed, answered, "{says}");
                // A version that the publisher no longer has gets no other
                // file, so no later build asks for one.
                let none = vec!["-"; release.files(other).len()].join(" ");
                let without = match arch {
                    Arch::X86_64 => format!("{own} arm64 {none}"),
                    Arch::Arm64 => format!("x86_64 {none} {own}"),
                };
                let expected = if answered {
                    release.lock(&without)
                } else {
                    lock
                };
                assert_eq!(settling.lockfile().unwrap(), expected, "{says}");
                assert!(!settling.settle_with(&server, true, false).unwrap());
                assert_eq!(server.requests(), if answered { 1 } else { 2 }, "{says}");

                let lock = release.lock(&release.recorded(other, None));
                let settling = release.settling("arches-unasked", arch, Some(&lock));
                let error = settling.settle(&server).unwrap_err().to_string();
                let agent = format!("`AGENT {}:{}`", release.harness, release.version);
                assert!(
                    error.starts_with(&format!(
                        "Agentfile.lock doesn't record {agent} for {}",
                        arch.name()
                    )),
                    "{error}"
                );
                assert!(error.contains(says), "{error}");
                assert_eq!(settling.lockfile().unwrap(), lock);
            }
        }
    }
}

/// A publisher can list a file and not its digest. The lockfile then ends the
/// architecture's digests there, and a later build finds nothing to write.
// spec(Build): When a build can't get the other architecture's digest, it goes on without it, and prints nothing about it.
#[test]
fn a_file_listed_without_a_digest_changes_the_lockfile_once() {
    for release in &RELEASED {
        for (arch, other) in GUESTS {
            for (place, bare) in release.files(other).iter().enumerate() {
                let server = release.serve_listing(None, Some(bare));
                let settling = release.settling("arches-bare", arch, None);
                assert!(settling.settle(&server).unwrap());
                let both = Arch::ALL.map(|each| {
                    let fields = release.recorded(each, None);
                    // The architecture's name, and the digests before `bare`'s.
                    let kept = if place == 0 { 0 } else { 1 + place };
                    match each == other {
                        true => fields.split(' ').take(kept).collect::<Vec<_>>().join(" "),
                        false => fields,
                    }
                });
                let fields = both.join(" ");
                assert_eq!(settling.lockfile().unwrap(), release.lock(fields.trim()));
                assert!(!settling.settle(&server).unwrap(), "{bare}");
            }
        }
    }
}

// spec(Build): The other architecture's digests are part of no layer's key.
#[test]
fn a_digest_for_the_other_architecture_builds_no_layer_again() {
    let scratch = Scratch::new("arches-key");
    for Released {
        harness, version, ..
    } in &RELEASED
    {
        let agentfile = format!("AGENT {harness}:{version}\nOS minimal\nSYSTEM Be careful.\n");
        let dir = scratch.project("notes", &agentfile);
        let lines = layer_lines(&scratch.build(&dir, &[]));
        let layers = scratch.agent("notes").layers;
        let path = dir.join("Agentfile.lock");
        let mut lock = ap::lock::Lock::read(&fs::read_to_string(&path).unwrap()).unwrap();
        let another = common::digest(b"another file");
        let files = &mut lock.harness.as_mut().unwrap().files;
        let (files, sha256) = match Arch::HOST {
            Arch::X86_64 => (&mut files.arm64, &mut lock.os[0].sha256.arm64),
            Arch::Arm64 => (&mut files.x86_64, &mut lock.os[0].sha256.x86_64),
        };
        files.program = Recorded::Digest(another.clone());
        *sha256 = Some(another);
        fs::write(&path, lock.text()).unwrap();

        let again = layer_lines(&scratch.build(&dir, &[]));
        assert!(again.iter().all(|(status, _)| status == "hit"), "{again:?}");
        assert_eq!(again.len(), lines.len());
        assert_eq!(scratch.agent("notes").layers, layers);
        assert_eq!(fs::read_to_string(&path).unwrap(), lock.text());
    }
}

// spec(Build): For each file that the harness is installed from, and for each layer of the OS image, the lockfile records a digest for x86_64 and one for arm64, whichever your host is.
// spec(Build): A lockfile that has a digest for only one architecture gets the other's at the next build, for the version it records, and keeps the one it has.
// spec(Build): When a build can't get the other architecture's digest, it goes on without it, and prints nothing about it.
// spec(Build): `ap build` downloads the harness and the OS image for its own architecture only.
#[test]
fn a_lock_with_one_architectures_os_image_gets_the_other_ones_that_ap_pins() {
    let scratch = Scratch::new("arches-os");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);
    let version = ap::fetch::os_version("minimal");
    let [x86_64, arm64] = Arch::ALL.map(|arch| {
        ap::fetch::os_on(arch, "minimal")
            .unwrap()
            .sha256
            .to_string()
    });
    let whole = format!("OS minimal {version} x86_64 {x86_64} arm64 {arm64}\n");
    assert_eq!(lock, format!("LOCK 1\n{harness}\n{whole}"));
    for line in [
        format!("OS minimal {version} {x86_64}\n"),
        format!("OS minimal {version} x86_64 {x86_64}\n"),
        format!("OS minimal {version} arm64 {arm64}\n"),
        format!("OS minimal {version} arm64 {arm64} x86_64 {x86_64}\n"),
    ] {
        fs::write(&path, format!("LOCK 1\n{harness}\n{line}")).unwrap();
        scratch.build(&dir, &[]);
        let own = ap::fetch::os("minimal").sha256;
        assert_eq!(scratch.agent("notes").layers[0].digest, own);
        // The order says nothing, so it alone changes no lockfile.
        if !(line.contains(&x86_64) && line.contains(&arm64)) {
            assert_eq!(fs::read_to_string(&path).unwrap(), lock, "{line}");
        }
    }

    // `ap` doesn't know the other digest of an image that it doesn't pin.
    let another = common::digest(b"another OS image");
    common::seed_layer(&scratch.store(), &another);
    let one = format!("LOCK 1\n{harness}\nOS minimal 99-ap.1 {}\n", own(&another));
    fs::write(&path, &one).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let printed = format!("{}{}", stdout(&output), stderr(&output));
    let other = Arch::HOST.other().name();
    for word in [other, "digest", "warning"] {
        assert!(!printed.contains(word), "{printed}");
    }
    assert_eq!(scratch.agent("notes").layers[0].digest, another);
    assert_eq!(fs::read_to_string(&path).unwrap(), one);
}

// spec(Build): When a build has no digest for its own architecture and can't get one, as when the harness's publisher has no file for it, the build fails, and says which file and which architecture.
// spec(Build): When that file is a layer of the OS image, and `ap` pins a version with a digest for that architecture, the error says to run `ap update`.
#[test]
fn an_os_layer_without_a_digest_for_this_architecture_fails() {
    let scratch = Scratch::new("arches-os-lacked");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);
    let (own, other) = (Arch::HOST.name(), Arch::HOST.other().name());
    let digest = common::digest(b"another OS image");
    let one = format!("LOCK 1\n{harness}\nOS minimal 99-ap.1 {other} {digest}\n");
    fs::write(&path, &one).unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(
        stderr(&output),
        format!(
            "Agentfile.lock: OS minimal 99-ap.1 has no digest for {own}. \
             Run `ap update` to lock the image `ap` pins\n"
        )
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), one);
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);

    // `ap update` can't help on an architecture that `ap` pins no layer for,
    // so there the build says only that.
    for image in ap::lock::pinned(Os::Desktop) {
        let (name, version) = (image.layer.name(), &image.version);
        for arch in Arch::ALL {
            assert_eq!(image.unsupported(arch), None);
        }
        if image.own().is_some() {
            continue;
        }
        fs::write(dir.join("Agentfile"), "AGENT claude:2.1.3\nOS desktop\n").unwrap();
        fs::write(&path, format!("LOCK 1\n{harness}\n")).unwrap();
        for command in ["build", "update"] {
            let output = scratch.ap(&dir, &[command]);
            assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
            assert_eq!(
                stderr(&output),
                format!("ap: OS {name} {version} has no digest for {own}\n")
            );
        }
        break;
    }
}

// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
// spec(Build): An `AGENT` that names an exact version keeps the digest the lockfile records for it.
// spec(Commands): Where a command takes `[dir]`, it defaults to the current directory.
#[test]
fn a_rebuild_reuses_the_locked_commit_and_update_resolves_it_again() {
    let scratch = Scratch::new("repo-locked");
    let mut remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    let label = format!("REPO {}", remote.url);
    scratch.build(&dir, &[]);
    let locked = remote.head().to_string();
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert!(remote.server.requests() > 0);

    // An update while the remote is still at the locked commit resolves it
    // again, and keeps the layer.
    let requests = remote.server.requests();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).contains(&("hit".to_string(), label.clone())),
        "{out}"
    );
    assert!(remote.server.requests() > requests);
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &locked,
    );

    let moved = remote.advance("three\n");
    rebuild_hits(&scratch, &dir, &remote.server);
    assert_eq!(
        fs::read_to_string(dir.join("Agentfile.lock")).unwrap(),
        lock
    );

    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        layer_lines(&out).contains(&("built".to_string(), label.clone())),
        "{out}"
    );
    assert_eq!(
        source_lines(&dir),
        [format!(
            "SOURCE {} HEAD refs/heads/main {moved}",
            remote.url
        )]
    );
    let updated = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert_eq!(
        common::locked_harness(&updated),
        common::locked_harness(&lock)
    );
    assert!(
        updated.starts_with("LOCK 1\nHARNESS claude 2.1.3 "),
        "{updated}"
    );
    let image = layer_image(&scratch, "notes", &label);
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &moved,
    );
    assert_ne!(moved, locked);

    // A source the Agentfile no longer names leaves the lock.
    scratch.write_agentfile(&dir, &with_repo(""));
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(source_lines(&dir).is_empty());
}

// spec(ap update): `ap update [dir]` updates the agent whose Agentfile is in `dir`, and rewrites `Agentfile.lock` there.
#[test]
fn update_rewrites_the_lockfile_in_the_directory_it_names() {
    let scratch = Scratch::new("update-dir");
    let mut remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    scratch.build(&dir, &[]);
    let moved = remote.advance("three\n");

    let elsewhere = scratch.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let output = scratch.ap(&elsewhere, &["update", dir.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let source = format!("SOURCE {} HEAD refs/heads/main {moved}", remote.url);
    assert_eq!(source_lines(&dir), [source]);
    let image = layer_image(&scratch, "notes", &format!("REPO {}", remote.url));
    check_clone(
        &unpacked(&scratch, &image, "/home/agent/git/tools"),
        &remote.work,
        &moved,
    );
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
}

// spec(ap update): `ap update` takes `-t <name>`, `--strict`, `--replace`, and `--approve=<file>`, as `ap build` does.
#[test]
fn update_takes_the_flags_that_build_takes() {
    let scratch = Scratch::new("update-flags");
    let one = scratch.project("one", &with_repo("EFFORT xhigh\n"));
    let two = scratch.project("two", &with_repo(""));

    // Without a terminal, only `--approve` approves the grants.
    let output = scratch
        .ap_command(&scratch.root)
        .args(["update", "two"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.contains("`--approve=<file>`"), "{message}");

    // `Scratch::ap` passes `--approve` to each of these. The effort in `one`
    // is a warning, and the name is taken when `two` asks for it.
    for (args, status, says, owner) in [
        (&["--strict", "-t", "agent", "one"][..], 1, "xhigh", None),
        (&["-t", "agent", "one"], 0, "xhigh", Some(&one)),
        (&["-t", "agent", "two"], 1, "--replace", Some(&one)),
        (&["--replace", "-t", "agent", "two"], 0, "", Some(&two)),
    ] {
        let output = scratch.ap(&scratch.root, &[&["update"], args].concat());
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(status), "{args:?}: {message}");
        assert!(message.contains(says), "{args:?}: {message}");
        let agents = scratch.agents().list().unwrap().agents;
        let built: Vec<_> = agents
            .iter()
            .map(|agent| (agent.name.as_str(), Path::new(&agent.directory)))
            .collect();
        let expected: Vec<_> = owner.iter().map(|dir| ("agent", dir.as_path())).collect();
        assert_eq!(built, expected, "{args:?}");
    }
}

// spec(Build): It records the resolved harness version and digest, the OS image digest, the commit for every source, and the digest of every file `ap` downloads.
// spec(Build): A lockfile that records no OS image for the agent's tier, because it is from before `ap` recorded one or because `OS` changed, gets the one that `ap` pins for that tier.
// spec(Build): Builds reuse locked resolutions; `ap update` resolves them again and rebuilds the agent.
// spec(OS): Images are read-only, versioned with `ap` releases, pinned by the lockfile, and updated with `ap update`.
#[test]
fn the_lockfile_records_the_os_image_and_a_build_reuses_it() {
    let scratch = Scratch::new("os-locked");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let os_layer = || {
        let agent = scratch.agent("notes");
        let layer = agent
            .layers
            .iter()
            .find(|layer| layer.instruction == "OS minimal");
        layer.expect("no OS layer").digest.clone()
    };
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);

    // A lockfile from before `ap` recorded the OS image gets the one `ap`
    // pins.
    fs::write(&path, format!("{harness}\n")).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("LOCK 1\n{harness}\n{}", common::os_line())
    );
    assert_eq!(os_layer(), ap::fetch::os("minimal").sha256);

    // A build reuses the image the lockfile records, not the one `ap` pins.
    let older = common::digest(b"an older OS image");
    common::seed_layer(&scratch.store(), &older);
    let locked = format!(
        "LOCK 1\n{harness}\nOS minimal {} {}\n",
        ap::fetch::os_version("minimal"),
        own(&older)
    );
    fs::write(&path, &locked).unwrap();
    let out = scratch.build(&dir, &[]);
    assert!(
        layer_lines(&out).contains(&("hit".to_string(), "OS minimal".to_string())),
        "{out}"
    );
    assert_eq!(os_layer(), older);
    assert_eq!(fs::read_to_string(&path).unwrap(), locked);

    // An update that fails before it stores the image `ap` pins keeps the
    // image the lockfile records, though it writes a source it resolved
    // again.
    let mut remote = Remote::new(&scratch, "tools");
    let repo = format!("REPO {}\n", remote.url);
    scratch.write_agentfile(&dir, &with_repo(&repo));
    scratch.build(&dir, &[]);
    let moved = remote.advance("three\n");
    scratch.write_agentfile(&dir, &with_repo(&format!("EFFORT xhigh\n{repo}")));
    let output = scratch.ap(&dir, &["update", "--strict"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let source = format!("SOURCE {} HEAD refs/heads/main {moved}", remote.url);
    assert_eq!(source_lines(&dir), std::slice::from_ref(&source));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("{locked}{source}\n")
    );
    assert_eq!(os_layer(), older);
    scratch.write_agentfile(&dir, &with_repo(&repo));

    // `ap update` takes the image `ap` pins, which the store dropped when
    // the agent stopped using it.
    common::seed_os(&scratch.store());
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("LOCK 1\n{harness}\n{}{source}\n", common::os_line())
    );
    assert_eq!(os_layer(), ap::fetch::os("minimal").sha256);
}

/// Checks that the `ADD .` layer of `notes`, in `dir`, holds the lockfile on
/// disk, and that a build with nothing changed is all hits.
#[track_caller]
pub(super) fn holds_the_lockfile(scratch: &Scratch, dir: &Path) {
    let image = layer_image(scratch, "notes", "ADD .");
    let copy = unpacked(scratch, &image, "/home/agent/notes").join("Agentfile.lock");
    let lock = fs::read_to_string(dir.join("Agentfile.lock")).unwrap();
    assert_eq!(fs::read_to_string(copy).unwrap(), lock);
    all_hits(scratch, dir);
}

// spec(Build): A layer that captures the lockfile, such as one from `ADD .`, holds it as the build leaves it, so the next build with nothing changed builds no layer again.
#[test]
fn an_add_layer_holds_the_lockfile_that_the_build_leaves() {
    let scratch = Scratch::new("add-lockfile");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\nADD .\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();

    // A new project's lockfile has no OS image once its harness settles.
    let harness = common::locked_harness(&lock);
    fs::write(&path, format!("LOCK 1\n{harness}\n")).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);

    // A headerless lockfile gains its first line.
    fs::write(&path, lock.strip_prefix("LOCK 1\n").unwrap()).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);

    // A model that the Agentfile doesn't name is dropped.
    fs::write(&path, format!("{lock}MODEL opus claude-opus-5-5\n")).unwrap();
    scratch.build(&dir, &[]);
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);

    // An update takes the OS image `ap` pins.
    let older = common::digest(b"an older OS image");
    common::seed_layer(&scratch.store(), &older);
    fs::write(&path, lock.replace(ap::fetch::os("minimal").sha256, &older)).unwrap();
    scratch.build(&dir, &[]);
    common::seed_os(&scratch.store());
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);
    holds_the_lockfile(&scratch, &dir);
}

// spec(Build): A layer that captures the lockfile, such as one from `ADD .`, holds it as the build leaves it, so the next build with nothing changed builds no layer again.
#[test]
fn an_add_layer_holds_the_lockfile_without_the_source_that_an_update_drops() {
    let scratch = Scratch::new("add-lockfile-dropped");
    let remote = Remote::new(&scratch, "tools");
    let dir = scratch.project(
        "notes",
        &with_repo(&format!("ADD .\nREPO {}\n", remote.url)),
    );
    scratch.build(&dir, &[]);
    assert_eq!(source_lines(&dir).len(), 1);
    holds_the_lockfile(&scratch, &dir);

    scratch.write_agentfile(&dir, &with_repo("ADD .\n"));
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(source_lines(&dir).is_empty());
    holds_the_lockfile(&scratch, &dir);
}

/// A build finds out that a source needs your git credentials only as it
/// makes the source's layer. One that fails there puts the lockfile back, and
/// one that goes on keeps no layer that it made before it found out.
// spec(Build): A layer that captures the lockfile, such as one from `ADD .`, holds it as the build leaves it, so the next build with nothing changed builds no layer again.
// spec(Sources): The lockfile records it, so a later build asks before it fetches.
#[test]
fn an_add_layer_holds_the_credentials_that_the_build_records() {
    let scratch = Scratch::new("add-lockfile-credentials");
    let remote = Remote::serve(&scratch, "secret", Access::Password(SIGNED_IN));
    credential_helper(&scratch);
    let url = &remote.url;
    let dir = scratch.project("notes", &with_repo(&format!("ADD .\nREPO {url}\n")));
    let path = dir.join("Agentfile.lock");
    let source = format!("SOURCE {url} HEAD refs/heads/main {}", remote.head());
    let pinned = fs::read_to_string(&path).unwrap();
    // Without its first line, so that a rewrite of any kind shows.
    let harness = common::locked_harness(&pinned);
    let unmarked = format!("{harness}\n{source}\n");
    fs::write(&path, &unmarked).unwrap();

    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let grant = format!("CREDENTIALS {url}\n");
    assert!(stderr(&output).contains(&grant), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), unmarked);

    let output = scratch.ap_granting(&dir, &["build"], &[], &grant);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!(
            "LOCK 1\n{harness}\n{}{source} credentials\n",
            common::os_line()
        )
    );
    let mut digests: Vec<String> = (scratch.agent("notes").layers.into_iter())
        .map(|layer| layer.digest)
        .collect();
    digests.sort();
    assert_eq!(scratch.layer_files(), digests);
    holds_the_lockfile(&scratch, &dir);
}

// spec(Build): Unless it is killed, a build or an update that fails keeps the OS image that the lockfile recorded.
#[test]
fn an_update_that_fails_as_it_makes_a_layer_keeps_the_locked_os_image() {
    let scratch = Scratch::new("os-kept");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let older = common::digest(b"an older OS image");
    let lock = fs::read_to_string(&path).unwrap();
    let lock = lock.replace(ap::fetch::os("minimal").sha256, &older);
    fs::write(&path, &lock).unwrap();
    // The harness layer is made from this file, which is checked only then.
    let harness = common::cached(&scratch.home, &common::digest(common::HARNESS));
    let good = fs::read(&harness).unwrap();
    fs::write(&harness, "another file").unwrap();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let file = harness.file_name().unwrap().to_str().unwrap();
    assert!(stderr(&output).contains(file), "{}", stderr(&output));
    assert_eq!(fs::read_to_string(&path).unwrap(), lock);

    fs::write(&harness, good).unwrap();
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        lock.replace(&older, ap::fetch::os("minimal").sha256)
    );
}

// spec(Build): When something else, such as a `git pull`, changes the lockfile after a build or an update wrote it, the build or update leaves that change in place if it fails.
#[cfg(target_os = "linux")]
#[test]
fn an_update_that_fails_keeps_a_lockfile_that_changed_meanwhile() {
    let scratch = Scratch::new("lock-changed-meanwhile");
    let agentfile = "AGENT claude:2.1.3\nOS minimal\n";
    scratch.build(&scratch.project("other", agentfile), &[]);
    let dir = scratch.project("notes", agentfile);
    let path = dir.join("Agentfile.lock");
    let pinned = ap::fetch::os("minimal").sha256;
    let locked = |image: &str| {
        let lock = fs::read_to_string(&path).unwrap();
        fs::write(&path, lock.replace(pinned, image)).unwrap();
    };
    locked(&common::digest(b"an older OS image"));

    // The update waits for this once it has made its layers, to keep them.
    let store = scratch.store().join("zstd-layers");
    let layers = fs::File::open(&store).unwrap();
    layers.lock().unwrap();
    let mut update = scratch.command(&dir, &["update"], &[], "");
    update.stdout(std::process::Stdio::piped());
    update.stderr(std::process::Stdio::piped());
    let mut update = update.spawn().unwrap();
    common::wait_until("ap update", || {
        update.try_wait().unwrap().is_some() || common::waits_for_a_lock(update.id(), Some(&store))
    });
    let written = fs::read_to_string(&path).unwrap();
    assert!(written.contains(pinned), "{written}");
    locked(&common::digest(b"a newer OS image"));
    let newer = fs::read_to_string(&path).unwrap();
    assert_ne!(newer, written);
    // Another directory's agent takes the name, so the update fails.
    let mut taken = scratch.agent("other");
    taken.name = "notes".to_string();
    scratch.agents().record(&taken, false).unwrap();
    drop(layers);

    let output = update.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(message.contains("agent notes was built from"), "{message}");
    assert_eq!(fs::read_to_string(&path).unwrap(), newer);
}

/// Runs `ap` with `command` in `dir`, and calls `meanwhile` while it waits for
/// your approval, once it has read the lockfile.
fn ap_while(scratch: &Scratch, dir: &Path, command: &str, meanwhile: impl FnOnce()) -> Output {
    let grants = fs::read(scratch.approval(dir, &[], "").unwrap()).unwrap();
    let gate = dir.with_added_extension("gate");
    common::mkfifo(&gate);
    let mut ap = scratch.ap_command(dir);
    ap.args([command, &format!("--approve={}", gate.display())]);
    ap.stdout(std::process::Stdio::piped());
    ap.stderr(std::process::Stdio::piped());
    let mut ap = common::Started(Some(ap.spawn().unwrap()));
    let opened = common::open_once_read(command, &gate, || ap.exited());
    if let Some(mut approval) = opened {
        meanwhile();
        approval.write_all(&grants).unwrap();
    }
    fs::remove_file(&gate).unwrap();
    ap.output()
}

// spec(Build): A build that writes the lockfile keeps or drops a line that a session added meanwhile by the same rule.
// spec(Build): A layer that captures the lockfile, such as one from `ADD .`, holds it as the build leaves it, so the next build with nothing changed builds no layer again.
#[test]
fn a_build_keeps_the_model_that_a_session_records_meanwhile() {
    let scratch = Scratch::new("lock-model-meanwhile");
    let remote = Remote::new(&scratch, "tools");
    let source = format!(
        "SOURCE {} HEAD refs/heads/main {}\n",
        remote.url,
        remote.head()
    );
    for (name, command, model, kept) in [
        ("kept", "build", "MODEL opus claude-opus-5-5\n", true),
        (
            "renamed",
            "build",
            "MODEL sonnet claude-sonnet-5-5\n",
            false,
        ),
        ("updated", "update", "MODEL opus claude-opus-5-5\n", false),
    ] {
        let dir = scratch.project(name, &with_repo("MODEL opus\nADD .\n"));
        scratch.build(&dir, &[]);
        let path = dir.join("Agentfile.lock");
        let lock = fs::read_to_string(&path).unwrap();
        let agentfile = with_repo(&format!("MODEL opus\nADD .\nREPO {}\n", remote.url));
        scratch.write_agentfile(&dir, &agentfile);
        let output = ap_while(&scratch, &dir, command, || {
            fs::write(&path, format!("{lock}{model}")).unwrap();
        });
        assert_eq!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        let model = if kept { model } else { "" };
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{lock}{source}{model}"),
            "{name}"
        );
        all_hits(&scratch, &dir);
    }
}

// spec(Build): A build or an update that has something to record fails, and leaves the lockfile as it is, when the harness, the OS image, or the sources in it changed since the command read it, unless they are now what the command would write.
#[test]
fn a_build_that_finds_other_pins_in_the_lockfile_leaves_them() {
    let scratch = Scratch::new("lock-pins-meanwhile");
    let remote = Remote::new(&scratch, "tools");
    let agentfile = with_repo(&format!("REPO {}\n", remote.url));
    let pinned = ap::fetch::os("minimal").sha256;
    let other = common::digest(b"another file");
    let commit = "0123456789012345678901234567890123456789";
    let source = format!("SOURCE {} HEAD refs/heads/main {commit}\n", remote.url);
    type Change<'a> = &'a dyn Fn(&str) -> Option<String>;
    let changes: [(&str, Change); 6] = [
        ("os", &|lock| Some(lock.replace(pinned, &other))),
        ("update", &|lock| Some(lock.replace(pinned, &other))),
        ("harness", &|lock| Some(lock.replace("2.1.3", "2.1.4"))),
        ("source", &|lock| Some(format!("{lock}{source}"))),
        ("conflict", &|lock| Some(format!("<<<<<<< HEAD\n{lock}"))),
        ("removed", &|_| None),
    ];
    for (name, change) in changes {
        let dir = scratch.project(name, &agentfile);
        let path = dir.join("Agentfile.lock");
        let changed = change(&fs::read_to_string(&path).unwrap());
        let command = if name == "update" { name } else { "build" };
        let output = ap_while(&scratch, &dir, command, || match &changed {
            Some(text) => fs::write(&path, text).unwrap(),
            None => fs::remove_file(&path).unwrap(),
        });
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{name}: {message}");
        let says = match name {
            "conflict" => "Agentfile.lock:1: unknown lockfile record `<<<<<<<`",
            _ => "Agentfile.lock: its pins changed while this ran",
        };
        assert!(message.contains(says), "{name}: {message}");
        assert_eq!(fs::read_to_string(&path).ok(), changed, "{name}");
        assert!(scratch.agents().get(name).unwrap().is_none(), "{name}");
    }

    // Another build of the same directory records the same pins.
    let dir = scratch.project("same", &agentfile);
    let output = ap_while(&scratch, &dir, "build", || {
        scratch.build(&dir, &[]);
    });
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(source_lines(&dir).len(), 1);
}

// spec(Build): Unless it is killed, a build or an update that fails keeps the OS image that the lockfile recorded.
#[test]
fn a_build_that_fails_after_it_pins_a_source_keeps_the_pin_but_no_os_image() {
    let scratch = Scratch::new("lock-source-kept");
    let remote = Remote::new(&scratch, "tools");
    let dir = scratch.project("notes", &with_repo(&format!("REPO {}\n", remote.url)));
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);
    fs::write(&path, format!("LOCK 1\n{harness}\n")).unwrap();
    let cached = common::cached(&scratch.home, &common::digest(common::HARNESS));
    fs::write(cached, "another file").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let source = format!(
        "SOURCE {} HEAD refs/heads/main {}",
        remote.url,
        remote.head()
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("LOCK 1\n{harness}\n{source}\n")
    );
}

// spec(Build): A build refuses a lockfile that records an OS image older than the oldest one `ap` builds with, and says to run `ap update`.
#[test]
fn a_locked_os_image_older_than_ap_builds_with_fails() {
    let scratch = Scratch::new("os-too-old");
    let dir = scratch.project("notes", "AGENT claude:2.1.3\nOS minimal\n");
    let path = dir.join("Agentfile.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let harness = common::locked_harness(&lock);
    // The store holds the old image, so only the check refuses it.
    let older = common::digest(b"an older OS image");
    common::seed_layer(&scratch.store(), &older);
    for version in ["13-ap.1", "12-ap.9", "trixie"] {
        let locked = format!("{harness}\nOS minimal {version} {older}\n");
        fs::write(&path, &locked).unwrap();
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(
            stderr(&output),
            format!(
                "Agentfile.lock: OS minimal {version} is older than {}, the oldest image \
                 `ap` builds with. Run `ap update` to lock the image `ap` pins\n",
                ap::lock::OsLayer::Minimal.oldest()
            )
        );
        assert!(scratch.agents().get("notes").unwrap().is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), locked);
    }

    // `ap update` locks the image `ap` pins.
    let output = scratch.ap(&dir, &["update"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("LOCK 1\n{harness}\n{}", common::os_line())
    );
}

/// An `OS` line holds a layer of the OS image, its version, and its digest.
/// A lock holds each layer once, and writes them lowest first. A layer is
/// downloaded from the release its version names, and one older than `ap`
/// builds with is refused.
#[test]
fn a_lock_reads_and_writes_the_os_image() {
    let text = common::os_lines(Os::Desktop);
    let expected = format!("LOCK 1\n{text}");
    let lock = ap::lock::Lock::read(&text).unwrap();
    assert_eq!(lock.text(), expected);
    assert_eq!(lock.os.len(), 4);
    for image in &lock.os {
        let pin = ap::fetch::os_on(Arch::X86_64, image.layer.name()).unwrap();
        assert_eq!(image.url(Arch::X86_64), pin.url);
        assert_eq!(image.sha256.x86_64.as_deref(), Some(pin.sha256));
        assert_eq!(image.unsupported(Arch::X86_64), None);
    }
    let reversed: String = text.lines().rev().map(|line| format!("{line}\n")).collect();
    assert_eq!(ap::lock::Lock::read(&reversed).unwrap().text(), expected);
    let sha256 = ap::fetch::os("minimal").sha256;
    for bad in [
        "OS minimal 13-ap.2\n".to_string(),
        "OS minimal 13-ap.2 abc\n".to_string(),
        format!("OS tiny 13-ap.2 {sha256}\n"),
        format!("OS minimal ../13 {sha256}\n"),
        format!("OS minimal 13-ap.2 {sha256} more\n"),
        format!("OS minimal 13-ap.2 {sha256} {sha256}\n"),
        format!("OS minimal 13-ap.2 x86_64 {sha256} x86_64 {sha256}\n"),
        format!("OS minimal 13-ap.2 x86_64 {sha256} arm64 -\n"),
        format!("OS minimal 13-ap.2 x86_64 {sha256} arm64\n"),
        format!("{text}{text}"),
        format!("OS standard 13-ap.1 {sha256}\nOS standard 13-ap.2 {sha256}\n"),
    ] {
        assert!(ap::lock::Lock::read(&bad).is_err(), "{bad}");
    }
    let old = ap::lock::Lock::read(&format!("OS compositor 13-ap.2 {sha256}\n")).unwrap();
    assert_eq!(
        old.os[0].unsupported(Arch::X86_64).unwrap(),
        "OS compositor 13-ap.2 is older than 13-ap.3, the oldest image `ap` builds with. \
         Run `ap update` to lock the image `ap` pins"
    );
}

/// A `SOURCE` line holds a repository, a ref, the full name of the ref it
/// resolved through or `-`, a commit, and `credentials` if it needed them.
#[test]
fn a_lock_reads_and_writes_a_source() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let text = format!(
        "LOCK 1\n\
         SOURCE https://localhost/a.git HEAD refs/heads/main {commit}\n\
         SOURCE https://localhost/b.git HEAD refs/heads/main {commit} credentials\n"
    );
    let lock = ap::lock::Lock::read(&text).unwrap();
    assert_eq!(lock.text(), text);
    let marked: Vec<bool> = lock.sources.iter().map(|it| it.credentials).collect();
    assert_eq!(marked, [false, true]);
    for bad in [
        "SOURCE https://localhost/a.git HEAD refs/heads/main\n".to_string(),
        "SOURCE https://localhost/a.git HEAD refs/heads/main abc\n".to_string(),
        format!("SOURCE https://localhost/a.git HEAD main {commit}\n"),
        format!("SOURCE https://localhost/a.git HEAD refs/heads/main {commit} history\n"),
        "SOURCE https://localhost/a.git HEAD refs/heads/main credentials\n".to_string(),
        format!("SOURCE https://localhost/a.git HEAD \"refs/heads/a b\" {commit}\n"),
        format!(
            "SOURCE https://localhost/a.git HEAD - {commit}\nSOURCE https://localhost/a.git HEAD - {commit}\n"
        ),
    ] {
        assert!(ap::lock::Lock::read(&bad).is_err(), "{bad}");
    }
}

// spec(`ap` implementation): **Lockfile writes.** `ap build`, `ap update`, and running sessions that record `MODEL` write `LOCK 1` as the first line of `Agentfile.lock`, convert headerless legacy lockfiles on a successful write without discarding valid pins, and refuse an unsupported `LOCK <n>`, unknown record, or malformed record before any resolution or replacement.
#[test]
fn lock_1_header_legacy_conversion_and_strict_pre_rewrite_refusal() {
    let scratch = Scratch::new("lock-1-build");
    let version = {
        let out = Command::new(env!("CARGO_BIN_EXE_ap"))
            .arg("--version")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // 1. Fresh `ap build` writes `LOCK 1` as the first line of `Agentfile.lock`.
    let remote = Remote::new(&scratch, "tools");
    let agentfile = format!(
        "AGENT claude:2.1.3\nOS minimal\nMODEL opus\nREPO {}\n",
        remote.url
    );
    let dir = scratch.project("notes", &agentfile);
    let lock_path = dir.join("Agentfile.lock");
    scratch.build(&dir, &[]);
    let built_lock = fs::read_to_string(&lock_path).unwrap();
    assert_eq!(
        built_lock.lines().next(),
        Some("LOCK 1"),
        "expected LOCK 1 header:\n{built_lock}"
    );
    assert!(built_lock.contains("HARNESS claude 2.1.3 "), "{built_lock}");
    assert!(built_lock.contains("OS minimal "), "{built_lock}");
    assert!(
        built_lock.contains(&format!("SOURCE {} ", remote.url)),
        "{built_lock}"
    );

    // Rebuilding an already-LOCK-1 lockfile with nothing changed does not rewrite it.
    let ino_before = fs::symlink_metadata(&lock_path).unwrap().ino();
    scratch.build(&dir, &[]);
    assert_eq!(fs::symlink_metadata(&lock_path).unwrap().ino(), ino_before);

    // 2. Legacy headerless lockfile with HARNESS, OS, SOURCE, and MODEL pins:
    // a failing build leaves it untouched, and a successful build converts it
    // to `LOCK 1` without re-resolving or discarding any valid pin.
    let legacy_body = built_lock.strip_prefix("LOCK 1\n").expect("LOCK 1 prefix");
    let legacy_with_model = format!("{legacy_body}MODEL opus claude-opus-5-5\n");
    fs::write(&lock_path, &legacy_with_model).unwrap();

    // Failing build (missing ADD source) must not convert or modify the legacy lockfile.
    let broken_agentfile = format!("{agentfile}ADD ./missing\n");
    fs::write(dir.join("Agentfile"), &broken_agentfile).unwrap();
    let ino_legacy = fs::symlink_metadata(&lock_path).unwrap().ino();
    let failed = scratch.ap(&dir, &["build"]);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&lock_path).unwrap(), legacy_with_model);
    assert_eq!(fs::symlink_metadata(&lock_path).unwrap().ino(), ino_legacy);

    // Restoring the valid Agentfile converts the legacy lockfile to `LOCK 1`
    // with zero remote requests and every pin preserved.
    fs::write(dir.join("Agentfile"), &agentfile).unwrap();
    let requests_before = remote.server.requests();
    let out = scratch.build(&dir, &[]);
    assert_eq!(
        remote.server.requests(),
        requests_before,
        "legacy conversion must reuse valid pins without re-resolving"
    );
    assert!(
        layer_lines(&out).iter().all(|(status, _)| status == "hit"),
        "expected all layer hits on legacy conversion:\n{out}"
    );
    assert_eq!(
        fs::read_to_string(&lock_path).unwrap(),
        format!("LOCK 1\n{legacy_with_model}")
    );

    // 3. `ap update` also keeps `LOCK 1` first (and converts legacy lockfiles).
    fs::write(&lock_path, &legacy_with_model).unwrap();
    let updated = scratch.ap(&dir, &["update"]);
    assert_eq!(updated.status.code(), Some(0), "{}", stderr(&updated));
    let after_update = fs::read_to_string(&lock_path).unwrap();
    assert_eq!(
        after_update.lines().next(),
        Some("LOCK 1"),
        "{after_update}"
    );
    assert!(!after_update.contains("MODEL "), "{after_update}");

    // 4. `ap build` and `ap update` refuse unsupported `LOCK <n>`, unknown
    // records, and malformed records BEFORE any resolution or file rewrite.
    let bad_cases = [
        (
            "lock-2",
            format!("LOCK 2\n{legacy_body}"),
            Some(("LOCK 2", "this lockfile format")),
        ),
        (
            "unknown-record",
            format!("LOCK 1\nFUTURE something\n{legacy_body}"),
            Some(("FUTURE", "this lockfile record")),
        ),
        ("lock-zero", format!("LOCK 0\n{legacy_body}"), None),
        (
            "lock-duplicate",
            format!("LOCK 1\nLOCK 1\n{legacy_body}"),
            None,
        ),
        ("lock-misplaced", format!("{legacy_body}LOCK 1\n"), None),
        (
            "malformed-source",
            "LOCK 1\nSOURCE broken\n".to_string(),
            None,
        ),
    ];

    for (label, contents, hint) in bad_cases {
        fs::write(&lock_path, &contents).unwrap();
        let inode = fs::symlink_metadata(&lock_path).unwrap().ino();
        let store_before = snapshot(&scratch.store());
        for cmd in ["build", "update"] {
            let reqs = remote.server.requests();
            let output = scratch.ap(&dir, &[cmd]);
            assert_eq!(output.status.code(), Some(1), "{label} {cmd}");
            assert_eq!(
                remote.server.requests(),
                reqs,
                "{label} {cmd}: resolved remote before refusing lockfile"
            );
            assert_eq!(
                snapshot(&scratch.store()),
                store_before,
                "{label} {cmd}: modified store before refusing lockfile"
            );
            assert_eq!(
                fs::read_to_string(&lock_path).unwrap(),
                contents,
                "{label} {cmd}: modified Agentfile.lock"
            );
            assert_eq!(
                fs::symlink_metadata(&lock_path).unwrap().ino(),
                inode,
                "{label} {cmd}: replaced Agentfile.lock"
            );
            let message = stderr(&output);
            match hint {
                Some((token, subject)) => {
                    assert!(message.contains(token), "{label} {cmd}: {message}");
                    assert!(message.contains(&version), "{label} {cmd}: {message}");
                    assert!(
                        message.contains(&format!("later `ap` may support {subject}")),
                        "{label} {cmd}: {message}"
                    );
                }
                None => {
                    assert!(
                        !message.contains(&version) && !message.contains("later `ap` may support"),
                        "{label} {cmd}: unexpected versioned hint in `{message}`"
                    );
                }
            }
        }
    }
}
