//! The guest's overlayfs over the image's `/home/agent`, with its upper
//! directory on a share of kept state, which `PERSIST home` builds on. A
//! static `ap` builds an agent of the fake harness whose image holds files
//! in `/home/agent`. Machines boot it in turn, each with a share server for
//! the same host directory, and the home probe mounts the overlay before it
//! runs a script. One changes the home, and the next finds each change. The
//! guest runs through the API `ap boot` uses.
//!
//! It reads the host's extended attributes as Linux names them, so it
//! builds on Linux alone.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "linux")]

use ap::boot::{self, Guest, Layer, Report, Shares};
use guest::protocol::ToGuest;
use share::{Mode, Root};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use t1::scratch::Scratch;
use t1::{guest_binary, kernel, os};
use vmm::deadline::Deadline;

/// How long one machine may run before the VMM stops it.
const TIMEOUT: Duration = Duration::from_secs(60);
/// How long `ap build` may take before `timeout` stops it.
const BUILD: Duration = Duration::from_secs(120);
const AGENT: &str = "home";
const LEVEL: i8 = 3;

/// Changes the home: a file it creates, a file of the image it changes,
/// one it deletes, and a directory of the image it replaces.
const CHANGE: &str = "set -e
cd /home/agent/seed
echo made > created.txt
echo changed > changed.txt
rm deleted.txt
rm -r replaced
mkdir replaced
echo new > replaced/new.txt
";

/// Prints what the home holds, one `name=value` line each.
const LOOK: &str = "cd /home/agent/seed
for name in created.txt changed.txt kept.txt replaced/new.txt; do
  echo \"$name=$(cat $name)\"
done
for name in deleted.txt replaced/old.txt; do
  [ -e $name ] && echo \"$name=there\" || echo \"$name=gone\"
done
echo \"replaced=$(ls -A replaced)\"
";

/// Prints the device and the inode number of what the agent makes in the
/// home, and of what the image has there, one `when name device inode` line
/// each. It looks before and after the guest drops its caches, and again
/// after what the agent made is changed and renamed, and the caches are
/// dropped once more. The kernel can keep an entry that was used since it last
/// looked, so `drop` goes on until a directory of the image has a new number,
/// and fails when it has none after 20 tries.
const NUMBERS: &str = "set -e
cd /home/agent/seed
look() {
  when=$1
  shift
  for name; do
    echo \"$when $name $(stat -c '%d %i' $name)\"
  done
}
drop() {
  sync
  before=$(stat -c %i replaced)
  for try in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    echo 3 > /proc/sys/vm/drop_caches
    echo 3 > /proc/sys/vm/drop_caches
    [ $(stat -c %i replaced) = $before ] || return 0
  done
  echo \"the caches still hold replaced\" >&2
  return 1
}
look image changed.txt kept.txt replaced
mkdir dir
echo first > dir/file
echo changed > changed.txt
look made dir dir/file
drop
look dropped dir dir/file changed.txt replaced
echo second > dir/file
echo more > dir/more
chmod 700 dir
mv dir/file dir/renamed
mv dir moved
look renamed moved moved/renamed
drop
look last moved moved/renamed
";

/// How these checks boot the agent a [`Scratch`] builds.
trait Boots {
    /// Builds the agent, whose image holds `seed` in `/home/agent`, and
    /// returns its layers, with one more on top that holds the probe.
    fn build_layers(&self) -> Vec<String>;

    /// Boots the agent's layers with the state directory shared, runs
    /// `script` in the probe's home, and returns what it printed, once the
    /// share server has ended too.
    fn boot(&self, layers: &[String], script: &str) -> String;
}

impl Boots for Scratch {
    fn build_layers(&self) -> Vec<String> {
        let dir = self.root.join(AGENT);
        fs::create_dir_all(dir.join("seed/replaced")).unwrap();
        for name in ["changed.txt", "deleted.txt", "kept.txt", "replaced/old.txt"] {
            fs::write(
                dir.join("seed").join(name),
                format!("{name} from the image"),
            )
            .unwrap();
        }
        let agentfile = "AGENT claude:0.0.0\nOS minimal\nNETWORK -\nADD ./seed /home/agent/seed\n";
        self.build(AGENT, agentfile);
        let data = self.home.join(".local/share/ap");
        let agent = store::Agents::new(&data).get(AGENT).unwrap().unwrap();
        let mut layers: Vec<String> = agent.layers.into_iter().map(|layer| layer.digest).collect();
        let probe = fs::read(guest_binary::build("home-probe")).unwrap();
        let top = erofs::Dir {
            mode: 0o755,
            entries: BTreeMap::from([(
                b"home-probe".to_vec(),
                erofs::Node::File(erofs::File {
                    mode: 0o755,
                    size: probe.len() as u64,
                    content: Box::new(std::io::Cursor::new(probe)),
                }),
            )]),
        };
        let mut image = Vec::new();
        erofs::write(top, &mut image).unwrap();
        layers.push(store::Layers::new(&data).put(&image, LEVEL).unwrap());
        layers
    }

    fn boot(&self, layers: &[String], script: &str) -> String {
        let stored = store::Layers::new(self.home.join(".local/share/ap"));
        let layers = layers
            .iter()
            .map(|digest| Layer {
                digest: digest.clone(),
                disk: Box::new(stored.open(digest).unwrap()),
            })
            .collect();
        let ap = guest_binary::ap();
        let state = File::open(self.root.join("state")).unwrap();
        let root = Root::new(state.as_fd(), Mode::State);
        let servers = share::start(&ap, &[root], &[], None, io::stderr().as_fd()).unwrap();
        drop(state);
        let kernel = fs::read(kernel::vmlinux()).unwrap();
        let init = fs::read(&ap).unwrap();
        let argv = ["/home-probe", "/bin/sh", "-c", script];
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
            Report::Ready(_)
            | Report::Exec(..)
            | Report::ExecTook(_)
            | Report::Open(_)
            | Report::Call(..) => {}
        });
        // The machine's end of each socket is closed, so its server is done
        // with the state, and ends.
        for mut process in processes {
            assert!(process.wait().unwrap().success());
        }
        let stdout = String::from_utf8(stdout).unwrap();
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(
            status.unwrap(),
            Some(0),
            "stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        stdout
    }
}

