//! Places for a command's output that fail the command's writes.

#[cfg(target_os = "linux")]
use std::fs::File;
use std::io::{self, Write};
use std::process::Stdio;

/// A file that every write to fails, as on a full disk.
#[cfg(target_os = "linux")]
pub fn full() -> Stdio {
    File::options()
        .write(true)
        .open("/dev/full")
        .unwrap()
        .into()
}

/// A pipe that nothing reads. A child that another test forks holds a copy
/// of the read end until it execs, so this writes until no copy is left.
pub fn unread() -> Stdio {
    let (reader, mut writer) = io::pipe().unwrap();
    drop(reader);
    let error = loop {
        if let Err(error) = writer.write_all(&[0; 4096]) {
            break error;
        }
    };
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    writer.into()
}
