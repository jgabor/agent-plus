//! A share mounted over a directory of the image, which lists names that
//! show the image's own files, and files the host gives to write only when
//! absent. A static `ap` builds an agent of the fake harness whose image
//! holds files in `/home/agent/config`. A machine boots it with a share of a
//! host directory mounted there, and starts a script as the harness, which
//! looks at the directory and writes in it. The guest runs through the API
//! `ap boot` uses.

#![cfg(target_os = "linux")]

use ap::boot::{self, Guest, Layer, Report, Shares};
use guest::protocol::{GuestFile, Share, Start, ToGuest};
use share::{Mode, Root};
use std::fs::{self, File};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process;
use std::time::Duration;
use t1::{agent, guest_binary, kernel};
use vmm::deadline::Deadline;

/// How long the machine may run before the VMM stops it.
const TIMEOUT: Duration = Duration::from_secs(60);
const AGENT: &str = "names";
/// Where the share is mounted, over the image's directory.
const CONFIG: &str = "/home/agent/config";

/// Prints what the directory shows, one `name=value` line each, then
/// writes at each listed name, and at one the share keeps.
const SCRIPT: &str = "set -e
cd /home/agent/config
for name in settings.json CLAUDE.md skills/image.md other.txt unlisted.txt; do
  echo \"$name=$(cat $name)\"
done
echo \"skills=$(ls -A skills)\"
echo \"hooks=$(ls -A hooks)\"
for name in prepared.json ../prepared.json; do
  echo \"$name=$(cat $name) $(stat -c %u:%g $name)\"
done
echo \"kept.json=$(cat kept.json)\"
echo changed > settings.json
echo changed > CLAUDE.md
echo new > skills/new.md
echo made > made.txt
";

/// A home of its own, which [`agent::prepare`] prepares. It holds the
/// agent's build context, and the directory the share serves.
struct Scratch {
    root: PathBuf,
    home: PathBuf,
    /// The fake harness's SHA-256 digest.
    harness: String,
}

