//! The init against a fake host channel and fake system calls.

use guest::{Channel, Event, MOUNTS, Mount, System, run};
use std::collections::VecDeque;
use std::ffi::c_ulong;
use std::io;

#[derive(Default)]
struct FakeSystem {
    log: Vec<String>,
    exited: VecDeque<i32>,
    mount_fails: bool,
    stack_fails: bool,
    link_fails: bool,
    reap_fails: bool,
}

impl System for FakeSystem {
    fn mount(&mut self, mount: &Mount) -> io::Result<()> {
        if self.mount_fails && mount.target == c"/tmp" {
            return Err(io::Error::from_raw_os_error(1));
        }
        self.log
            .push(format!("mount {}", mount.target.to_str().unwrap()));
        Ok(())
    }

    fn leave_console(&mut self) -> io::Result<()> {
        self.log.push("leave console".to_string());
        Ok(())
    }

    fn stack_layers(&mut self) -> io::Result<()> {
        if self.stack_fails {
            return Err(io::Error::from_raw_os_error(2));
        }
        self.log.push("stack layers".to_string());
        Ok(())
    }

    fn set_up_link(&mut self) -> io::Result<()> {
        if self.link_fails {
            return Err(io::Error::from_raw_os_error(19));
        }
        self.log.push("set up link".to_string());
        Ok(())
    }

    fn reap(&mut self) -> io::Result<Option<i32>> {
        if self.reap_fails {
            return Err(io::Error::from_raw_os_error(10));
        }
        let pid = self.exited.pop_front();
        if let Some(pid) = pid {
            self.log.push(format!("reap {pid}"));
        }
        Ok(pid)
    }

    fn power_off(&mut self) -> io::Result<()> {
        self.log.push("power off".to_string());
        Ok(())
    }
}

struct FakeChannel {
    events: VecDeque<io::Result<Event>>,
    reads: usize,
}

impl FakeChannel {
    fn new(events: Vec<io::Result<Event>>) -> FakeChannel {
        FakeChannel {
            events: events.into(),
            reads: 0,
        }
    }
}

impl Channel for FakeChannel {
    fn next_event(&mut self) -> io::Result<Event> {
        self.reads += 1;
        self.events.pop_front().expect("the init read past the end")
    }
}

const MOUNTED: [&str; 6] = [
    "mount /proc",
    "mount /sys",
    "mount /dev",
    "mount /dev/pts",
    "mount /dev/shm",
    "mount /tmp",
];

#[test]
fn the_six_filesystems_are_mounted() {
    let mut system = FakeSystem::default();
    let mut channel = FakeChannel::new(vec![Ok(Event::PowerOff)]);

    run(&mut system, &mut channel).unwrap();

    assert_eq!(system.log[..MOUNTED.len()], MOUNTED);
}

