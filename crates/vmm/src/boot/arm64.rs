//! Loads an arm64 `Image`, the kernel's flat binary, and describes the machine
//! to it in a device tree, as `Documentation/arch/arm64/booting.rst` asks.

use super::{Device, Error, LINES, PAGE_SIZE, check_command_line, u32_at, u64_at, write_initramfs};
#[cfg(target_os = "macos")]
use crate::Vcpu;
use crate::serial::REGISTERS;
use crate::{GuestMemory, OutOfBounds, sys};
#[cfg(target_os = "macos")]
use std::io;

const HEADER_SIZE: usize = 64;
const MAGIC: u32 = u32::from_le_bytes(*b"ARM\x64");
/// The bit of the header's flags that a big-endian kernel sets.
const BIG_ENDIAN: u64 = 1;
/// The kernel goes at an offset of its own from an address that is a multiple
/// of this.
const KERNEL_ALIGNMENT: u64 = 2 << 20;
const KERNEL_BASE: u64 = KERNEL_ALIGNMENT;
/// Where the device tree goes, which is below the kernel, and in memory that
/// the kernel can map.
pub const DEVICE_TREE_ADDRESS: u64 = 0x1_0000;

// Where the guest finds what isn't a virtio device. It is above the most RAM a
// guest can grow to, and below the virtio devices.
/// The interrupt controller's distributor, and its 64 KiB of registers.
pub(crate) const DISTRIBUTOR: u64 = 0xc000_0000;
const DISTRIBUTOR_SIZE: u64 = 0x1_0000;
/// The interrupt controller's redistributor for the one vCPU, which is two
/// frames of 64 KiB.
pub(crate) const REDISTRIBUTOR: u64 = 0xc200_0000;
const REDISTRIBUTOR_SIZE: u64 = 0x2_0000;
pub(crate) const SERIAL: u64 = 0xcf00_0000;

/// How every command line starts: with the serial port as the console.
const CONSOLE: &str = "console=ttyS0";
/// The clock of a PC's serial port, which its divisor counts from.
const SERIAL_CLOCK: u32 = 1_843_200;
/// How much randomness the kernel gets for its own generator, in place of what
/// a CPU's instruction would give.
const SEED_SIZE: usize = 64;

/// The interrupt controller's name for itself in the device tree.
const INTERRUPT_CONTROLLER: u32 = 1;
// What an interrupt in the device tree is made of.
const SHARED: u32 = 0;
const PER_CPU: u32 = 1;
const EDGE_RISING: u32 = 1;
const LEVEL_HIGH: u32 = 4;
/// The timer's interrupts, in the order its node gives them: the secure
/// physical timer's, the physical one's, the virtual one's, which the guest
/// uses, and the hypervisor's.
const TIMER_INTERRUPTS: [u32; 4] = [13, 14, 11, 10];

/// A loaded kernel, ready to be entered.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub(crate) address: u64,
    /// The first address after the kernel, including its zeroed tail.
    kernel_end: u64,
    /// Where the device tree has the initramfs's first address, and the first
    /// address after it.
    initramfs: [u64; 2],
}

/// Loads the `Image` `file` and its device tree into `memory`, which must be
/// zeroed, as a new [`GuestMemory`] is. Nothing clears the kernel's tail. The
/// kernel and the device tree hold only the memory the guest boots with. The
/// kernel is told of the serial port and of `devices`, and `arguments` end
/// its command line.
pub fn load(
    memory: &GuestMemory,
    file: &[u8],
    arguments: &str,
    devices: &[Device],
) -> Result<Entry, Error> {
    let header = file
        .get(..HEADER_SIZE)
        .ok_or(Error::Malformed("shorter than an arm64 Image's header"))?;
    if u32_at(header, 56) != MAGIC {
        return Err(Error::Malformed("no arm64 Image magic"));
    }
    if u64_at(header, 24) & BIG_ENDIAN != 0 {
        return Err(Error::Malformed("not little-endian"));
    }
    let offset = u64_at(header, 8);
    if offset >= KERNEL_ALIGNMENT {
        return Err(Error::Malformed("the kernel's offset is too large"));
    }
    let size = u64_at(header, 16);
    if size < file.len() as u64 {
        return Err(Error::Malformed("the file is larger than its kernel"));
    }
    let address = KERNEL_BASE + offset;
    let kernel_end = address
        .checked_add(size)
        .filter(|end| *end <= memory.boot_size() as u64)
        .ok_or(OutOfBounds {
            address,
            len: size as usize,
        })?;
    memory.write(address, file)?;

    let mut command_line = CONSOLE.to_owned();
    if !arguments.is_empty() {
        command_line.push(' ');
        command_line.push_str(arguments);
    }
    check_command_line(&command_line)?;
    let seed = sys::random().map_err(|_| Error::Malformed("no random seed for the kernel"))?;
    let (tree, initramfs) = device_tree(memory.boot_size() as u64, &command_line, &seed, devices);
    if DEVICE_TREE_ADDRESS + tree.len() as u64 > KERNEL_BASE {
        return Err(Error::Memory(OutOfBounds {
            address: DEVICE_TREE_ADDRESS,
            len: tree.len(),
        }));
    }
    memory.write(DEVICE_TREE_ADDRESS, &tree)?;
    Ok(Entry {
        address,
        kernel_end,
        initramfs: initramfs.map(|offset| DEVICE_TREE_ADDRESS + offset as u64),
    })
}

