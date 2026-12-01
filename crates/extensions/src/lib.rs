//! Reads the extensions an Agentfile installs.

#![forbid(unsafe_code)]

pub mod json;
pub mod marketplace;
pub mod mcp;
pub mod plugin;
pub mod skill;

use std::io::{self, Read};

/// The first bytes of `file`, as many as it has up to `max + 1`. The one byte
/// past `max` tells a file that fits from one that doesn't.
pub(crate) fn bounded(file: impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}
