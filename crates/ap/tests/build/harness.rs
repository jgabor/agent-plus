use super::layers::harness_line;
use super::*;

use std::io::Write;
use std::process::Stdio;

#[test]
fn a_codex_older_than_the_adapter_configures_fails() {
    let scratch = Scratch::new("codex-too-old");
    // The lockfile pins the channel to 0.0.0.
    for (agent, version) in [("codex:0.136.0", "0.136.0"), ("codex:latest", "0.0.0")] {
        let dir = scratch.project("notes", &format!("AGENT {agent}\nOS minimal\n"));
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(
            stderr(&output),
            format!(
                "Agentfile:1: Codex {version} is older than 0.137.0, the oldest version `ap` configures\n"
            )
        );
    }
    assert!(scratch.agents().get("notes").unwrap().is_none());
}

#[test]
fn a_rebuild_reuses_the_locked_harness() {
    let scratch = Scratch::new("harness-rebuild");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    scratch.build(&dir, &[]);
    let before = scratch.agent("notes").layers;
    // The store has the layer, so the build doesn't need the cached file.
    fs::remove_file(common::cached(
        &scratch.home,
        &common::digest(common::HARNESS),
    ))
    .unwrap();
    let out = scratch.build(&dir, &[]);
    assert_eq!(harness_line(&out).0, "hit", "{out}");
    assert_eq!(scratch.agent("notes").layers, before);
}

#[test]
fn a_cached_harness_with_the_wrong_digest_is_refused() {
    let scratch = Scratch::new("harness-digest");
    let dir = scratch.project("notes", SIMPLE);
    fs::write(dir.join("data"), "one").unwrap();
    let path = common::cached(&scratch.home, &common::digest(common::HARNESS));
    fs::write(&path, "something else\n").unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:1: "), "{message}");
    assert!(
        message.contains(&common::digest(b"something else\n")),
        "{message}"
    );
    assert!(
        message.contains(&common::digest(common::HARNESS)),
        "{message}"
    );
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

#[test]
fn a_cached_harness_that_is_not_a_file_fails_without_waiting() {
    let scratch = Scratch::new("harness-fifo");
    let dir = scratch.project("notes", "AGENT claude\nOS minimal\n");
    let path = common::cached(&scratch.home, &common::digest(common::HARNESS));
    fs::remove_file(&path).unwrap();
    let made = Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(made.success());
    let mut child = scratch
        .ap_command(&dir)
        .arg("build")
        .arg(format!(
            "--approve={}",
            scratch.approval(&dir, &[], "").unwrap().display()
        ))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > std::time::Duration::from_secs(10) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("ap build waited on a FIFO in the download cache");
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "polls for the condition it waits for"
        )]
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    let mut message = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut message).unwrap();
    assert!(message.contains("isn't a file"), "{message}");
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
}

/// The path under which [`anthropic`] serves Claude Code's releases.
const RELEASES: &str = "/claude-code-releases";

/// The path [`anthropic`] serves Claude Code 2.1.311's binary at.
const CLAUDE_FILE: &str = match Arch::HOST {
    Arch::X86_64 => "/claude-code-releases/2.1.311/linux-x64/claude",
    Arch::Arm64 => "/claude-code-releases/2.1.311/linux-arm64/claude",
};

/// The digest that the publishers in these tests list for each file but the
/// one for this host, which their release has no such file for.
fn other_digest() -> String {
    "1".repeat(64)
}

/// What a lockfile's line records of a release in these tests, whose files
/// for this host have the digests `own`, or `-` for one that it lacks. The
/// release has the same files for the other architecture.
pub(super) fn listed(own: &str) -> String {
    let other = own.split(' ').map(|file| match file {
        "-" => file.to_string(),
        _ => other_digest(),
    });
    common::per_arch(own, &other.collect::<Vec<_>>().join(" "))
}

/// What a lockfile's line records for this host alone.
pub(super) fn own(files: &str) -> String {
    format!("{} {files}", Arch::HOST.name())
}

/// What Codex's releases call this host's architecture, and the other one.
const CODEX_ARCHES: [&str; 2] = match Arch::HOST {
    Arch::X86_64 => ["x86_64", "aarch64"],
    Arch::Arm64 => ["aarch64", "x86_64"],
};

/// What the releases of the other harnesses call them.
const ARCHES: [&str; 2] = match Arch::HOST {
    Arch::X86_64 => ["x64", "arm64"],
    Arch::Arm64 => ["arm64", "x64"],
};

/// A Claude Code manifest that gives `sha256` for this host's platform, as
/// Anthropic's does, with a different digest for the platforms around it.
fn manifest(version: &str, sha256: &str) -> Vec<u8> {
    let other = other_digest();
    let [arch, other_arch] = ARCHES;
    format!(
        r#"{{
  "version": "{version}",
  "platforms": {{
    "darwin-x64": {{ "binary": "claude", "checksum": "{other}", "size": 1 }},
    "linux-{arch}": {{
      "binary": "claude",
      "checksum": "{sha256}",
      "size": {}
    }},
    "linux-{other_arch}": {{ "binary": "claude", "checksum": "{other}", "size": 1 }},
    "linux-{arch}-musl": {{ "binary": "claude", "checksum": "{other}", "size": 1 }}
  }}
}}
"#,
        common::HARNESS.len()
    )
    .into_bytes()
}

/// Serves Claude Code 2.1.311 as Anthropic does, as its `stable` channel,
/// with a manifest that gives `sha256` for its file, [`common::HARNESS`].
pub(super) fn anthropic(sha256: &str) -> common::Server {
    anthropic_with(sha256, vec![common::ok(common::HARNESS)])
}

/// Serves Claude Code as [`anthropic`] does, with `harness` as the replies
/// to the binary's path, in turn.
fn anthropic_with(sha256: &str, harness: Vec<Vec<u8>>) -> common::Server {
    let manifest = manifest("2.1.311", sha256);
    common::Server::start(move |_| {
        let mut routes = vec![
            ("/claude-code-releases/stable", common::ok(b"2.1.311\n")),
            ("/claude-code-releases/latest", common::ok(b"2.1.311\n")),
            (
                "/claude-code-releases/2.1.311/manifest.json",
                common::ok(&manifest),
            ),
        ];
        for reply in harness {
            routes.push((CLAUDE_FILE, reply));
        }
        routes
    })
}

/// A project with no lockfile, and the download cache it builds with.
pub(super) struct Settling {
    scratch: Scratch,
    pub(super) dir: PathBuf,
    cache: PathBuf,
    /// The architecture of the guest that it settles for.
    pub(super) arch: Arch,
}

impl Settling {
    pub(super) fn new(name: &str, agentfile: &str) -> Settling {
        let scratch = Scratch::new(name);
        let dir = scratch.project("notes", agentfile);
        fs::remove_file(dir.join("Agentfile.lock")).unwrap();
        let cache = scratch.home.join(".cache/ap");
        fs::remove_dir_all(&cache).unwrap();
        Settling {
            scratch,
            dir,
            cache,
            arch: Arch::HOST,
        }
    }

    /// Settles the harness the Agentfile names against `server`, from the
    /// lockfile on disk, and writes a lock that changed, as `ap build` does
    /// after approval.
    pub(super) fn settle(&self, server: &common::Server) -> std::io::Result<bool> {
        self.settle_with(server, false, false)
    }

    /// Settles as `ap update` does, once it forgets what it resolves again.
    pub(super) fn update(&self, server: &common::Server) -> std::io::Result<bool> {
        self.settle_with(server, false, true)
    }