/// Puts an initramfs at the top of the memory the guest boots with, clear of
/// the kernel, and tells the kernel where it is. Call it after [`load`].
pub fn load_initramfs(memory: &GuestMemory, entry: &Entry, image: &[u8]) -> Result<(), Error> {
    let start = write_initramfs(memory, entry.kernel_end, image)?;
    let end = start + image.len() as u64;
    for (at, address) in entry.initramfs.into_iter().zip([start, end]) {
        memory.write(at, &address.to_be_bytes())?;
    }
    Ok(())
}

/// The device tree of a machine with `memory` bytes of RAM at address 0, and
/// where in it the initramfs's two addresses go, which are 0 until then.
fn device_tree(
    memory: u64,
    command_line: &str,
    seed: &[u8; SEED_SIZE],
    devices: &[Device],
) -> (Vec<u8>, [usize; 2]) {
    let mut tree = Tree::default();
    let mut initramfs = [0; 2];
    tree.node("", |tree| {
        tree.cells("#address-cells", &[2]);
        tree.cells("#size-cells", &[2]);
        tree.cells("interrupt-parent", &[INTERRUPT_CONTROLLER]);
        tree.strings("compatible", &["linux,dummy-virt"]);
        tree.node("chosen", |tree| {
            tree.strings("bootargs", &[command_line]);
            tree.property("rng-seed", seed);
            initramfs = ["linux,initrd-start", "linux,initrd-end"]
                .map(|name| tree.property(name, &0_u64.to_be_bytes()));
        });
        tree.node("memory@0", |tree| {
            tree.strings("device_type", &["memory"]);
            tree.addresses("reg", &[0, memory]);
        });
        tree.node("cpus", |tree| {
            tree.cells("#address-cells", &[1]);
            tree.cells("#size-cells", &[0]);
            tree.node("cpu@0", |tree| {
                tree.strings("device_type", &["cpu"]);
                tree.strings("compatible", &["arm,armv8"]);
                tree.strings("enable-method", &["psci"]);
                tree.cells("reg", &[0]);
            });
        });
        tree.node("psci", |tree| {
            tree.strings("compatible", &["arm,psci-0.2"]);
            tree.strings("method", &["hvc"]);
        });
        tree.node(&format!("interrupt-controller@{DISTRIBUTOR:x}"), |tree| {
            tree.strings("compatible", &["arm,gic-v3"]);
            tree.property("interrupt-controller", &[]);
            tree.cells("#interrupt-cells", &[3]);
            tree.cells("phandle", &[INTERRUPT_CONTROLLER]);
            tree.addresses(
                "reg",
                &[
                    DISTRIBUTOR,
                    DISTRIBUTOR_SIZE,
                    REDISTRIBUTOR,
                    REDISTRIBUTOR_SIZE,
                ],
            );
        });
        tree.node("timer", |tree| {
            tree.strings("compatible", &["arm,armv8-timer"]);
            tree.property("always-on", &[]);
            let interrupts = TIMER_INTERRUPTS.map(|number| [PER_CPU, number, LEVEL_HIGH]);
            tree.cells("interrupts", interrupts.as_flattened());
        });
        tree.node(&format!("serial@{SERIAL:x}"), |tree| {
            tree.strings("compatible", &["ns16550a"]);
            tree.addresses("reg", &[SERIAL, u64::from(REGISTERS)]);
            tree.cells("clock-frequency", &[SERIAL_CLOCK]);
        });
        for Device { address, line } in devices {
            debug_assert!(*line < u32::from(LINES));
            tree.node(&format!("virtio_mmio@{address:x}"), |tree| {
                tree.strings("compatible", &["virtio,mmio"]);
                tree.property("dma-coherent", &[]);
                tree.addresses("reg", &[*address, PAGE_SIZE]);
                tree.cells("interrupts", &[SHARED, *line, EDGE_RISING]);
            });
        }
    });
    (tree.finish(), initramfs)
}

