//! Loads an arm64 `Image`, the kernel's flat binary, and describes the machine
//! to it in a device tree, as `Documentation/arch/arm64/booting.rst` asks.

use super::{Device, Error, LINES, PAGE_SIZE, check_command_line, u32_at, u64_at, write_initramfs};
#[cfg(target_os = "macos")]
use crate::Vcpu;
use crate::serial::REGISTERS;
use crate::{GuestMemory, OutOfBounds, sys};
use std::io;
use std::ops::Range;
use vm_fdt::FdtWriter;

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
/// frames of 64 KiB. Hypervisor.framework keeps the 32 MiB from here for it.
pub(crate) const REDISTRIBUTOR: u64 = 0xc200_0000;
const REDISTRIBUTOR_SIZE: u64 = 0x2_0000;
pub(crate) const SERIAL: u64 = 0xcf00_0000;
/// The clock that keeps the date, a PL031, and its 4 KiB of registers.
pub(crate) const CLOCK: u64 = 0xcf00_1000;
pub(crate) const CLOCK_SIZE: u64 = PAGE_SIZE;

/// How every command line starts: with the serial port as the console.
const CONSOLE: &str = "console=ttyS0";
/// The clock of a PC's serial port, which its divisor counts from.
const SERIAL_CLOCK: u32 = 1_843_200;
/// The rate of the clock that drives the registers of a PL031. The kernel's
/// bus code needs the clock to exist, and never reads its rate.
const BUS_CLOCK_RATE: u32 = 24_000_000;
/// How much randomness the kernel gets for its own generator, in place of what
/// a CPU's instruction would give.
const SEED_SIZE: usize = 64;

// What the device tree's other nodes name these by.
const INTERRUPT_CONTROLLER: u32 = 1;
const BUS_CLOCK: u32 = 2;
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
    // What the device tree says, for `load_initramfs` to write it again.
    command_line: String,
    devices: Vec<Device>,
}

/// Loads the `Image` `file` and its device tree into `memory`, which must be
/// zeroed, as a new [`GuestMemory`] is. Nothing clears the kernel's tail. The
/// device tree names only the memory the guest boots with, the serial port, the
/// clock, and `devices`, and `arguments` end the kernel's command line.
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
    let entry = Entry {
        address,
        kernel_end,
        command_line,
        devices: devices.to_vec(),
    };
    write_device_tree(memory, &entry, None)?;
    Ok(entry)
}

/// Puts an initramfs at the top of the memory the guest boots with, clear of
/// the kernel, and tells the kernel where it is. Call it after [`load`].
pub fn load_initramfs(memory: &GuestMemory, entry: &Entry, image: &[u8]) -> Result<(), Error> {
    let start = write_initramfs(memory, entry.kernel_end, image)?;
    write_device_tree(memory, entry, Some(start..start + image.len() as u64))
}

/// Writes the device tree, in place of any that is there.
fn write_device_tree(
    memory: &GuestMemory,
    entry: &Entry,
    initramfs: Option<Range<u64>>,
) -> Result<(), Error> {
    let tree = device_tree(memory.boot_size() as u64, entry, initramfs)
        .map_err(|_| Error::Malformed("no device tree for its machine"))?;
    if DEVICE_TREE_ADDRESS + tree.len() as u64 > KERNEL_BASE {
        return Err(Error::Memory(OutOfBounds {
            address: DEVICE_TREE_ADDRESS,
            len: tree.len(),
        }));
    }
    memory.write(DEVICE_TREE_ADDRESS, &tree)?;
    Ok(())
}

/// The device tree of a machine that boots with `memory` bytes of RAM at
/// address 0.
fn device_tree(memory: u64, entry: &Entry, initramfs: Option<Range<u64>>) -> io::Result<Vec<u8>> {
    let seed: [u8; SEED_SIZE] = sys::random()?;
    let mut tree = FdtWriter::new().map_err(io::Error::other)?;
    describe(&mut tree, memory, entry, &seed, initramfs).map_err(io::Error::other)?;
    tree.finish().map_err(io::Error::other)
}