    /// Settles as [`Settling::settle`] does, when the store has the harness
    /// layer if `stored`, and as [`Settling::update`] does if `update`.
    pub(super) fn settle_with(
        &self,
        server: &common::Server,
        stored: bool,
        update: bool,
    ) -> std::io::Result<bool> {
        let source = fs::read_to_string(self.dir.join("Agentfile")).unwrap();
        let instructions = agentfile::parse(&source).unwrap();
        let settings = agentfile::Settings::read(&instructions).unwrap();
        let agent = settings.agent;
        let path = self.dir.join("Agentfile.lock");
        let mut lock = match fs::read_to_string(&path) {
            Ok(text) => ap::lock::Lock::read(&text).unwrap(),
            Err(_) => ap::lock::Lock::default(),
        };
        if update {
            lock.forget(&agent);
        } else {
            lock.retain_model(agent.harness, settings.model.as_deref());
        }
        let changed = ap::lock::settle(
            &mut lock,
            &agent,
            &common::trusting_client(),
            &ap::lock::Origins {
                arch: self.arch,
                claude: &server.url(RELEASES),
                codex_api: &server.url(CODEX_API),
                codex: &server.url(CODEX),
                antigravity_api: &server.url(ANTIGRAVITY_API),
                antigravity: &server.url(ANTIGRAVITY),
                opencode_api: &server.url(OPENCODE_API),
                opencode: &server.url(OPENCODE),
            },
            &self.cache,
            |_| stored,
        )?;
        if changed {
            ap::lock::write(&path, &lock.text())?;
        }
        Ok(changed)
    }

    pub(super) fn lockfile(&self) -> Option<String> {
        fs::read_to_string(self.dir.join("Agentfile.lock")).ok()
    }

    /// The files in the download cache, by name.
    pub(super) fn cached(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.cache) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    pub(super) fn paths(server: &common::Server) -> Vec<String> {
        server.paths.lock().unwrap().clone()
    }
}

// spec(Build): **Lockfile.** `ap build` writes `Agentfile.lock` next to the Agentfile.
// spec(Build): It records the resolved harness version and digest, the OS image digest, the commit for every source, and the digest of every file `ap` downloads.
// spec(AGENT): **Redistribution.** `ap` downloads each proprietary harness from its vendor on your machine during the build, verifies it against the lockfile, and never redistributes it.
// spec(AGENT): | `claude` | Claude Code |
// spec(AGENT): `<version>` is an exact version or a channel the harness publishes, such as `latest` or `stable`.
#[test]
fn claude_stable_resolves_downloads_and_writes_the_lock() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-stable", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
            CLAUDE_FILE,
        ]
    );
    assert_eq!(settling.cached(), [digest.as_str()]);
    assert_eq!(
        fs::read(settling.cache.join(&digest)).unwrap(),
        common::HARNESS
    );
    // The build takes the harness from the cache, through the lock.
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.311\n"), "{out}");
}

#[test]
fn a_rebuild_reuses_the_lock_and_downloads_nothing() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-reuse", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    let lock = settling.lockfile().unwrap();
    let requests = server.requests();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), requests);
    assert_eq!(settling.lockfile().unwrap(), lock);
}

#[test]
fn a_download_with_the_wrong_digest_stores_nothing_and_writes_no_lock() {
    let server = anthropic(&common::digest(b"another file"));
    let settling = Settling::new("settle-digest", "AGENT claude:stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(common::HARNESS)), "{error}");
    assert!(error.contains("claude:2.1.311"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
#[test]
fn a_download_the_server_ends_early_starts_over() {
    let digest = common::digest(common::HARNESS);
    let early = common::ends_early(common::HARNESS);
    let server = anthropic_with(&digest, vec![early, common::ok(common::HARNESS)]);
    let settling = Settling::new("settle-early", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
            CLAUDE_FILE,
            CLAUDE_FILE,
        ]
    );
    assert_eq!(
        settling.cached(),
        [digest.as_str()],
        "no partial file remains"
    );
    assert_eq!(
        fs::read(settling.cache.join(&digest)).unwrap(),
        common::HARNESS
    );
}

// spec(Build): When the connection ends before a download is complete, or a server answers with status 618, which GitHub sends for a download link that has expired, `ap` starts the download over from its first URL and its first byte, at most 3 more times.
// spec(Build): If the last try fails too, the error is that try's, and says so when the link expired.
#[test]
fn a_download_that_always_ends_early_fails_after_4_tries() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic_with(&digest, vec![common::ends_early(common::HARNESS)]);
    let settling = Settling::new("settle-always-early", "AGENT claude:stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert_eq!(
        error,
        "downloading `AGENT claude:2.1.311`: the download ended early"
    );
    let paths = Settling::paths(&server);
    assert_eq!(paths[2..], [CLAUDE_FILE; 4]);
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

// spec(AGENT): Without a version, `ap` uses `latest`.
// spec(AGENT): `<version>` is an exact version or a channel the harness publishes, such as `latest` or `stable`.
#[test]
fn claude_without_a_version_resolves_latest() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-latest", "AGENT claude\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(Settling::paths(&server)[0], "/claude-code-releases/latest");
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

// spec(AGENT): `<version>` is an exact version or a channel the harness publishes, such as `latest` or `stable`.
#[test]
fn an_exact_version_resolves_without_a_channel() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-exact", "AGENT claude:2.1.311\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        ["/claude-code-releases/2.1.311/manifest.json", CLAUDE_FILE,]
    );
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

// spec(Run): **Updates.** The harness version changes only through the Agentfile and the lockfile.
#[test]
fn the_harness_version_moves_only_with_the_agentfile_or_the_lockfile() {
    let digest = common::digest(common::HARNESS);
    let settling = Settling::new("settle-moves", "AGENT claude\nOS minimal\n");
    let harness = || common::locked_harness(&settling.lockfile().unwrap()).to_string();
    assert!(settling.settle(&anthropic(&digest)).unwrap());
    let locked = format!("HARNESS claude 2.1.311 {}", listed(&digest));
    assert_eq!(harness(), locked);

    // Anthropic offers a newer version, and the build keeps the locked one.
    const NEWER: &[u8] = b"#!/bin/sh\necho a newer harness\n";
    let newer = common::digest(NEWER);
    let manifests = [manifest("2.1.311", &digest), manifest("2.1.312", &newer)];
    let newer_file: &'static str = CLAUDE_FILE.replace("2.1.311", "2.1.312").leak();
    let server = common::Server::start(move |_| {
        vec![
            ("/claude-code-releases/latest", common::ok(b"2.1.312\n")),
            (
                "/claude-code-releases/2.1.311/manifest.json",
                common::ok(&manifests[0]),
            ),
            (
                "/claude-code-releases/2.1.312/manifest.json",
                common::ok(&manifests[1]),
            ),
            (newer_file, common::ok(NEWER)),
        ]
    });
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), 0);
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.311\n"), "{out}");
    assert_eq!(harness(), locked);

    // `ap update` writes the lockfile again, with the newer version.
    assert!(settling.update(&server).unwrap());
    assert_eq!(
        harness(),
        format!("HARNESS claude 2.1.312 {}", listed(&newer))
    );
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.312\n"), "{out}");

    // So does a change to the `AGENT` line.
    let agentfile = "AGENT claude:2.1.311\nOS minimal\n";
    fs::write(settling.dir.join("Agentfile"), agentfile).unwrap();
    assert!(settling.settle(&server).unwrap());
    assert_eq!(harness(), locked);
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT claude:2.1.311\n"), "{out}");
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/latest",
            "/claude-code-releases/2.1.312/manifest.json",
            newer_file,
            "/claude-code-releases/2.1.311/manifest.json",
        ]
    );
}

#[test]
fn a_locked_harness_missing_from_the_cache_is_downloaded_by_its_lock() {
    let digest = common::digest(common::HARNESS);
    // The manifest disagrees with the lock, and the lock wins.
    let server = anthropic(&common::digest(b"another file"));
    let settling = Settling::new("settle-uncached", "AGENT claude:stable\nOS minimal\n");
    let lock = format!("HARNESS claude 2.1.311 {}\n", listed(&digest));
    fs::write(settling.dir.join("Agentfile.lock"), &lock).unwrap();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(Settling::paths(&server), [CLAUDE_FILE]);
    assert_eq!(settling.cached(), [digest]);
    assert_eq!(settling.lockfile().unwrap(), lock);
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
fn a_harness_layer_in_the_store_is_not_downloaded_again() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-stored", "AGENT claude:stable\nOS minimal\n");
    assert!(settling.settle_with(&server, true, false).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
        ]
    );
    assert!(settling.cached().is_empty());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS claude 2.1.311 {}\n", listed(&digest))
    );
}

