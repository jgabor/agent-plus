//! A static `/init` for T1: it logs each property of the device tree that the
//! kernel read, and powers off.

use guest::linux::Linux;
use guest::{MOUNTS, System};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

const TREE: &str = "/proc/device-tree";

fn main() {
    let mut system = Linux;
    for mount in &MOUNTS {
        system.mount(mount).expect("the init should mount");
    }
    let mut log = (OpenOptions::new().write(true))
        .open("/dev/kmsg")
        .expect("the init should log");
    log_properties(Path::new(TREE), &mut log);
    system.power_off().expect("the init should power off");
}

/// Logs the path and the bytes of each property in `node` and in the nodes
/// under it. Each line of the log is one write.
fn log_properties(node: &Path, log: &mut File) {
    for entry in fs::read_dir(node).expect("a node should be a directory") {
        let path = entry.expect("a node should list what it holds").path();
        if path.is_dir() {
            log_properties(&path, log);
            continue;
        }
        let property = path.strip_prefix(TREE).expect("the tree holds it");
        let mut line = format!("property /{} ", property.display());
        for byte in fs::read(&path).expect("a property should have a value") {
            write!(line, "{byte:02x}").expect("a string takes any text");
        }
        line.push_str(" end\n");
        log.write_all(line.as_bytes())
            .expect("the init should log a property");
    }
}
