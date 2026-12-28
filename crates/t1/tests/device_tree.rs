//! The device tree that a Mac's guest gets, as its own kernel reads it.
//!
//! Its tests read the whole tree, because they build guest programs with
//! cargo.

#![cfg(target_os = "macos")]

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;
use t1::{guest_binary, kernel};
use vmm::boot::{DEVICE_TREE_ADDRESS, Device};
use vmm::initramfs::{self, Entry};
use vmm::serial::Serial;
use vmm::{GuestMemory, Stop, Vm, boot};

const MEMORY: usize = 256 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);
/// Without it, the kernel drops most of what a program logs at once.
const LOG_IT_ALL: &str = "printk.devkmsg=on";
/// The kernel takes its seed out of the tree once it has read it.
const SEED: &str = "/chosen/rng-seed";

/// Each property of a device tree, by its path.
type Properties = BTreeMap<String, Vec<u8>>;

/// The properties of the device tree in `memory`, by chapter 5 of the
/// Devicetree Specification 0.4.
fn written(memory: &GuestMemory) -> Properties {
    let cell_at = |at: u32| {
        let mut cell = [0; 4];
        let address = DEVICE_TREE_ADDRESS + u64::from(at);
        memory.read(address, &mut cell).unwrap();
        u32::from_be_bytes(cell)
    };
    let bytes_at = |at: u32, len: u32| {
        let mut bytes = vec![0; len as usize];
        let address = DEVICE_TREE_ADDRESS + u64::from(at);
        memory.read(address, &mut bytes).unwrap();
        bytes
    };
    let name_at = |at: u32| {
        let name = (at..).map(|at| bytes_at(at, 1)[0]);
        String::from_utf8(name.take_while(|byte| *byte != 0).collect()).unwrap()
    };
    assert_eq!(cell_at(0), 0xd00d_feed);
    let (mut at, names) = (cell_at(8), cell_at(12));
    let mut path: Vec<String> = Vec::new();
    let mut properties = Properties::new();
    loop {
        let token = cell_at(at);
        at += 4;
        match token {
            // A node starts, or ends.
            1 => {
                let name = name_at(at);
                at = (at + name.len() as u32 + 1).next_multiple_of(4);
                path.push(name);
            }
            2 => {
                path.pop().unwrap();
            }
            // A property.
            3 => {
                let (len, name) = (cell_at(at), name_at(names + cell_at(at + 4)));
                let value = bytes_at(at + 8, len);
                at = (at + 8 + len).next_multiple_of(4);
                let path = format!("{}/{name}", path.join("/"));
                assert_eq!(properties.insert(path, value), None);
            }
            9 => break,
            other => panic!("the tree has the token {other}"),
        }
    }
    properties
}

/// The properties that `tree-init` logged.
fn logged(output: &str) -> Properties {
    let lines = output.lines().filter_map(|line| {
        let line = line.split_once("property ")?.1.strip_suffix(" end")?;
        line.split_once(' ')
    });
    lines
        .map(|(path, value)| {
            let digits = value.as_bytes().chunks(2);
            let bytes = digits.map(|pair| {
                let pair = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(pair, 16).unwrap()
            });
            (path.to_owned(), bytes.collect())
        })
        .collect()
}

#[test]
fn the_guest_s_kernel_reads_the_device_tree_that_ap_wrote() {
    let image = fs::read(kernel::vmlinux()).unwrap();
    let init = fs::read(guest_binary::build("tree-init")).unwrap();
    let initramfs = initramfs::build(&[Entry::File {
        path: "init",
        mode: 0o755,
        contents: &init,
    }])
    .unwrap();
    let devices = [5, 6].map(|line| Device {
        address: 0xd000_0000 + u64::from(line) * 0x1000,
        line,
    });

    let vm = Vm::new(GuestMemory::new(MEMORY).unwrap()).unwrap();
    vm.add_interrupt_controllers().unwrap();
    let entry = boot::load(vm.memory(), &image, LOG_IT_ALL, &devices).unwrap();
    boot::load_initramfs(vm.memory(), &entry, &initramfs).unwrap();
    let mut written = written(vm.memory());
    let mut vcpu = vm.create_vcpu().unwrap();
    vm.expose_cpu_features(&vcpu).unwrap();
    boot::enter(&vcpu, &entry).unwrap();
    let mut serial = Serial::new();
    let stop = vcpu.run(TIMEOUT, &mut serial, &mut ()).unwrap();
    let output = String::from_utf8_lossy(serial.output());
    assert_eq!(stop, Stop::Shutdown, "printed:\n{output}");

    assert_eq!(written.remove(SEED).unwrap().len(), 64);
    // The kernel gives each node its name as a property too.
    let mut read = logged(&output);
    read.retain(|path, _| written.contains_key(path) || !path.ends_with("/name"));
    assert_eq!(read, written, "printed:\n{output}");
    assert_eq!(
        read["/chosen/bootargs"],
        b"console=ttyS0 printk.devkmsg=on\0"
    );
}