#[test]
fn a_cached_file_with_the_wrong_digest_writes_no_lock() {
    let digest = common::digest(common::HARNESS);
    let server = anthropic(&digest);
    let settling = Settling::new("settle-corrupt", "AGENT claude:stable\nOS minimal\n");
    fs::create_dir_all(&settling.cache).unwrap();
    fs::write(settling.cache.join(&digest), "something else\n").unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(
        error.contains(&common::digest(b"something else\n")),
        "{error}"
    );
    assert_eq!(settling.lockfile(), None);
    assert_eq!(
        Settling::paths(&server),
        [
            "/claude-code-releases/stable",
            "/claude-code-releases/2.1.311/manifest.json",
        ]
    );
}

#[test]
fn a_channel_anthropic_does_not_publish_fails_and_writes_no_lock() {
    let server = anthropic(&common::digest(common::HARNESS));
    let settling = Settling::new("settle-unknown", "AGENT claude:beta\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("claude:beta"), "{error}");
    assert!(error.contains("404"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty());
}

#[test]
fn a_version_that_is_not_one_path_segment_is_refused() {
    let server = anthropic(&common::digest(common::HARNESS));
    let settling = Settling::new("settle-path", "AGENT claude:../stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("isn't a version"), "{error}");
    assert_eq!(server.requests(), 0);
    assert_eq!(settling.lockfile(), None);
}

/// The path under which [`openai`] serves Codex's releases in GitHub's API.
const CODEX_API: &str = "/repos/openai/codex";

/// The path under which [`openai`] serves Codex's files.
const CODEX: &str = "/openai/codex";

/// The path of Codex 0.169.0's file, under [`CODEX`].
const CODEX_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-x86_64-unknown-linux-musl.zst"
    }
    Arch::Arm64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-aarch64-unknown-linux-musl.zst"
    }
};

/// A GitHub release of Codex, as its API sends one, whose Linux asset for
/// this host has the digest `sha256`, with other assets around it.
fn release(tag: &str, sha256: &str) -> Vec<u8> {
    let [arch, other_arch] = CODEX_ARCHES;
    let other = other_digest();
    format!(
        r#"{{"tag_name":"{tag}","name":"0.169.0","body":"Fixes \"codex-{arch}-unknown-linux-musl.zst\"","assets":[
{{"name":"codex-{arch}-unknown-linux-musl.tar.gz","uploader":{{"login":"x"}},"size":1,"digest":"sha256:{other}"}},
{{"name":"codex-{arch}-unknown-linux-musl.zst","uploader":{{"login":"x"}},"size":1,"digest":"sha256:{sha256}"}},
{{"name":"codex-{other_arch}-unknown-linux-musl.zst","uploader":{{"login":"x"}},"size":1,"digest":"sha256:{other}"}}
]}}"#
    )
    .into_bytes()
}

/// `release`, with the asset that `name` gives for each architecture: this
/// host's has the digest `sha256`.
fn with_asset(release: Vec<u8>, name: &str, sha256: &str) -> Vec<u8> {
    let assets: String = [sha256, &other_digest()]
        .iter()
        .zip(CODEX_ARCHES)
        .map(|(digest, arch)| {
            format!(
                r#"{{"name":"{name}-{arch}-unknown-linux-musl.zst","size":1,"digest":"sha256:{digest}"}},"#
            )
        })
        .collect();
    let release = String::from_utf8(release).unwrap();
    release
        .replacen("\"assets\":[\n", &format!("\"assets\":[\n{assets}\n"), 1)
        .into_bytes()
}

/// Serves Codex 0.169.0 as GitHub does, as its latest release, with `file`
/// as its Linux asset for this host and `release` as what the API says of it.
fn openai_with(file: Vec<u8>, release: Vec<u8>) -> common::Server {
    common::Server::start(move |_| {
        vec![
            ("/repos/openai/codex/releases/latest", common::ok(&release)),
            (
                "/repos/openai/codex/releases/tags/rust-v0.169.0",
                common::ok(&release),
            ),
            (CODEX_FILE, common::ok(&file)),
        ]
    })
}

/// Serves Codex 0.169.0 as GitHub does, with [`common::codex_file`] as its
/// Linux asset for this host, which the API gives the digest `sha256`.
fn openai(sha256: &str) -> common::Server {
    openai_with(common::codex_file(), release("rust-v0.169.0", sha256))
}

/// The path of Codex 0.169.0's code-mode host, under [`CODEX`].
const HOST_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-x86_64-unknown-linux-musl.zst"
    }
    Arch::Arm64 => {
        "/openai/codex/releases/download/rust-v0.169.0/codex-code-mode-host-aarch64-unknown-linux-musl.zst"
    }
};

/// The code-mode host the tests lock, and the file Codex's release ships
/// it in: one zstd frame.
const HOST: &[u8] = b"#!/bin/sh\necho a code-mode host\n";
fn host_file() -> Vec<u8> {
    store::compress(HOST, 3)
}

/// [`release`], with a code-mode host whose asset has the digest `host`.
fn release_with_host(sha256: &str, host: &str) -> Vec<u8> {
    with_asset(
        release("rust-v0.169.0", sha256),
        "codex-code-mode-host",
        host,
    )
}

/// Serves Codex 0.169.0 as [`openai`] does, with [`host_file`] as its
/// code-mode host, which the API gives the digest `host`.
fn openai_with_host(host: &str) -> common::Server {
    openai_with_companions(host, None)
}

/// The path of Codex 0.169.0's bubblewrap, under [`CODEX`].
const BWRAP_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/openai/codex/releases/download/rust-v0.169.0/bwrap-x86_64-unknown-linux-musl.zst"
    }
    Arch::Arm64 => {
        "/openai/codex/releases/download/rust-v0.169.0/bwrap-aarch64-unknown-linux-musl.zst"
    }
};

/// The bubblewrap the tests lock, and the file Codex's release ships it in:
/// one zstd frame.
const BWRAP: &[u8] = b"#!/bin/sh\necho a bubblewrap\n";
fn bwrap_file() -> Vec<u8> {
    store::compress(BWRAP, 3)
}

/// Serves Codex 0.169.0 as [`openai_with_host`] does, and if `bwrap` names
/// a digest, with [`bwrap_file`] as its bubblewrap, which the API gives that
/// digest.
fn openai_with_companions(host: &str, bwrap: Option<&str>) -> common::Server {
    let mut release = release_with_host(&common::digest(&common::codex_file()), host);
    if let Some(bwrap) = bwrap {
        release = with_asset(release, "bwrap", bwrap);
    }
    let (file, host, bwrap) = (common::codex_file(), host_file(), bwrap_file());
    common::Server::start(move |_| {
        vec![
            ("/repos/openai/codex/releases/latest", common::ok(&release)),
            (
                "/repos/openai/codex/releases/tags/rust-v0.169.0",
                common::ok(&release),
            ),
            (CODEX_FILE, common::ok(&file)),
            (HOST_FILE, common::ok(&host)),
            (BWRAP_FILE, common::ok(&bwrap)),
        ]
    })
}