impl Scratch {
    fn new() -> Scratch {
        let root =
            Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("image-names-{}", process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // Build contexts are canonical, so the test's paths are too.
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let harness = agent::prepare(&home);
        Scratch {
            root,
            home,
            harness,
        }
    }

    fn data(&self) -> PathBuf {
        self.home.join(".local/share/ap")
    }

    fn shared(&self) -> PathBuf {
        self.root.join("shared")
    }

    /// Builds the agent, whose image holds `config` in `/home/agent`, and
    /// returns its layers.
    fn build(&self) -> Vec<String> {
        let dir = self.root.join(AGENT);
        fs::create_dir_all(dir.join("config/skills")).unwrap();
        fs::create_dir_all(dir.join("config/hooks")).unwrap();
        let names = [
            "settings.json",
            "CLAUDE.md",
            "skills/image.md",
            "hooks/image.sh",
        ];
        for name in names.into_iter().chain(["other.txt"]) {
            let path = dir.join("config").join(name);
            fs::write(path, format!("{name} from the image")).unwrap();
        }
        let agentfile =
            format!("AGENT claude:0.0.0\nOS minimal\nNETWORK -\nADD ./config {CONFIG}\n");
        let lock = format!("HARNESS claude 0.0.0 {}\n", self.harness);
        agent::build(&self.home, &dir, &agentfile, &lock);
        let agent = store::Agents::new(self.data()).get(AGENT).unwrap().unwrap();
        agent.layers.into_iter().map(|layer| layer.digest).collect()
    }

    /// Boots the agent's layers with the shared directory mounted at
    /// [`CONFIG`], starts [`SCRIPT`] as the harness, and returns what it
    /// printed, once the share server has ended too, or why it failed.
    fn boot(&self, layers: &[String]) -> Result<String, String> {
        let stored = store::Layers::new(self.data());
        let layers = layers
            .iter()
            .map(|digest| Layer {
                digest: digest.clone(),
                disk: Box::new(stored.open(digest).unwrap()),
            })
            .collect();
        let ap = guest_binary::ap();
        let shared = File::open(self.shared()).unwrap();
        let root = Root::new(shared.as_fd(), Mode::ReadWrite);
        let servers = share::start(&ap, &[root], &[], None).unwrap();
        drop(shared);
        let kernel = fs::read(kernel::vmlinux()).unwrap();
        let init = fs::read(&ap).unwrap();
        let bytes = |text: &str| text.as_bytes().to_vec();
        let in_config = |name: &str, contents: &str| GuestFile {
            path: bytes(&format!("{CONFIG}/{name}")),
            contents: bytes(contents),
        };
        let start = Start {
            argv: ["/bin/sh", "-c", SCRIPT].map(bytes).to_vec(),
            env: vec![(bytes("PATH"), bytes("/usr/bin:/bin"))],
            directory: bytes("/home/agent"),
            shares: vec![Share {
                path: bytes(CONFIG),
                file: None,
                from_image: [
                    "settings.json",
                    "CLAUDE.md",
                    "skills",
                    "hooks",
                    "unlisted.txt",
                ]
                .map(bytes)
                .to_vec(),
                overlay: false,
            }],
            files: Vec::new(),
            absent_files: vec![
                in_config("prepared.json", "prepared"),
                in_config("kept.json", "prepared"),
                GuestFile {
                    path: bytes("/home/agent/prepared.json"),
                    contents: bytes("prepared in the root"),
                },
            ],
            authority: Vec::new(),
            // The prompt follows the script, as its `$0`.
            prompt: Some(bytes("names")),
            terminal: None,
        };
        let guest = Guest {
            kernel: (&kernel).into(),
            init: (&init).into(),
            files: &[],
            layers,
            request: Some(ToGuest::Start(start)),
            deadline: Deadline::after(TIMEOUT),
            confine: false,
            input: None,
        };
        let (processes, sockets) = (servers.started.into_iter())
            .map(|server| (server.process, server.socket))
            .unzip::<_, _, Vec<_>, Vec<_>>();
        let shares = Shares {
            sockets,
            serving: servers.serving,
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let status = boot::boot_sharing(guest, Some(shares), |report| match report {
            Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
            Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
            Report::Ready(_) | Report::Exec(..) | Report::ExecTook(_) | Report::Open(_) => {}
        });
        // The machine's end of each socket is closed, so its server is done
        // with the directory, and ends.
        for mut process in processes {
            assert!(process.wait().unwrap().success());
        }
        let stdout = String::from_utf8(stdout).unwrap();
        let stderr = String::from_utf8_lossy(&stderr);
        match status {
            Ok(Some(0)) => Ok(stdout),
            status => Err(format!("{status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}")),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_share_over_the_image_shows_the_image_at_listed_names_and_takes_a_file_only_when_absent() {
    let scratch = Scratch::new();
    let layers = scratch.build();
    // The share has its own file and directory at two of the listed names,
    // and nothing at the third or the fourth. The image has nothing at the
    // fifth.
    let shared = scratch.shared();
    fs::create_dir_all(shared.join("skills")).unwrap();
    for name in ["CLAUDE.md", "skills/share.md", "other.txt", "unlisted.txt"] {
        fs::write(shared.join(name), format!("{name} from the share")).unwrap();
    }
    fs::write(shared.join("kept.json"), "kept").unwrap();

    let looked = scratch.boot(&layers).unwrap();
    assert_eq!(
        looked,
        "settings.json=settings.json from the image
CLAUDE.md=CLAUDE.md from the image
skills/image.md=skills/image.md from the image
other.txt=other.txt from the share
unlisted.txt=unlisted.txt from the share
skills=image.md
hooks=image.sh
prepared.json=prepared 1000:1000
../prepared.json=prepared in the root 1000:1000
kept.json=kept
"
    );

    // What the agent wrote at a listed name stayed in the run's root. The
    // share holds an empty file or directory where it had nothing, and its
    // own files where it had them, unchanged. A write at any other name
    // reaches it.
    let read = |name: &str| fs::read_to_string(shared.join(name)).unwrap();
    let list = |name: &str| {
        let mut names: Vec<_> = (fs::read_dir(shared.join(name)).unwrap())
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        list("."),
        [
            "CLAUDE.md",
            "hooks",
            "kept.json",
            "made.txt",
            "other.txt",
            "prepared.json",
            "settings.json",
            "skills",
            "unlisted.txt"
        ]
    );
    assert_eq!(read("settings.json"), "");
    assert!(list("hooks").is_empty());
    assert_eq!(read("CLAUDE.md"), "CLAUDE.md from the share");
    assert_eq!(list("skills"), ["share.md"]);
    assert_eq!(read("skills/share.md"), "skills/share.md from the share");
    assert_eq!(read("made.txt"), "made\n");
    // A file given only when absent was written where the share had none,
    // and the share's own stayed where it had one.
    assert_eq!(read("prepared.json"), "prepared");
    assert_eq!(read("kept.json"), "kept");

    // A symlink in the share at a listed name is refused, because a bind
    // would follow it.
    fs::remove_file(shared.join("settings.json")).unwrap();
    std::os::unix::fs::symlink("other.txt", shared.join("settings.json")).unwrap();
    let refused = scratch.boot(&layers).unwrap_err();
    assert!(
        refused.contains("the share has a symlink there"),
        "{refused}"
    );
    assert_eq!(read("other.txt"), "other.txt from the share");
}