#[test]
fn each_filesystem_has_its_kernel_type() {
    let types: Vec<_> = MOUNTS.iter().map(|m| m.fstype.to_str().unwrap()).collect();
    assert_eq!(
        types,
        ["proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "tmpfs"]
    );
}

#[test]
fn each_filesystem_has_its_flags() {
    const NOSUID: c_ulong = 2;
    const NODEV: c_ulong = 4;
    const NOEXEC: c_ulong = 8;
    let flags: Vec<_> = MOUNTS.iter().map(|m| m.flags).collect();
    assert_eq!(
        flags,
        [
            NOSUID | NODEV | NOEXEC,
            NOSUID | NODEV | NOEXEC,
            NOSUID,
            NOSUID | NOEXEC,
            NOSUID | NODEV,
            NOSUID | NODEV,
        ]
    );
}

#[test]
fn each_filesystem_has_its_mount_options() {
    let data: Vec<_> = MOUNTS.iter().map(|m| m.data.to_str().unwrap()).collect();
    assert_eq!(
        data,
        [
            "",
            "",
            "mode=0755",
            "mode=0620,ptmxmode=0666",
            "mode=1777",
            "mode=1777",
        ]
    );
}

#[test]
fn a_power_off_request_powers_off_and_stops_listening() {
    let mut system = FakeSystem::default();
    let mut channel = FakeChannel::new(vec![Ok(Event::PowerOff), Ok(Event::ChildExited)]);

    run(&mut system, &mut channel).unwrap();

    assert_eq!(system.log.last().unwrap(), "power off");
    assert_eq!(channel.reads, 1);
}

#[test]
fn one_wake_reaps_every_exited_child() {
    let mut system = FakeSystem {
        exited: [10, 11, 12].into(),
        ..FakeSystem::default()
    };
    let mut channel = FakeChannel::new(vec![Ok(Event::ChildExited), Ok(Event::PowerOff)]);

    run(&mut system, &mut channel).unwrap();

    assert_eq!(
        system.log[MOUNTED.len() + 3..],
        ["reap 10", "reap 11", "reap 12", "power off"]
    );
}

#[test]
fn the_host_is_not_heard_until_the_last_mount_is_done() {
    let mut system = FakeSystem {
        mount_fails: true,
        ..FakeSystem::default()
    };
    let mut channel = FakeChannel::new(vec![]);

    let error = run(&mut system, &mut channel).unwrap_err();

    assert_eq!(error.raw_os_error(), Some(1));
    assert_eq!(
        system.log[..MOUNTED.len() - 1],
        MOUNTED[..MOUNTED.len() - 1]
    );
    assert_eq!(system.log[MOUNTED.len() - 1..], ["power off"]);
    assert_eq!(channel.reads, 0);
}

#[test]
fn the_console_is_left_the_layers_stacked_and_the_link_set_up_before_the_host_is_heard() {
    let mut system = FakeSystem::default();
    let mut channel = FakeChannel::new(vec![Ok(Event::PowerOff)]);

    run(&mut system, &mut channel).unwrap();

    assert_eq!(system.log[..MOUNTED.len()], MOUNTED);
    assert_eq!(
        system.log[MOUNTED.len()..],
        ["leave console", "stack layers", "set up link", "power off"]
    );
    assert_eq!(channel.reads, 1);
}

#[test]
fn a_failed_link_powers_off_before_the_host_is_heard() {
    let mut system = FakeSystem {
        link_fails: true,
        ..FakeSystem::default()
    };
    let mut channel = FakeChannel::new(vec![]);

    let error = run(&mut system, &mut channel).unwrap_err();

    assert_eq!(error.raw_os_error(), Some(19));
    assert_eq!(
        system.log[MOUNTED.len()..],
        ["leave console", "stack layers", "power off"]
    );
    assert_eq!(channel.reads, 0);
}

#[test]
fn a_failed_stack_powers_off_before_the_host_is_heard() {
    let mut system = FakeSystem {
        stack_fails: true,
        ..FakeSystem::default()
    };
    let mut channel = FakeChannel::new(vec![]);

    let error = run(&mut system, &mut channel).unwrap_err();

    assert_eq!(error.raw_os_error(), Some(2));
    assert_eq!(system.log[MOUNTED.len()..], ["leave console", "power off"]);
    assert_eq!(channel.reads, 0);
}

#[test]
fn a_lost_channel_powers_off() {
    let mut system = FakeSystem::default();
    let mut channel = FakeChannel::new(vec![Err(io::ErrorKind::BrokenPipe.into())]);

    let error = run(&mut system, &mut channel).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(system.log.last().unwrap(), "power off");
}

#[test]
fn a_failed_reap_powers_off() {
    let mut system = FakeSystem {
        reap_fails: true,
        ..FakeSystem::default()
    };
    let mut channel = FakeChannel::new(vec![Ok(Event::ChildExited)]);

    let error = run(&mut system, &mut channel).unwrap_err();

    assert_eq!(error.raw_os_error(), Some(10));
    assert_eq!(system.log.last().unwrap(), "power off");
}