/// The names of the extended attributes of the file at `path`, which this
/// doesn't follow if it is a symlink.
fn xattrs(path: &Path) -> Vec<String> {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut names = vec![0u8; 64 << 10];
    // SAFETY: `path` is NUL-terminated, and the buffer is as long as the
    // call is told it is.
    let len = unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    assert!(len >= 0, "{}", std::io::Error::last_os_error());
    names.truncate(len as usize);
    (names.split(|&byte| byte == 0))
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}

/// Every file beneath `dir`, without following a symlink.
fn walk(dir: &Path, out: &mut Vec<(PathBuf, fs::Metadata)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let metadata = fs::symlink_metadata(&path).unwrap();
        if metadata.is_dir() {
            walk(&path, out);
        }
        out.push((path, metadata));
    }
}

#[test]
fn the_home_overlay_keeps_its_upper_layer_on_a_share_of_kept_state() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "home-overlay", os::put, BUILD);
    // The directory the share keeps the home's upper layer in.
    fs::create_dir_all(scratch.root.join("state")).unwrap();
    let layers = scratch.build_layers();
    // Before anything changes, the home is the image's.
    let image = scratch.boot(&layers, LOOK);
    assert!(
        image.contains("changed.txt=changed.txt from the image\n"),
        "{image}"
    );
    assert!(image.contains("deleted.txt=there\n"), "{image}");

    scratch.boot(&layers, CHANGE);
    let looked = scratch.boot(&layers, LOOK);
    assert_eq!(
        looked,
        "created.txt=made
changed.txt=changed
kept.txt=kept.txt from the image
replaced/new.txt=new
deleted.txt=gone
replaced/old.txt=gone
replaced=new.txt
"
    );

    // On the host, the state holds nothing but regular files and
    // directories, and none of overlayfs's attributes.
    let state = scratch.root.join("state");
    let mut found = Vec::new();
    walk(&state, &mut found);
    for (path, metadata) in &found {
        let kind = metadata.file_type();
        assert!(kind.is_file() || kind.is_dir(), "{path:?} is {kind:?}");
        for name in xattrs(path) {
            let overlay = name.starts_with("trusted.") || name.starts_with("user.overlay.");
            assert!(!overlay, "{path:?} has {name}");
        }
    }
    // A whiteout, an opaque directory, and overlayfs's attributes are
    // records.
    let records = fs::read_to_string(state.join("records")).unwrap();
    for line in [
        "CHAR \"upper/seed/deleted.txt\" 0 0 0\n",
        "XATTR \"upper/seed/replaced\" \"trusted.overlay.opaque\" \"y\"\n",
    ] {
        assert!(records.contains(line), "no {line:?} in\n{records}");
    }
    let whiteout = fs::symlink_metadata(state.join("tree/upper/seed/deleted.txt")).unwrap();
    assert!(whiteout.is_file() && whiteout.len() == 0, "{whiteout:?}");
}

// spec(PERSIST): With `PERSIST home`, a file or a directory that the agent makes in the home keeps its inode number while a run lasts, even once the agent changes or renames it, if its inode number on your host is below 2^62.
// spec(PERSIST): With `PERSIST home`, a file of the image in the home can get a new inode number once the agent changes it, and a directory of the image can get one at any time.
// spec(PERSIST): With `PERSIST home`, a file or a directory of the image that the agent hasn't changed has an inode number above 2^63 in the home, so a program that reads the number as a double can take two of them for one.
#[test]
fn what_the_agent_makes_in_a_persisted_home_keeps_its_inode_number() {
    let scratch = Scratch::new(env!("CARGO_TARGET_TMPDIR"), "home-inodes", os::put, BUILD);
    fs::create_dir_all(scratch.root.join("state")).unwrap();
    let printed = scratch.boot(&scratch.build_layers(), NUMBERS);
    // The device and the inode number.
    let found = |when: &str, name: &str| -> (u64, u64) {
        (printed.lines())
            .find_map(|line| line.strip_prefix(&format!("{when} {name} ")))
            .and_then(|found| found.split_once(' '))
            .map(|(device, inode)| (device.parse().unwrap(), inode.parse().unwrap()))
            .unwrap_or_else(|| panic!("no {when} {name} in\n{printed}"))
    };
    for (made, renamed) in [("dir", "moved"), ("dir/file", "moved/renamed")] {
        let first = found("made", made);
        assert_eq!(found("dropped", made), first, "{printed}");
        assert_eq!(found("renamed", renamed), first, "{printed}");
        assert_eq!(found("last", renamed), first, "{printed}");
    }

    for name in ["changed.txt", "replaced"] {
        assert_ne!(
            found("dropped", name).1,
            found("image", name).1,
            "{printed}"
        );
    }
    let image = ["changed.txt", "kept.txt", "replaced"].map(|name| found("image", name).1);
    assert!(image.iter().all(|&inode| inode > 1 << 63), "{printed}");
    // Two files, whose numbers are one double.
    let [changed, kept, _] = image;
    assert_ne!(changed, kept, "{printed}");
    assert_eq!(changed as f64, kept as f64, "{printed}");
}
