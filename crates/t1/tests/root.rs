//! An agent's layers, stacked under overlayfs as the guest's root.

#![cfg(target_os = "linux")]

use ap::boot::{self, Guest, Layer, Report};
use erofs::{Dir, File, Node};
use guest::protocol::ToGuest;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process;
use std::time::Duration;
use store::Layers;
use t1::{guest_binary, kernel, target};
use vmm::deadline::Deadline;

const TIMEOUT: Duration = Duration::from_secs(30);
const LEVEL: i8 = 3;
const PROBE: &[&[u8]] = &[b"/bin/probe"];

fn file(mode: u16, content: Vec<u8>) -> Node {
    Node::File(File {
        mode,
        size: content.len() as u64,
        content: Box::new(std::io::Cursor::new(content)),
    })
}

fn dir(entries: Vec<(&str, Node)>) -> Dir {
    Dir {
        mode: 0o755,
        entries: entries
            .into_iter()
            .map(|(name, node)| (name.as_bytes().to_vec(), node))
            .collect::<BTreeMap<_, _>>(),
    }
}

fn image(root: Dir) -> Vec<u8> {
    let mut image = Vec::new();
    erofs::write(root, &mut image).unwrap();
    image
}

/// The bottom layer has two files in `/etc`, and a directory for the probe to
/// replace. The top one replaces one of the files, and adds the program and a
/// script it runs.
fn layers(probe: Vec<u8>) -> [Vec<u8>; 2] {
    let bottom = dir(vec![
        (
            "etc",
            Node::Dir(dir(vec![
                ("greeting", file(0o644, b"from the bottom layer".to_vec())),
                ("kept", file(0o644, b"kept from the bottom layer".to_vec())),
            ])),
        ),
        (
            "srv",
            Node::Dir(dir(vec![(
                "replaced",
                Node::Dir(dir(vec![("old", file(0o644, b"old".to_vec()))])),
            )])),
        ),
    ]);
    let top = dir(vec![
        (
            "bin",
            Node::Dir(dir(vec![
                ("probe", file(0o755, probe)),
                ("script", file(0o755, b"#!/bin/probe\n".to_vec())),
            ])),
        ),
        (
            "etc",
            Node::Dir(dir(vec![(
                "greeting",
                file(0o644, b"from the top layer".to_vec()),
            )])),
        ),
    ]);
    [image(bottom), image(top)]
}

/// Puts `images` in a store at `store`, and returns them as layers, in order.
fn attach(store: &Path, images: &[Vec<u8>]) -> Vec<Layer> {
    let stored = Layers::new(store);
    (images.iter())
        .map(|image| {
            let digest = stored.put(image, LEVEL).unwrap();
            let disk = Box::new(stored.get(&digest).unwrap());
            Layer { digest, disk }
        })
        .collect()
}

