//! The guest's init: the work of PID 1 inside the microVM.

pub mod agent;
pub mod antigravity;
pub mod claude;
pub mod claude_trace;
pub mod clock;
pub mod codex;
pub mod codex_trace;
pub mod held;
pub mod linux;
pub mod mcp;
pub mod net;
pub mod protocol;
pub mod replay;
pub mod root;
pub mod session;
pub mod share;
pub mod transcript;

use std::ffi::{CStr, c_ulong};
use std::io;

const MS_NOSUID: c_ulong = 2;
const MS_NODEV: c_ulong = 4;
const MS_NOEXEC: c_ulong = 8;

/// One filesystem the guest needs before anything else can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mount {
    pub source: &'static CStr,
    pub target: &'static CStr,
    pub fstype: &'static CStr,
    pub flags: c_ulong,
    pub data: &'static CStr,
}

/// What the guest mounts, in order.
pub const MOUNTS: [Mount; 6] = [
    Mount {
        source: c"proc",
        target: c"/proc",
        fstype: c"proc",
        flags: MS_NOSUID | MS_NODEV | MS_NOEXEC,
        data: c"",
    },
    Mount {
        source: c"sysfs",
        target: c"/sys",
        fstype: c"sysfs",
        flags: MS_NOSUID | MS_NODEV | MS_NOEXEC,
        data: c"",
    },
    Mount {
        source: c"devtmpfs",
        target: c"/dev",
        fstype: c"devtmpfs",
        flags: MS_NOSUID,
        data: c"mode=0755",
    },
    Mount {
        source: c"devpts",
        target: c"/dev/pts",
        fstype: c"devpts",
        flags: MS_NOSUID | MS_NOEXEC,
        data: c"mode=0620,ptmxmode=0666",
    },
    Mount {
        source: c"tmpfs",
        target: c"/dev/shm",
        fstype: c"tmpfs",
        flags: MS_NOSUID | MS_NODEV,
        data: c"mode=1777",
    },
    Mount {
        source: c"tmpfs",
        target: c"/tmp",
        fstype: c"tmpfs",
        flags: MS_NOSUID | MS_NODEV,
        data: c"mode=1777",
    },
];

/// What wakes the init.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// At least one child changed state. Signals coalesce, so there may be
    /// more than one to reap.
    ChildExited,
    /// The host asked the machine to power off.
    PowerOff,
}

/// The init's connection to the host.
pub trait Channel {
    /// Blocks until something happens.
    fn next_event(&mut self) -> io::Result<Event>;
}

/// The system calls the init makes.
pub trait System {
    fn mount(&mut self, mount: &Mount) -> io::Result<()>;
    /// Points the init's standard streams at `/dev/null`, so that no program
    /// it starts writes to the console. The VMM's serial port never
    /// interrupts, so the console's terminal never drains, and once a page
    /// has gone there in all, the next write waits for good.
    fn leave_console(&mut self) -> io::Result<()>;
    /// Makes the agent's layers the root, under a writable layer, or the first
    /// root if the host attached none. It moves the filesystems in [`MOUNTS`]
    /// into it, except `/dev/shm` and `/tmp`, which it makes in the same
    /// memory as the writable layer.
    fn stack_layers(&mut self) -> io::Result<()>;
    /// Brings the loopback up. If the host attached a network device, it
    /// also sets up the link, as [`net`] says, and names `ap` as the only
    /// resolver.
    fn set_up_link(&mut self) -> io::Result<()>;
    /// Collects one exited child and returns its PID, or `None` if no child
    /// has exited.
    fn reap(&mut self) -> io::Result<Option<i32>>;
    /// Does not return on success.
    fn power_off(&mut self) -> io::Result<()>;
}

/// Runs the init until the machine powers off.
///
/// Every failure powers off too, because PID 1 exiting would panic the
/// kernel. Returns only if the power-off itself returns.
pub fn run(system: &mut impl System, channel: &mut impl Channel) -> io::Result<()> {
    let result = serve(system, channel);
    system.power_off()?;
    result
}

fn serve(system: &mut impl System, channel: &mut impl Channel) -> io::Result<()> {
    for mount in &MOUNTS {
        system.mount(mount)?;
    }
    system.leave_console()?;
    system.stack_layers()?;
    system.set_up_link()?;
    loop {
        match channel.next_event()? {
            Event::ChildExited => while system.reap()?.is_some() {},
            Event::PowerOff => return Ok(()),
        }
    }
}