// spec(AGENT under Codex): A Codex release that publishes bubblewrap, which Codex's sandbox runs commands in, has it installed where Codex looks for its own, and the lockfile records its digest.
#[test]
fn a_codex_release_with_bubblewrap_locks_downloads_and_installs_it() {
    let digest = common::digest(&common::codex_file());
    let (host, bwrap) = (common::digest(&host_file()), common::digest(&bwrap_file()));
    let server = openai_with_companions(&host, Some(&bwrap));
    let settling = Settling::new("settle-codex-bwrap", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} {bwrap}"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/latest",
            CODEX_FILE,
            HOST_FILE,
            BWRAP_FILE
        ]
    );
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT codex:0.169.0\n"), "{out}");
    let layers = settling.scratch.agent("notes").layers;
    let image = Layers::new(settling.scratch.store())
        .get(&layers[1].digest)
        .unwrap();
    assert!(holds(&image, std::str::from_utf8(BWRAP).unwrap()));
    assert!(holds(&image, "codex-resources"));
    assert!(holds(&image, "bwrap"));
    assert_eq!(
        ap::adapter::codex::BWRAP,
        "/usr/local/bin/codex-resources/bwrap"
    );
}

#[test]
fn bubblewrap_with_the_wrong_digest_is_not_stored_and_writes_no_lock() {
    let host = common::digest(&host_file());
    let server = openai_with_companions(&host, Some(&common::digest(b"another bwrap")));
    let settling = Settling::new("settle-codex-bwrap-digest", "AGENT codex\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(&bwrap_file())), "{error}");
    assert!(
        error.contains("bubblewrap of `AGENT codex:0.169.0`"),
        "{error}"
    );
    assert_eq!(settling.lockfile(), None);
    let mut cached = [common::digest(&common::codex_file()), host];
    cached.sort();
    assert_eq!(settling.cached(), cached);
}

// spec(AGENT under Codex): A lockfile from before `ap` recorded bubblewrap resolves the Codex version it locks again.
#[test]
fn a_codex_lock_from_before_bubblewrap_resolves_its_version_again_and_gets_it() {
    let digest = common::digest(&common::codex_file());
    let (host, bwrap) = (common::digest(&host_file()), common::digest(&bwrap_file()));
    let server = openai_with_companions(&host, Some(&bwrap));
    let settling = Settling::new("settle-codex-old-bwrap", "AGENT codex\nOS minimal\n");
    let old = format!(
        "HARNESS codex 0.169.0 {}\n",
        own(&format!("{digest} {host}"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} {bwrap}"))
        )
    );
    assert_eq!(
        Settling::paths(&server)[0],
        "/repos/openai/codex/releases/tags/rust-v0.169.0"
    );
    // A lock whose Codex digest GitHub no longer gives fails, and says
    // what the lock lacks.
    let settling = Settling::new("settle-codex-old-bwrap-digest", "AGENT codex\nOS minimal\n");
    let locked = common::digest(b"another codex");
    let old = format!(
        "HARNESS codex 0.169.0 {}\n",
        own(&format!("{locked} {host}"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&locked), "{error}");
    assert!(
        error.contains("doesn't record bubblewrap of `AGENT codex:0.169.0`"),
        "{error}"
    );
    assert_eq!(settling.lockfile().unwrap(), old);
    // So does a lock whose code-mode host GitHub now gives another digest,
    // or none.
    for (name, recorded) in [
        (
            "settle-codex-old-bwrap-host",
            common::digest(b"another host"),
        ),
        ("settle-codex-old-bwrap-none", "-".to_string()),
    ] {
        let settling = Settling::new(name, "AGENT codex\nOS minimal\n");
        let old = format!(
            "HARNESS codex 0.169.0 {}\n",
            own(&format!("{digest} {recorded}"))
        );
        fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
        let error = settling.settle(&server).unwrap_err().to_string();
        assert!(error.contains("its code-mode host the digest"), "{error}");
        assert!(error.contains(&format!("not the {recorded} ")), "{error}");
        assert_eq!(settling.lockfile().unwrap(), old, "{name}");
        assert!(settling.cached().is_empty(), "{:?}", settling.cached());
    }
}

// spec(AGENT under Codex): A Codex release that publishes a code-mode host, which Codex runs its tools through, has it installed beside Codex, and the lockfile records its digest.
#[test]
fn a_codex_release_with_a_code_mode_host_locks_downloads_and_installs_it() {
    let digest = common::digest(&common::codex_file());
    let host = common::digest(&host_file());
    let server = openai_with_host(&host);
    let settling = Settling::new("settle-codex-host", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} -"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        ["/repos/openai/codex/releases/latest", CODEX_FILE, HOST_FILE]
    );
    let mut cached = [digest.clone(), host.clone()];
    cached.sort();
    assert_eq!(settling.cached(), cached);
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT codex:0.169.0\n"), "{out}");
    let layers = settling.scratch.agent("notes").layers;
    let image = Layers::new(settling.scratch.store())
        .get(&layers[1].digest)
        .unwrap();
    assert!(holds(&image, std::str::from_utf8(common::HARNESS).unwrap()));
    assert!(holds(&image, std::str::from_utf8(HOST).unwrap()));
    assert!(holds(&image, "codex-code-mode-host"));
    // A rebuild takes both from the cache, and one that lacks the host
    // downloads only the host.
    fs::remove_file(settling.cache.join(&host)).unwrap();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(Settling::paths(&server)[3..], [HOST_FILE]);
}

#[test]
fn a_code_mode_host_with_the_wrong_digest_is_not_stored_and_writes_no_lock() {
    let wrong = common::digest(b"another host");
    let server = openai_with_host(&wrong);
    let settling = Settling::new("settle-codex-host-digest", "AGENT codex\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(&host_file())), "{error}");
    assert!(error.contains("code-mode host"), "{error}");
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert_eq!(settling.cached(), [common::digest(&common::codex_file())]);
}

#[test]
fn a_build_whose_cached_code_mode_host_has_another_digest_fails() {
    let host = common::digest(&host_file());
    let server = openai_with_host(&host);
    let settling = Settling::new("build-codex-host-digest", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    fs::write(
        settling.cache.join(&host),
        store::compress(b"another host", 3),
    )
    .unwrap();
    let output = settling.scratch.ap(&settling.dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:1: "), "{message}");
    assert!(message.contains(&host), "{message}");
    assert!(settling.scratch.agents().list().unwrap().agents.is_empty());
}

// spec(AGENT under Codex): A lockfile from before `ap` recorded the host resolves the Codex version it locks again.
#[test]
fn an_old_codex_lock_resolves_its_version_again_and_gets_the_host() {
    let digest = common::digest(&common::codex_file());
    let host = common::digest(&host_file());
    let server = openai_with_host(&host);
    // `AGENT codex` names the channel, but the lock's own version resolves.
    let settling = Settling::new("settle-codex-old", "AGENT codex\nOS minimal\n");
    let old = format!("HARNESS codex 0.169.0 {}\n", own(&digest));
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} {host} -"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/tags/rust-v0.169.0",
            CODEX_FILE,
            HOST_FILE
        ]
    );
    // A lock that records the release publishes no host resolves nothing
    // again.
    let settling = Settling::new("settle-codex-none", "AGENT codex\nOS minimal\n");
    let none = format!(
        "HARNESS codex 0.169.0 {}\n",
        listed(&format!("{digest} - -"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &none).unwrap();
    let requests = server.requests();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), requests + 1);
    assert_eq!(Settling::paths(&server).last().unwrap(), CODEX_FILE);
    assert_eq!(settling.lockfile().unwrap(), none);
}

#[test]
fn an_old_codex_lock_whose_digest_github_no_longer_gives_fails() {
    let server = openai_with_host(&common::digest(&host_file()));
    let settling = Settling::new("settle-codex-old-digest", "AGENT codex\nOS minimal\n");
    let locked = common::digest(b"another codex");
    let old = format!("HARNESS codex 0.169.0 {}\n", own(&locked));
    fs::write(settling.dir.join("Agentfile.lock"), &old).unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&locked), "{error}");
    assert!(
        error.contains("code-mode host of `AGENT codex:0.169.0`"),
        "{error}"
    );
    assert_eq!(
        Settling::paths(&server),
        ["/repos/openai/codex/releases/tags/rust-v0.169.0"]
    );
    assert_eq!(settling.lockfile().unwrap(), old);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn a_code_mode_host_asset_without_a_digest_writes_no_lock() {
    let digest = common::digest(&common::codex_file());
    let release = String::from_utf8(release_with_host(&digest, "00ff")).unwrap();
    let release = release.replace(",\"digest\":\"sha256:00ff\"", "");
    let server = openai_with(common::codex_file(), release.into_bytes());
    let settling = Settling::new("settle-codex-host-none", "AGENT codex\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("codex-code-mode-host"), "{error}");
    assert_eq!(server.requests(), 1);
    assert_eq!(settling.lockfile(), None);
}

// spec(Build): **Lockfile.** `ap build` writes `Agentfile.lock` next to the Agentfile.
// spec(Build): It records the resolved harness version and digest, the OS image digest, the commit for every source, and the digest of every file `ap` downloads.
// spec(AGENT): | `codex` | OpenAI Codex CLI |
// spec(AGENT): Open-source harnesses, such as Codex, ship inside images as-is.
// spec(Build): Apart from the harness's own program, a file that a release publishes for neither architecture, such as bubblewrap in an older Codex release, needs no digest.
#[test]
fn codex_latest_resolves_downloads_and_writes_the_lock() {
    let file = common::codex_file();
    let digest = common::digest(&file);
    let server = openai(&digest);
    let settling = Settling::new("settle-codex", "AGENT codex:latest\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
    assert_eq!(
        Settling::paths(&server),
        ["/repos/openai/codex/releases/latest", CODEX_FILE]
    );
    assert_eq!(settling.cached(), [digest.as_str()]);
    assert_eq!(fs::read(settling.cache.join(&digest)).unwrap(), file);
    // The build takes the file from the cache, through the lock, and puts
    // the binary it holds where the adapter starts it.
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT codex:0.169.0\n"), "{out}");
    let layer = layer_image(&settling.scratch, "notes", "AGENT codex:0.169.0");
    let (entries, _) = common::erofs::read_image(&layer);
    assert_eq!(
        entries.get("/usr/local/bin/codex"),
        Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
    );
}

// spec(AGENT): Without a version, `ap` uses `latest`.
#[test]
fn codex_without_a_version_resolves_latest() {
    let digest = common::digest(&common::codex_file());
    let server = openai(&digest);
    let settling = Settling::new("settle-codex-bare", "AGENT codex\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server)[0],
        "/repos/openai/codex/releases/latest"
    );
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

#[test]
fn a_codex_rebuild_reuses_the_lock_and_downloads_nothing() {
    let server = openai(&common::digest(&common::codex_file()));
    let settling = Settling::new("settle-codex-reuse", "AGENT codex:latest\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    let lock = settling.lockfile().unwrap();
    let requests = server.requests();
    assert!(!settling.settle(&server).unwrap());
    assert_eq!(server.requests(), requests);
    assert_eq!(settling.lockfile().unwrap(), lock);
}

// spec(Build): A kernel, OS, or harness layer is downloaded once, however many agents use it.
#[test]
fn a_codex_file_in_the_cache_or_store_is_not_downloaded_again() {
    let digest = common::digest(&common::codex_file());
    let server = openai(&digest);
    let first = Settling::new("settle-codex-once", "AGENT codex:latest\nOS minimal\n");
    assert!(first.settle(&server).unwrap());
    // A second project resolves the same release, and the cache has its file.
    let second = first
        .scratch
        .project("two", "AGENT codex:latest\nOS minimal\n");
    let source = fs::read_to_string(second.join("Agentfile")).unwrap();
    let instructions = agentfile::parse(&source).unwrap();
    let agent = agentfile::Settings::read(&instructions).unwrap().agent;
    let origins = ap::lock::Origins {
        arch: Arch::HOST,
        claude: &server.url(RELEASES),
        codex_api: &server.url(CODEX_API),
        codex: &server.url(CODEX),
        antigravity_api: &server.url(ANTIGRAVITY_API),
        antigravity: &server.url(ANTIGRAVITY),
        opencode_api: &server.url(OPENCODE_API),
        opencode: &server.url(OPENCODE),
    };
    let mut lock = ap::lock::Lock::default();
    let client = common::trusting_client();
    assert!(
        ap::lock::settle(&mut lock, &agent, &client, &origins, &first.cache, |_| {
            false
        })
        .unwrap()
    );
    // And one whose store has the harness layer needs no cached file.
    let third = Settling::new("settle-codex-stored", "AGENT codex:latest\nOS minimal\n");
    assert!(third.settle_with(&server, true, false).unwrap());
    assert!(third.cached().is_empty());
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/latest",
            CODEX_FILE,
            "/repos/openai/codex/releases/latest",
            "/repos/openai/codex/releases/latest",
        ]
    );
    assert_eq!(
        lock.text(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

#[test]
fn a_codex_download_with_the_wrong_digest_stores_nothing_and_writes_no_lock() {
    let server = openai(&common::digest(b"another file"));
    let settling = Settling::new("settle-codex-digest", "AGENT codex:latest\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(
        error.contains(&common::digest(&common::codex_file())),
        "{error}"
    );
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn a_codex_download_that_does_not_match_the_lock_stores_nothing() {
    let server = openai_with(b"another file".to_vec(), Vec::new());
    let settling = Settling::new("settle-codex-locked", "AGENT codex:latest\nOS minimal\n");
    let digest = common::digest(&common::codex_file());
    let lock = format!(
        "HARNESS codex 0.169.0 {}\n",
        listed(&format!("{digest} - -"))
    );
    fs::write(settling.dir.join("Agentfile.lock"), &lock).unwrap();
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&common::digest(b"another file")), "{error}");
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert_eq!(Settling::paths(&server), [CODEX_FILE]);
    assert_eq!(settling.lockfile().unwrap(), lock);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn a_codex_download_that_fails_stores_nothing_and_writes_no_lock() {
    let digest = common::digest(&common::codex_file());
    let release = release("rust-v0.169.0", &digest);
    let server = common::Server::start(move |_| {
        vec![("/repos/openai/codex/releases/latest", common::ok(&release))]
    });
    let settling = Settling::new("settle-codex-404", "AGENT codex:latest\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("codex:0.169.0"), "{error}");
    assert!(error.contains("404"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

#[test]
fn an_exact_codex_version_resolves_its_own_release() {
    let digest = common::digest(&common::codex_file());
    let server = openai(&digest);
    let settling = Settling::new("settle-codex-exact", "AGENT codex:0.169.0\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/openai/codex/releases/tags/rust-v0.169.0",
            CODEX_FILE
        ]
    );
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

const ANTIGRAVITY_API: &str = "/repos/google-antigravity/antigravity-cli";
const ANTIGRAVITY: &str = "/google-antigravity/antigravity-cli";
const ANTIGRAVITY_FILE: &str = match Arch::HOST {
    Arch::X86_64 => {
        "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_x64.tar.gz"
    }
    Arch::Arm64 => {
        "/google-antigravity/antigravity-cli/releases/download/1.5.30/agy_cli_linux_arm64.tar.gz"
    }
};

/// Builds a real `.tar.gz` archive via `tar` (the reference oracle) holding
/// `entries`, each `(relative_path, content)`, keeping all scratch files
/// inside `CARGO_TARGET_TMPDIR`.
fn oracle_targz(name: &str, entries: &[(&str, &[u8])], extra_args: &[&str]) -> Vec<u8> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ap-targz-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    let mut names = Vec::new();
    for (path, content) in entries {
        let full = src.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, content).unwrap();
        names.push(*path);
    }
    let out = dir.join("archive.tar.gz");
    let status = Command::new("tar")
        .args(extra_args)
        .arg("-czf")
        .arg(&out)
        .arg("-C")
        .arg(&src)
        .args(&names)
        .status()
        .unwrap();
    assert!(status.success(), "tar failed: {status}");
    let bytes = fs::read(&out).unwrap();
    let _ = fs::remove_dir_all(&dir);
    bytes
}

/// Serves the GitHub release tagged `tag`, at the paths `latest` and `exact`,
/// and its Linux file for this host, `archive`, at `file`. The release lists
/// `sha256` as that file's digest, after a musl file with another, and before
/// the other architecture's.
fn one_release(
    [latest, exact, file]: [&'static str; 3],
    tag: &str,
    archive: &[u8],
    sha256: &str,
) -> common::Server {
    let name = file.rsplit('/').next().unwrap();
    let musl = name.replace(".tar.gz", "_musl.tar.gz");
    let [arch, other_arch] = ARCHES;
    let other_name = name.replace(arch, other_arch);
    let other = other_digest();
    let release = format!(
        r#"{{"tag_name":"{tag}","assets":[
  {{"name":"{musl}","digest":"sha256:{other}"}},
  {{"name":"{name}","digest":"sha256:{sha256}"}},
  {{"name":"{other_name}","digest":"sha256:{other}"}}
]}}"#
    );
    let (release, archive) = (common::ok(release.as_bytes()), common::ok(archive));
    common::Server::start(move |_| {
        vec![
            (latest, release.clone()),
            (exact, release.clone()),
            (file, archive.clone()),
        ]
    })
}

fn google_antigravity(archive: &[u8], sha256: &str) -> common::Server {
    let paths = [
        "/repos/google-antigravity/antigravity-cli/releases/latest",
        "/repos/google-antigravity/antigravity-cli/releases/tags/1.5.30",
        ANTIGRAVITY_FILE,
    ];
    one_release(paths, "1.5.30", archive, sha256)
}

// spec(AGENT): | `antigravity` | Google Antigravity CLI |
// spec(AGENT under Antigravity): The only channel for `antigravity` is `latest`.
#[test]
fn antigravity_resolves_downloads_locks_and_unpacks_from_oracle_targz() {
    let archive = oracle_targz("ok", &[("antigravity", common::HARNESS)], &[]);
    let digest = common::digest(&archive);
    let server = google_antigravity(&archive, &digest);
    let settling = Settling::new("settle-agy-latest", "AGENT antigravity\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!("LOCK 1\nHARNESS antigravity 1.5.30 {}\n", listed(&digest))
    );
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/google-antigravity/antigravity-cli/releases/latest",
            ANTIGRAVITY_FILE,
        ]
    );
    assert_eq!(settling.cached(), [digest.as_str()]);
    // The build unpacks `antigravity` from the `.tar.gz` into `/usr/local/bin/agy`.
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT antigravity:1.5.30\n"), "{out}");
    let layer = layer_image(&settling.scratch, "notes", "AGENT antigravity:1.5.30");
    let (entries, _) = common::erofs::read_image(&layer);
    assert_eq!(
        entries.get("/usr/local/bin/agy"),
        Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
    );
    // Exact version resolves its tag directly.
    let exact = Settling::new("settle-agy-exact", "AGENT antigravity:1.5.30\nOS minimal\n");
    let server = google_antigravity(&archive, &digest);
    assert!(exact.settle(&server).unwrap());
    assert_eq!(
        Settling::paths(&server),
        [
            "/repos/google-antigravity/antigravity-cli/releases/tags/1.5.30",
            ANTIGRAVITY_FILE,
        ]
    );
    // Any channel other than `latest` is refused before contacting GitHub.
    let server = common::Server::start(|_| Vec::new());
    let stable = Settling::new(
        "settle-agy-stable",
        "AGENT antigravity:stable\nOS minimal\n",
    );
    let error = stable.settle(&server).unwrap_err().to_string();
    assert!(error.contains("`latest`"), "{error}");
    assert_eq!(server.requests(), 0);
}

const OPENCODE_API: &str = "/repos/anomalyco/opencode";
const OPENCODE: &str = "/anomalyco/opencode";
const OPENCODE_LATEST: &str = "/repos/anomalyco/opencode/releases/latest";
const OPENCODE_TAG: &str = "/repos/anomalyco/opencode/releases/tags/v2.5.1";
const OPENCODE_FILE: &str = match Arch::HOST {
    Arch::X86_64 => "/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-x64.tar.gz",
    Arch::Arm64 => "/anomalyco/opencode/releases/download/v2.5.1/opencode-linux-arm64.tar.gz",
};

/// Serves OpenCode 2.5.1, whose Linux file for this host is `archive`, and whose
/// release lists `sha256` as its digest.
fn opencode_releases(archive: &[u8], sha256: &str) -> common::Server {
    let paths = [OPENCODE_LATEST, OPENCODE_TAG, OPENCODE_FILE];
    one_release(paths, "v2.5.1", archive, sha256)
}

// spec(AGENT): | `opencode` | OpenCode |
// spec(AGENT under OpenCode): OpenCode publishes one channel, `latest`.
// spec(AGENT under OpenCode): OpenCode is open source, under the MIT license, so it ships inside images as-is.
#[test]
fn opencode_resolves_downloads_locks_and_ships_as_it_is() {
    let archive = oracle_targz("opencode", &[("opencode", common::HARNESS)], &[]);
    let digest = common::digest(&archive);
    for (name, agent, release) in [
        ("latest", "opencode", OPENCODE_LATEST),
        ("exact", "opencode:2.5.1", OPENCODE_TAG),
    ] {
        let server = opencode_releases(&archive, &digest);
        let settling = Settling::new(
            &format!("settle-opencode-{name}"),
            &format!("AGENT {agent}\nOS minimal\nPOLICY -stranger\n"),
        );
        assert!(settling.settle(&server).unwrap());
        assert_eq!(
            settling.lockfile().unwrap(),
            format!("LOCK 1\nHARNESS opencode 2.5.1 {}\n", listed(&digest))
        );
        assert_eq!(Settling::paths(&server), [release, OPENCODE_FILE]);
        assert_eq!(settling.cached(), [digest.as_str()]);
        let out = settling.scratch.build(&settling.dir, &[]);
        assert!(out.contains("built AGENT opencode:2.5.1\n"), "{out}");
        let layer = layer_image(&settling.scratch, "notes", "AGENT opencode:2.5.1");
        let (entries, _) = common::erofs::read_image(&layer);
        assert_eq!(
            entries.get("/usr/local/bin/opencode"),
            Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
        );
    }
    // Any channel but `latest` is refused before contacting GitHub.
    let server = common::Server::start(|_| Vec::new());
    let stable = Settling::new("settle-opencode-stable", "AGENT opencode:stable\n");
    let error = stable.settle(&server).unwrap_err().to_string();
    assert!(
        error.contains("OpenCode publishes no channel but `latest`"),
        "{error}"
    );
    assert_eq!(server.requests(), 0);
}

#[test]
fn an_opencode_file_without_the_digest_its_release_lists_is_not_stored() {
    let listed = common::digest(b"another file");
    let server = opencode_releases(b"not that file", &listed);
    let settling = Settling::new("settle-opencode-digest", "AGENT opencode\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains(&listed), "{error}");
    assert!(error.contains("opencode:2.5.1"), "{error}");
    assert_eq!(settling.lockfile(), None);
    assert!(settling.cached().is_empty(), "{:?}", settling.cached());
}

// spec(MODEL under OpenCode): A `MODEL` with no `/`, or with nothing before its first `/`, or between that `/` and a `#` or the end, is a build error under OpenCode, and the error names the line.
// spec(EFFORT under OpenCode): A variant belongs to a model, so `EFFORT` with no `MODEL` is a build error under OpenCode, and the error says that `EFFORT` needs `MODEL`.
// spec(EFFORT under OpenCode): `EFFORT` with a `MODEL` that already names a variant, after a `#`, is a build error under OpenCode too, and the error names both lines.
// spec(AUTH under OpenCode): Under OpenCode, `AUTH key` with no `MODEL` is a build error, and the error says that `AUTH key` needs `MODEL` to know the provider.
// spec(AUTH under OpenCode): Under OpenCode, `AUTH key` with a provider outside the table is a build error.
// spec(AUTH under OpenCode): The error says to write a `SECRET` line for the provider's key, bound to its host, and a `NETWORK` rule for that host, in its place.
// spec(PERSIST under OpenCode): Under OpenCode, `PERSIST sessions` or `PERSIST home` without `AUTH login` is a build error, and the error says to add `AUTH login`.
#[test]
fn a_line_that_opencode_cant_take_fails_the_build_on_it() {
    let scratch = Scratch::new("opencode-model-errors");
    for (name, lines, expected) in [
        (
            "model",
            "MODEL opus",
            "Agentfile:3: OpenCode's `MODEL` is `<provider>/<model>`, such as `anthropic/claude-haiku-5-5`, with an optional `#<variant>` after it, but found `opus`\n",
        ),
        (
            "model-with-key",
            "MODEL opus\nAUTH key",
            "Agentfile:3: OpenCode's `MODEL` is `<provider>/<model>`, such as `anthropic/claude-haiku-5-5`, with an optional `#<variant>` after it, but found `opus`\n",
        ),
        (
            "effort",
            "EFFORT high",
            "Agentfile:3: `EFFORT` needs `MODEL` under OpenCode, because an effort is a variant of one model\n",
        ),
        (
            "variant",
            "MODEL anthropic/claude-haiku-5-5#low\nEFFORT high",
            "Agentfile:4: `MODEL` on line 3 already names the variant `low`, so `EFFORT` can't set one. Remove one of them\n",
        ),
        (
            "no-model",
            "AUTH key",
            "Agentfile:3: `AUTH key` needs `MODEL` under OpenCode, to know the provider whose key it reads\n",
        ),
        (
            "unknown-provider",
            "MODEL google/gemini-4-flash\nAUTH key",
            "Agentfile:4: `AUTH key` doesn't know the key of `google`, the provider that `MODEL` on line 3 names. In its place, write a `SECRET` line for that key, bound to the provider's host, and a `NETWORK` rule for that host, such as `SECRET <name> @<host>` and `NETWORK +<host>`\n",
        ),
        (
            "sessions",
            "PERSIST sessions",
            "Agentfile:3: `PERSIST sessions` needs `AUTH login` under OpenCode, because OpenCode keeps its history and its sign-in in one database. Add `AUTH login`\n",
        ),
        (
            "home-with-key",
            "MODEL anthropic/claude-haiku-5-5\nAUTH key\nPERSIST home",
            "Agentfile:5: `PERSIST home` needs `AUTH login` under OpenCode, because OpenCode keeps its history and its sign-in in one database. Add `AUTH login`\n",
        ),
    ] {
        let agentfile = format!("AGENT opencode:2.5.1\nOS minimal\n{lines}\n");
        let dir = scratch.project(name, &agentfile);
        let output = scratch.ap(&dir, &["build"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(stderr(&output), expected);
    }
}

// spec(EFFORT under OpenCode): OpenCode takes every level as the name of a variant, so no level is a build warning under OpenCode.
// spec(Guest environment): | `~/.claude`, `~/.codex`, `~/.gemini`, `~/.config/opencode`, `/etc/opencode`, `~/.agents/skills` | Harness configuration generated by the adapter |
#[test]
fn opencode_builds_with_system_and_each_effort_and_warns_about_none() {
    let archive = oracle_targz("opencode-efforts", &[("opencode", common::HARNESS)], &[]);
    let digest = common::digest(&archive);
    for level in ["low", "medium", "high", "xhigh", "max"] {
        let settling = Settling::new(
            &format!("opencode-effort-{level}"),
            &format!(
                "AGENT opencode:2.5.1\nOS minimal\nSYSTEM \"Be careful.\"\n\
                 MODEL anthropic/claude-haiku-5-5\nEFFORT {level}\n"
            ),
        );
        let server = opencode_releases(&archive, &digest);
        assert!(settling.settle(&server).unwrap());
        let output = settling.scratch.ap(&settling.dir, &["build"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(!stderr(&output).contains("warning"), "{output:?}");
        let layer = layer_image(&settling.scratch, "notes", "harness configuration");
        let (entries, _) = common::erofs::read_image(&layer);
        assert_eq!(
            entries.get("/home/agent/.config/opencode/AGENTS.md"),
            Some(&common::erofs::Entry::File(
                0o644,
                b"Be careful.\n".to_vec()
            ))
        );
        // A run writes the adapter's file here, at every start.
        assert!(entries.contains_key("/etc/opencode"), "{entries:?}");
    }
}

#[test]
fn antigravity_unpack_handles_dot_slash_prefix_and_rejects_corrupt_archives() {
    // GNU tar with `./antigravity` and an extra sibling file.
    let dot_slash = oracle_targz(
        "dotslash",
        &[
            ("README", b"ignore me\n"),
            ("./antigravity", common::HARNESS),
        ],
        &[],
    );
    let digest = common::digest(&dot_slash);
    let settling = Settling::new(
        "unpack-agy-dotslash",
        "AGENT antigravity:1.5.30\nOS minimal\n",
    );
    fs::create_dir_all(&settling.cache).unwrap();
    fs::write(settling.cache.join(&digest), &dot_slash).unwrap();
    fs::write(
        settling.dir.join("Agentfile.lock"),
        format!("HARNESS antigravity 1.5.30 {}\n", listed(&digest)),
    )
    .unwrap();
    let out = settling.scratch.build(&settling.dir, &[]);
    assert!(out.contains("built AGENT antigravity:1.5.30\n"), "{out}");
    let layer = layer_image(&settling.scratch, "notes", "AGENT antigravity:1.5.30");
    let (entries, _) = common::erofs::read_image(&layer);
    assert_eq!(
        entries.get("/usr/local/bin/agy"),
        Some(&common::erofs::Entry::File(0o755, common::HARNESS.to_vec()))
    );

    // Corrupt gzip CRC-32, missing member, and non-gzip bytes are each refused.
    let mut bad_crc = dot_slash.clone();
    let crc_at = bad_crc.len() - 6;
    bad_crc[crc_at] ^= 0xff;
    let missing = oracle_targz("missing", &[("other", b"not agy")], &[]);
    for (case, bytes, expected) in [
        ("bad-crc", bad_crc, "CRC-32"),
        ("missing", missing, "antigravity"),
        ("not-gzip", b"not a gzip archive".to_vec(), "not a gzip"),
    ] {
        let digest = common::digest(&bytes);
        let s = Settling::new(
            &format!("unpack-agy-{case}"),
            "AGENT antigravity:1.5.30\nOS minimal\n",
        );
        fs::create_dir_all(&s.cache).unwrap();
        fs::write(s.cache.join(&digest), &bytes).unwrap();
        fs::write(
            s.dir.join("Agentfile.lock"),
            format!("HARNESS antigravity 1.5.30 {}\n", listed(&digest)),
        )
        .unwrap();
        let output = s.scratch.ap(&s.dir, &["build"]);
        assert_ne!(output.status.code(), Some(0), "{case}: build should fail");
        let failed = stderr(&output);
        assert!(failed.contains(expected), "{case}: {failed}");
    }

    // Compare `ap::targz` directly against the `tar` oracle on a >64 KiB
    // multi-chunk payload across archive formats.
    use std::io::Read as _;
    let large: Vec<u8> = (0..150_000).map(|i| ((i * 37) ^ (i >> 5)) as u8).collect();
    // GNU tar and bsdtar each run on either OS, and name the GNU format
    // differently.
    let version = Command::new("tar").arg("--version").output().unwrap();
    let gnu = if String::from_utf8_lossy(&version.stdout).contains("GNU tar") {
        "--format=gnu"
    } else {
        "--format=gnutar"
    };
    for (label, format) in [
        ("ustar", "--format=ustar"),
        ("gnu", gnu),
        ("pax", "--format=pax"),
    ] {
        let archive = oracle_targz(
            &format!("large-{label}"),
            &[("README", b"sibling"), ("./antigravity", &large)],
            &[format],
        );
        let (offset, size) = ap::targz::find_tar_member(
            ap::targz::GzipReader::new(&archive[..]).unwrap(),
            "antigravity",
        )
        .unwrap();
        assert_eq!(size, large.len() as u64, "{label}");
        let mut reader = ap::targz::GzipReader::new(&archive[..]).unwrap();
        std::io::copy(&mut reader.by_ref().take(offset), &mut std::io::sink()).unwrap();
        let mut got = Vec::new();
        reader.take(size).read_to_end(&mut got).unwrap();
        assert_eq!(got, large, "{label}");
    }
}

/// `body` as a chunked response, in chunks of up to `size` bytes, with a
/// chunk extension and a trailer, as HTTP/1.1 allows.
fn chunked(body: &[u8], size: usize) -> Vec<u8> {
    let mut reply = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for chunk in body.chunks(size) {
        reply.extend_from_slice(format!("{:X};name=value\r\n", chunk.len()).as_bytes());
        reply.extend_from_slice(chunk);
        reply.extend_from_slice(b"\r\n");
    }
    reply.extend_from_slice(b"0\r\nTrailer: value\r\n\r\n");
    reply
}

// GitHub's API sends some releases chunked.
#[test]
fn a_chunked_codex_release_resolves() {
    let digest = common::digest(&common::codex_file());
    let release = chunked(&release("rust-v0.169.0", &digest), 100);
    let file = common::codex_file();
    let server = common::Server::start(move |_| {
        vec![
            ("/repos/openai/codex/releases/tags/rust-v0.169.0", release),
            (CODEX_FILE, common::ok(&file)),
        ]
    });
    let settling = Settling::new("settle-codex-chunked", "AGENT codex:0.169.0\nOS minimal\n");
    assert!(settling.settle(&server).unwrap());
    assert_eq!(
        settling.lockfile().unwrap(),
        format!(
            "LOCK 1\nHARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        )
    );
}

#[test]
fn a_chunked_release_that_ends_early_or_is_too_large_fails() {
    let digest = common::digest(&common::codex_file());
    let whole = chunked(&release("rust-v0.169.0", &digest), 100);
    let mut large = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    large.extend_from_slice(b"400001\r\n");
    large.extend(std::iter::repeat_n(b' ', 0x400001));
    large.extend_from_slice(b"\r\n0\r\n\r\n");
    for (name, reply) in [
        ("settle-codex-cut", whole[..whole.len() - 7].to_vec()),
        ("settle-codex-large", large),
        (
            "settle-codex-gzip",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n".to_vec(),
        ),
    ] {
        let server =
            common::Server::start(move |_| vec![("/repos/openai/codex/releases/latest", reply)]);
        let settling = Settling::new(name, "AGENT codex\nOS minimal\n");
        let error = settling.settle(&server).unwrap_err().to_string();
        assert!(error.contains("codex:latest"), "{name}: {error}");
        assert_eq!(settling.lockfile(), None, "{name}");
    }
}

#[test]
fn a_codex_channel_other_than_latest_fails_without_a_request() {
    let server = openai(&common::digest(&common::codex_file()));
    let settling = Settling::new("settle-codex-stable", "AGENT codex:stable\nOS minimal\n");
    let error = settling.settle(&server).unwrap_err().to_string();
    assert!(error.contains("codex:stable"), "{error}");
    assert_eq!(server.requests(), 0);
    assert_eq!(settling.lockfile(), None);
}

#[test]
fn a_codex_release_that_does_not_say_what_to_lock_writes_no_lock() {
    let digest = common::digest(&common::codex_file());
    for (name, agent, release) in [
        ("settle-codex-tag", "latest", release("rust-v../x", &digest)),
        (
            "settle-codex-other",
            "0.169.0",
            release("rust-v0.168.0", &digest),
        ),
        (
            "settle-codex-nodigest",
            "latest",
            release("rust-v0.169.0", "00ff"),
        ),
        ("settle-codex-json", "latest", b"{\"tag_name\":".to_vec()),
    ] {
        let server = openai_with(common::codex_file(), release);
        let settling = Settling::new(name, &format!("AGENT codex:{agent}\nOS minimal\n"));
        let error = settling.settle(&server).unwrap_err().to_string();
        assert!(error.contains(&format!("codex:{agent}")), "{name}: {error}");
        assert_eq!(server.requests(), 1, "{name}");
        assert_eq!(settling.lockfile(), None, "{name}");
        assert!(settling.cached().is_empty(), "{name}");
    }
}

#[test]
fn a_cached_codex_file_that_is_not_zstd_fails_the_build() {
    let scratch = Scratch::new("harness-codex-zstd");
    let dir = scratch.project("notes", "AGENT codex:0.169.0\nOS minimal\n");
    let digest = common::digest(b"not zstd\n");
    fs::write(common::cached(&scratch.home, &digest), "not zstd\n").unwrap();
    fs::write(
        dir.join("Agentfile.lock"),
        format!(
            "HARNESS codex 0.169.0 {}\n",
            listed(&format!("{digest} - -"))
        ),
    )
    .unwrap();
    let output = scratch.ap(&dir, &["build"]);
    assert_eq!(output.status.code(), Some(1));
    let message = stderr(&output);
    assert!(message.starts_with("Agentfile:1: "), "{message}");
    assert!(
        message.contains("unpacking `AGENT codex:0.169.0`"),
        "{message}"
    );
    assert_eq!(scratch.layer_files(), [ap::fetch::os("minimal").sha256]);
    assert!(scratch.agents().list().unwrap().agents.is_empty());
}

/// Starts a download into `dir`, in a process that waits for the rest of the
/// file once it has written the start.
pub(super) fn download(dir: &Path) -> common::Started {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "harness::download_the_input", "--ignored"])
        .args(["--test-threads", "1", "--quiet"])
        .env("DOWNLOAD_TEST_DIR", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.as_ref().unwrap();
    input.write_all(b"the start").unwrap();
    let mut started = common::Started(Some(child));
    common::wait_until("the download", || {
        assert!(!started.exited(), "the download ended");
        (unfinished(dir).iter())
            .any(|name| fs::metadata(dir.join(name)).is_ok_and(|file| file.len() > 0))
    });
    started
}

#[test]
#[ignore = "a helper that a kill test runs in a child process"]
fn download_the_input() {
    let dir = std::env::var_os("DOWNLOAD_TEST_DIR").expect("DOWNLOAD_TEST_DIR");
    ap::store::Store::flat(dir)
        .put(&common::digest(b"the start and the rest"), std::io::stdin())
        .unwrap();
}

// spec(Build): `ap build` also removes what a killed `ap build` left unfinished in the download cache, and keeps what another build is still fetching.
#[test]
fn a_build_frees_what_a_killed_harness_download_left_in_the_cache() {
    let scratch = Scratch::new("harness-killed-download");
    drop(download(&scratch.cache()));
    assert_ne!(
        unfinished(&scratch.cache()),
        [""; 0],
        "the kill left nothing"
    );
    scratch.build_offline();
    assert_eq!(unfinished(&scratch.cache()), [""; 0]);
}

// spec(Build): The build goes on when it can't remove something there, and prints nothing about it.
#[test]
fn a_build_goes_on_past_what_it_cant_free_in_the_cache() {
    let scratch = Scratch::new("harness-stuck-download");
    // An unfinished file is opened to write before it is removed, which a
    // directory can't be.
    let stuck = format!(".{}.1.0", common::digest(b"stuck"));
    fs::create_dir_all(scratch.cache().join(&stuck)).unwrap();
    scratch.build_offline();
    assert_eq!(unfinished(&scratch.cache()), [stuck]);
}