const TREE_MAGIC: u32 = 0xd00d_feed;
const TREE_VERSION: u32 = 17;
/// The oldest version that a reader of [`TREE_VERSION`] is compatible with.
const TREE_COMPATIBLE: u32 = 16;
const TREE_HEADER_SIZE: usize = 40;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROPERTY: u32 = 3;
const END: u32 = 9;

/// A flattened device tree, as chapter 5 of the Devicetree Specification 0.4
/// lays it out. Every number in it is big-endian.
#[derive(Default)]
struct Tree {
    structure: Vec<u8>,
    names: Vec<u8>,
}

impl Tree {
    /// How far into the finished tree the structure starts: after the header,
    /// and a list of reserved memory that has only its end.
    const STRUCTURE: usize = TREE_HEADER_SIZE + 16;

    fn node(&mut self, name: &str, inside: impl FnOnce(&mut Self)) {
        self.cell(BEGIN_NODE);
        self.structure.extend_from_slice(name.as_bytes());
        self.structure.push(0);
        self.pad();
        inside(self);
        self.cell(END_NODE);
    }

    /// Adds a property, and returns where its value is in the finished tree.
    fn property(&mut self, name: &str, value: &[u8]) -> usize {
        let name = [name.as_bytes(), &[0]].concat();
        let known = (self.names.windows(name.len())).position(|known| known == name);
        let at = known.unwrap_or_else(|| {
            self.names.extend_from_slice(&name);
            self.names.len() - name.len()
        });
        self.cell(PROPERTY);
        self.cell(value.len() as u32);
        self.cell(at as u32);
        let start = Self::STRUCTURE + self.structure.len();
        self.structure.extend_from_slice(value);
        self.pad();
        start
    }

    fn cells(&mut self, name: &str, cells: &[u32]) {
        let value: Vec<u8> = cells.iter().flat_map(|cell| cell.to_be_bytes()).collect();
        self.property(name, &value);
    }

    /// A property of addresses and sizes, which take two cells each.
    fn addresses(&mut self, name: &str, values: &[u64]) {
        let value: Vec<u8> = values.iter().flat_map(|one| one.to_be_bytes()).collect();
        self.property(name, &value);
    }

    /// A property of strings, each ended by a NUL.
    fn strings(&mut self, name: &str, strings: &[&str]) {
        let value: Vec<u8> = (strings.iter())
            .flat_map(|string| string.bytes().chain([0]))
            .collect();
        self.property(name, &value);
    }

    fn cell(&mut self, cell: u32) {
        self.structure.extend_from_slice(&cell.to_be_bytes());
    }

    fn pad(&mut self) {
        let padded = self.structure.len().next_multiple_of(4);
        self.structure.resize(padded, 0);
    }

    fn finish(mut self) -> Vec<u8> {
        self.cell(END);
        let names = Self::STRUCTURE + self.structure.len();
        let header = [
            TREE_MAGIC,
            (names + self.names.len()) as u32,
            Self::STRUCTURE as u32,
            names as u32,
            TREE_HEADER_SIZE as u32,
            TREE_VERSION,
            TREE_COMPATIBLE,
            0,
            self.names.len() as u32,
            self.structure.len() as u32,
        ];
        let mut tree: Vec<u8> = header.iter().flat_map(|cell| cell.to_be_bytes()).collect();
        tree.resize(Self::STRUCTURE, 0);
        tree.extend_from_slice(&self.structure);
        tree.extend_from_slice(&self.names);
        tree
    }
}

/// Puts `vcpu` in the state the arm64 boot protocol starts a kernel in: EL1,
/// the MMU off, every interrupt masked, and the device tree's address in
/// `x0`.
#[cfg(target_os = "macos")]
pub fn enter(vcpu: &Vcpu, entry: &Entry) -> io::Result<()> {
    vcpu.start_at(entry.address, DEVICE_TREE_ADDRESS)
}

/// Has `vcpu` start at `address`, as [`enter`] starts a kernel. It is for a
/// guest that is a few instructions, and no kernel.
#[cfg(target_os = "macos")]
pub fn enter_code(vcpu: &Vcpu, address: u64) -> io::Result<()> {
    vcpu.start_at(address, 0)
}