/// Boots `ap` as the init, with these layers, runs the probe, and returns what
/// it printed, by name.
fn boot_with(init: &[u8], kernel: &[u8], layers: Vec<Layer>) -> BTreeMap<String, String> {
    let guest = Guest {
        kernel: kernel.into(),
        init: Box::new(init.to_vec()),
        files: &[],
        layers,
        request: Some(ToGuest::Run {
            argv: PROBE.iter().map(|arg| arg.to_vec()).collect(),
        }),
        deadline: Deadline::after(TIMEOUT),
        confine: false,
        input: None,
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let status = boot::boot(guest, |report| match report {
        Report::Ready(_)
        | Report::Exec(..)
        | Report::ExecTook(_)
        | Report::Open(_)
        | Report::Call(..) => {}
        Report::Stdout(bytes) => stdout.extend_from_slice(bytes),
        Report::Stderr(bytes) => stderr.extend_from_slice(bytes),
    });
    let stdout = String::from_utf8(stdout).unwrap();
    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(
        status.unwrap(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn the_guest_runs_from_its_layers_under_a_tmpfs_upper_layer() {
    let store = target::tmp().join(format!("root-{}", process::id()));
    let _ = fs::remove_dir_all(&store);
    let probe = fs::read(guest_binary::build("root-probe")).unwrap();
    let stored = Layers::new(&store);
    let digests: Vec<String> = layers(probe)
        .iter()
        .map(|layer| stored.put(layer, LEVEL).unwrap())
        .collect();
    let read = || -> Vec<Layer> {
        digests
            .iter()
            .map(|digest| Layer {
                digest: digest.clone(),
                disk: Box::new(stored.get(digest).unwrap()),
            })
            .collect()
    };
    let (first, second) = (read(), read());
    fs::remove_dir_all(&store).unwrap();

    let kernel = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();

    let seen = boot_with(&init, &kernel, first);
    assert_eq!(seen["greeting"], "from the top layer", "{seen:?}");
    assert_eq!(seen["kept"], "kept from the bottom layer", "{seen:?}");
    let root: Vec<&str> = seen["root"].split(' ').collect();
    assert_eq!(root.get(2), Some(&"overlay"), "{seen:?}");
    assert_eq!(seen["exe"], "/bin/probe", "{seen:?}");
    // The init's disk comes before the layers'.
    assert_eq!(seen["read_ahead"], "128 256 256", "{seen:?}");
    assert_eq!(seen["found"], "false", "{seen:?}");
    assert_eq!(seen["wrote"], "true", "{seen:?}");
    assert_eq!(seen["remade"], "true", "{seen:?}");
    assert_eq!(seen["script"], "ran", "{seen:?}");
    assert_eq!(seen["inotify"], "true", "{seen:?}");
    assert_eq!(seen["loopback"], "true", "{seen:?}");
    assert_eq!(seen["ipv4"], "true", "{seen:?}");
    assert_eq!(seen["ipv6"], "true", "{seen:?}");
    assert_eq!(seen["virtio_net"], "true", "{seen:?}");
    assert_eq!(seen["virtio_gpu"], "true", "{seen:?}");
    assert_eq!(seen["virtio_input"], "true", "{seen:?}");
    assert_eq!(seen["evdev"], "true", "{seen:?}");
    assert_eq!(seen["proc_net"], "true", "{seen:?}");
    assert_eq!(seen["netfilter"], "false", "{seen:?}");

    let again = boot_with(&init, &kernel, second);
    assert_eq!(
        again["found"], "false",
        "a write outlived its VM: {again:?}"
    );
}

/// Each layer between the bottom and the top replaces the greeting, so only
/// a root with every layer in its place greets from the top. A machine can
/// have no more layers than these.
#[test]
fn eighteen_layers_stack_in_order() {
    const LAYERS: usize = 18;
    let store = target::tmp().join(format!("root-eighteen-{}", process::id()));
    let _ = fs::remove_dir_all(&store);
    let probe = fs::read(guest_binary::build("root-probe")).unwrap();
    let [bottom, top] = layers(probe);
    let middle = (1..LAYERS - 1).map(|index| {
        image(dir(vec![(
            "etc",
            Node::Dir(dir(vec![(
                "greeting",
                file(0o644, format!("from layer {index}").into_bytes()),
            )])),
        )]))
    });
    let images: Vec<Vec<u8>> = [bottom].into_iter().chain(middle).chain([top]).collect();
    let attached = attach(&store, &images);
    fs::remove_dir_all(&store).unwrap();

    let kernel = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let seen = boot_with(&init, &kernel, attached);
    assert_eq!(seen["greeting"], "from the top layer", "{seen:?}");
    assert_eq!(seen["kept"], "kept from the bottom layer", "{seen:?}");
    let mut lower = String::from("lowerdir=");
    for index in (0..LAYERS).rev() {
        let _ = write!(lower, "/upper/layers/{index}:");
    }
    lower.pop();
    assert!(seen["root"].contains(&format!("{lower},")), "{seen:?}");
}

// spec(Run): Files the agent writes outside its shares and its persisted state, `/tmp` included, are kept in that memory, and together they can take up to 256 MiB of it.
// spec(Run): A write past that fails with a `No space left on device` error.
#[test]
fn the_root_and_tmp_share_256_mib() {
    let store = target::tmp().join(format!("root-fill-{}", process::id()));
    let _ = fs::remove_dir_all(&store);
    let probe = fs::read(guest_binary::build("fill-probe")).unwrap();
    let attached = attach(&store, &layers(probe));
    fs::remove_dir_all(&store).unwrap();

    let kernel = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let seen = boot_with(&init, &kernel, attached);
    // The probe writes 192 MiB to `/tmp`, then fills the root, a MiB at a
    // time, and then finds no room left in `/tmp`. The directories and the
    // partial last MiB take a little.
    assert_eq!(seen["tmp"], "192", "{seen:?}");
    assert_eq!(seen["tmp_error"], "none", "{seen:?}");
    let root: usize = seen["root"].parse().unwrap();
    assert!((60..=64).contains(&root), "{seen:?}");
    assert_eq!(
        seen["root_error"], "No space left on device (os error 28)",
        "{seen:?}"
    );
    assert_eq!(seen["after"], "0", "{seen:?}");
    assert_eq!(
        seen["after_error"], "No space left on device (os error 28)",
        "{seen:?}"
    );
    assert_eq!(seen["tmp_mode"], "1777", "{seen:?}");
    let options: Vec<&str> = seen["tmp_options"].split(',').collect();
    assert!(options.contains(&"nosuid"), "{seen:?}");
    assert!(options.contains(&"nodev"), "{seen:?}");
}

// spec(MCP under Antigravity): In an Antigravity session, `ap` reads the project's files as the user `agent`, so it lists no server from a file that only root can read, even through a symlink in the project.
#[test]
fn a_project_s_servers_come_only_from_files_the_agent_can_read() {
    let scratch = format!("root-servers-{}", process::id());
    let store = target::tmp().join(scratch);
    let _ = fs::remove_dir_all(&store);
    let probe = fs::read(guest_binary::build("servers-probe")).unwrap();
    let attached = attach(&store, &layers(probe));
    fs::remove_dir_all(&store).unwrap();

    let kernel = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::ap()).unwrap();
    let seen = boot_with(&init, &kernel, attached);
    assert_eq!(seen["listed"], "open_shown", "{seen:?}");
}