fn describe(
    tree: &mut FdtWriter,
    memory: u64,
    entry: &Entry,
    seed: &[u8],
    initramfs: Option<Range<u64>>,
) -> Result<(), vm_fdt::Error> {
    let root = tree.begin_node("")?;
    tree.property_u32("#address-cells", 2)?;
    tree.property_u32("#size-cells", 2)?;
    tree.property_u32("interrupt-parent", INTERRUPT_CONTROLLER)?;
    tree.property_string("compatible", "linux,dummy-virt")?;

    let chosen = tree.begin_node("chosen")?;
    tree.property_string("bootargs", &entry.command_line)?;
    tree.property("rng-seed", seed)?;
    if let Some(Range { start, end }) = initramfs {
        tree.property_u64("linux,initrd-start", start)?;
        tree.property_u64("linux,initrd-end", end)?;
    }
    tree.end_node(chosen)?;

    let ram = tree.begin_node("memory@0")?;
    tree.property_string("device_type", "memory")?;
    tree.property_array_u64("reg", &[0, memory])?;
    tree.end_node(ram)?;

    let cpus = tree.begin_node("cpus")?;
    tree.property_u32("#address-cells", 1)?;
    tree.property_u32("#size-cells", 0)?;
    let cpu = tree.begin_node("cpu@0")?;
    tree.property_string("device_type", "cpu")?;
    tree.property_string("compatible", "arm,armv8")?;
    tree.property_string("enable-method", "psci")?;
    tree.property_u32("reg", 0)?;
    tree.end_node(cpu)?;
    tree.end_node(cpus)?;

    let firmware = tree.begin_node("psci")?;
    tree.property_string("compatible", "arm,psci-0.2")?;
    tree.property_string("method", "hvc")?;
    tree.end_node(firmware)?;

    let controller = tree.begin_node(&format!("interrupt-controller@{DISTRIBUTOR:x}"))?;
    tree.property_string("compatible", "arm,gic-v3")?;
    tree.property_null("interrupt-controller")?;
    tree.property_u32("#interrupt-cells", 3)?;
    tree.property_phandle(INTERRUPT_CONTROLLER)?;
    tree.property_array_u64(
        "reg",
        &[
            DISTRIBUTOR,
            DISTRIBUTOR_SIZE,
            REDISTRIBUTOR,
            REDISTRIBUTOR_SIZE,
        ],
    )?;
    tree.end_node(controller)?;

    let timer = tree.begin_node("timer")?;
    tree.property_string("compatible", "arm,armv8-timer")?;
    tree.property_null("always-on")?;
    let interrupts = TIMER_INTERRUPTS.map(|number| [PER_CPU, number, LEVEL_HIGH]);
    tree.property_array_u32("interrupts", interrupts.as_flattened())?;
    tree.end_node(timer)?;

    // It has no interrupt, so the kernel polls it.
    let serial = tree.begin_node(&format!("serial@{SERIAL:x}"))?;
    tree.property_string("compatible", "ns16550a")?;
    tree.property_array_u64("reg", &[SERIAL, u64::from(REGISTERS)])?;
    tree.property_u32("clock-frequency", SERIAL_CLOCK)?;
    tree.end_node(serial)?;

    let bus_clock = tree.begin_node("apb-pclk")?;
    tree.property_string("compatible", "fixed-clock")?;
    tree.property_u32("#clock-cells", 0)?;
    tree.property_u32("clock-frequency", BUS_CLOCK_RATE)?;
    tree.property_phandle(BUS_CLOCK)?;
    tree.end_node(bus_clock)?;

    // It has no interrupt, so the kernel sets no alarm on it.
    let clock = tree.begin_node(&format!("rtc@{CLOCK:x}"))?;
    let models = ["arm,pl031", "arm,primecell"].map(String::from);
    tree.property_string_list("compatible", models.into())?;
    tree.property_array_u64("reg", &[CLOCK, CLOCK_SIZE])?;
    tree.property_u32("clocks", BUS_CLOCK)?;
    tree.property_string("clock-names", "apb_pclk")?;
    tree.end_node(clock)?;

    for Device { address, line } in &entry.devices {
        debug_assert!(*line < u32::from(LINES));
        let device = tree.begin_node(&format!("virtio_mmio@{address:x}"))?;
        tree.property_string("compatible", "virtio,mmio")?;
        tree.property_null("dma-coherent")?;
        tree.property_array_u64("reg", &[*address, PAGE_SIZE])?;
        tree.property_array_u32("interrupts", &[SHARED, *line, EDGE_RISING])?;
        tree.end_node(device)?;
    }
    tree.end_node(root)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boot::COMMAND_LINE_SIZE;

    const BOOT_SIZE: usize = 8 << 20;
    const SIZE: usize = 12 << 20;
    const OFFSET: u64 = 0x1000;
    /// How much memory the kernel takes, which is more than its file has.
    const KERNEL_SIZE: u64 = 0x3000;
    const DEVICES: [Device; 2] = [
        Device {
            address: 0xd000_0000,
            line: 5,
        },
        Device {
            address: 0xd000_1000,
            line: 6,
        },
    ];

    fn memory() -> GuestMemory {
        GuestMemory::growable(BOOT_SIZE, SIZE).unwrap()
    }

    fn image(offset: u64, size: u64, flags: u64) -> Vec<u8> {
        let mut file = vec![0; 0x200];
        file[8..16].copy_from_slice(&offset.to_le_bytes());
        file[16..24].copy_from_slice(&size.to_le_bytes());
        file[24..32].copy_from_slice(&flags.to_le_bytes());
        file[56..60].copy_from_slice(&MAGIC.to_le_bytes());
        file[0x100..0x104].copy_from_slice(b"code");
        file
    }

    fn load_image(file: &[u8]) -> Result<Entry, Error> {
        load(&memory(), file, "", &[])
    }

    fn read(memory: &GuestMemory, address: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        memory.read(address, &mut bytes).unwrap();
        bytes
    }

    /// The device tree in `memory`, whose header gives its size.
    fn tree(memory: &GuestMemory) -> Vec<u8> {
        let header = read(memory, DEVICE_TREE_ADDRESS, 8);
        let size = u32::from_be_bytes(header[4..8].try_into().unwrap());
        read(memory, DEVICE_TREE_ADDRESS, size as usize)
    }

    fn holds(tree: &[u8], bytes: &[u8]) -> bool {
        tree.windows(bytes.len()).any(|window| window == bytes)
    }

    fn cells<const N: usize>(values: [u64; N]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_be_bytes())
            .collect()
    }

    #[test]
    fn the_image_goes_at_its_offset_and_starts_there() {
        let memory = memory();
        let entry = load(&memory, &image(OFFSET, KERNEL_SIZE, 0), "", &[]).unwrap();
        assert_eq!(entry.address, KERNEL_BASE + OFFSET);
        assert_eq!(entry.kernel_end, KERNEL_BASE + OFFSET + KERNEL_SIZE);
        assert_eq!(read(&memory, entry.address + 0x100, 4), b"code");
    }

    #[test]
    fn a_file_that_is_no_image_it_can_enter_is_refused() {
        let mut no_magic = image(OFFSET, KERNEL_SIZE, 0);
        no_magic[56] = 0;
        for (file, reason) in [
            (
                image(OFFSET, KERNEL_SIZE, 0)[..63].to_vec(),
                "shorter than an arm64 Image's header",
            ),
            (no_magic, "no arm64 Image magic"),
            (image(OFFSET, KERNEL_SIZE, 1), "not little-endian"),
            (
                image(KERNEL_ALIGNMENT, KERNEL_SIZE, 0),
                "the kernel's offset is too large",
            ),
            (
                image(OFFSET, 0x1ff, 0),
                "the file is larger than its kernel",
            ),
        ] {
            assert_eq!(load_image(&file), Err(Error::Malformed(reason)));
        }
    }

    #[test]
    fn a_kernel_has_to_end_in_the_memory_the_guest_boots_with() {
        let room = BOOT_SIZE as u64 - KERNEL_BASE - OFFSET;
        load_image(&image(OFFSET, room, 0)).unwrap();
        for size in [room + 1, u64::MAX] {
            let error = load_image(&image(OFFSET, size, 0)).unwrap_err();
            assert!(matches!(error, Error::Memory(_)), "{error:?}");
        }
    }

    #[test]
    fn the_command_line_starts_with_the_console_and_can_be_too_long() {
        let memory = memory();
        let file = image(OFFSET, KERNEL_SIZE, 0);
        load(&memory, &file, "", &[]).unwrap();
        assert!(holds(&tree(&memory), b"console=ttyS0\0"));
        load(&memory, &file, "quiet", &[]).unwrap();
        assert!(holds(&tree(&memory), b"console=ttyS0 quiet\0"));

        let longest = COMMAND_LINE_SIZE - CONSOLE.len() - 2;
        load(&memory, &file, &"a".repeat(longest), &[]).unwrap();
        for arguments in ["a".repeat(longest + 1), "a\0b".to_owned()] {
            assert_eq!(
                load(&memory, &file, &arguments, &[]),
                Err(Error::CommandLine)
            );
        }
    }

    #[test]
    fn the_device_tree_names_the_boot_memory_and_each_device() {
        let memory = memory();
        load(&memory, &image(OFFSET, KERNEL_SIZE, 0), "", &DEVICES).unwrap();
        let tree = tree(&memory);
        assert!(holds(&tree, &cells([0, BOOT_SIZE as u64])));
        assert!(!holds(&tree, &cells([0, SIZE as u64])));
        for (name, Device { address, line }) in [
            (&b"virtio_mmio@d0000000\0"[..], DEVICES[0]),
            (b"virtio_mmio@d0001000\0", DEVICES[1]),
        ] {
            assert!(holds(&tree, name));
            assert!(holds(&tree, &cells([address, 0x1000])));
            let interrupt = [0, line, 1].map(u32::to_be_bytes);
            assert!(holds(&tree, interrupt.as_flattened()));
        }
    }

    #[test]
    fn the_device_tree_names_a_clock_that_keeps_the_date() {
        let memory = memory();
        load(&memory, &image(OFFSET, KERNEL_SIZE, 0), "", &[]).unwrap();
        let tree = tree(&memory);
        assert!(holds(&tree, b"rtc@cf001000\0"));
        assert!(holds(&tree, b"arm,pl031\0arm,primecell\0"));
        assert!(holds(&tree, &cells([0xcf00_1000, 0x1000])));
    }

    #[test]
    fn the_device_tree_has_room_for_every_line_and_the_longest_command_line() {
        let devices: Vec<Device> = (0..u32::from(LINES))
            .map(|line| Device {
                address: 0xd000_0000 + u64::from(line) * PAGE_SIZE,
                line,
            })
            .collect();
        let arguments = "a".repeat(COMMAND_LINE_SIZE - CONSOLE.len() - 2);
        load(&memory(), &image(0, KERNEL_SIZE, 0), &arguments, &devices).unwrap();
    }

    #[test]
    fn every_guest_gets_a_seed_of_its_own() {
        let seed = || {
            let memory = memory();
            load(&memory, &image(OFFSET, KERNEL_SIZE, 0), "", &[]).unwrap();
            tree(&memory)
        };
        // Nothing else in the two trees can differ.
        assert_ne!(seed(), seed());
    }

    #[test]
    fn the_initramfs_ends_the_boot_memory_and_the_device_tree_says_where_it_is() {
        let memory = memory();
        let entry = load(&memory, &image(OFFSET, KERNEL_SIZE, 0), "", &DEVICES).unwrap();
        assert!(!holds(&tree(&memory), b"linux,initrd-start\0"));

        load_initramfs(&memory, &entry, b"archive").unwrap();
        let start = BOOT_SIZE as u64 - PAGE_SIZE;
        assert_eq!(read(&memory, start, 7), b"archive");
        let tree = tree(&memory);
        for (name, address) in [
            (&b"linux,initrd-start\0"[..], start),
            (b"linux,initrd-end\0", start + 7),
        ] {
            assert!(holds(&tree, name));
            assert!(holds(&tree, &address.to_be_bytes()));
        }
        assert!(holds(&tree, &cells([DEVICES[1].address, 0x1000])));

        let room = (BOOT_SIZE as u64 - entry.kernel_end) & !(PAGE_SIZE - 1);
        let mut largest = vec![0; room as usize];
        load_initramfs(&memory, &entry, &largest).unwrap();
        largest.push(0);
        let error = load_initramfs(&memory, &entry, &largest).unwrap_err();
        assert!(matches!(error, Error::Memory(_)), "{error:?}");
    }

    #[test]
    fn what_isnt_a_virtio_device_is_clear_of_the_memory_and_the_devices() {
        const MOST_MEMORY: u64 = 2 << 30;
        const FIRST_DEVICE: u64 = 0xd000_0000;
        let mut end = MOST_MEMORY;
        for (address, size) in [
            (DISTRIBUTOR, DISTRIBUTOR_SIZE),
            (REDISTRIBUTOR, 32 << 20),
            (SERIAL, u64::from(REGISTERS)),
            (CLOCK, CLOCK_SIZE),
        ] {
            assert!(address >= end, "{address:#x} is taken");
            end = address + size;
        }
        assert!(end <= FIRST_DEVICE);
    }
}
