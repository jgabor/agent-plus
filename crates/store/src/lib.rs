//! The local store's layers, the zstd frames they're kept in, the agents
//! built from them, and the grants you approved, in pure Rust.
//!
//! The encoder is `structured-zstd`'s, which follows zstd's levels, and the
//! decoder is `ruzstd`'s. A frame is a standard zstd frame, and any zstd
//! decoder reads it.

#![forbid(unsafe_code)]

use std::io::{self, Read, Write};

use ruzstd::decoding::StreamingDecoder;
use structured_zstd::encoding::{CompressionLevel, StreamingEncoder};

mod agents;
mod approvals;
mod layers;
mod repositories;
mod runs;

pub use agents::{
    Agent, AgentLock, Agents, DEFAULT_EDITION, Declared, HeldLayers, Kind, Layer, Listed, Recorded,
    Sealed, Unreadable, names_image, read_record, record_text, valid_name,
};
pub use approvals::{Approvals, Subject};
pub use layers::{
    FileLock, LayerWriter, Layers, WrittenLayer, create_private_dir, hex, is_digest, kernels,
    names, open_lock, remove_unfinished, replace, replace_locked, sha256,
};
pub use repositories::{Repositories, state};
pub use runs::{
    Forward, Held, ListedRuns, NAME_ALPHABET, NAME_LEN, PendingShare, Run, Runs, TranscriptMark,
    moved, random_name, record_chain, record_exit, record_ports, remove_tree, remove_tree_in,
    valid_run_name,
};

/// Compresses `data` into one zstd frame at a zstd level: `1` to `22`, or a
/// fast mode from `-1` to `-7`. The frame carries a content checksum. It is
/// the frame that a layer of `data` is kept in at that level.
pub fn compress(data: &[u8], level: i8) -> Vec<u8> {
    let mut encoder = encoder(Vec::new(), level);
    encoder
        .write_all(data)
        .and_then(|()| encoder.finish())
        .expect("compressing into memory doesn't fail")
}

/// An encoder of one zstd frame into `drain`, as [`compress`] describes. Its
/// frame is the same however its input is split into writes.
pub(crate) fn encoder<W: Write>(drain: W, level: i8) -> StreamingEncoder<W> {
    let mut encoder = StreamingEncoder::new(drain, CompressionLevel::Level(level.into()));
    encoder
        .set_content_checksum(true)
        .expect("an encoder takes settings before its first write");
    encoder
}

/// Decompresses the zstd frame at the start of `frame`, and checks its content
/// checksum if it has one.
pub fn decompress(frame: &[u8]) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    decompress_to(frame, |bytes| {
        data.extend_from_slice(bytes);
        Ok(())
    })?;
    Ok(data)
}

/// Decompresses the zstd frame at the start of `frame` a piece at a time,
/// passing each piece to `out`, and checks its content checksum if it has
/// one.
pub(crate) fn decompress_to(
    frame: impl Read,
    mut out: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut decoder = StreamingDecoder::new(frame).map_err(io::Error::other)?;
    let mut piece = vec![0; 64 << 10];
    loop {
        match decoder.read(&mut piece) {
            Ok(0) => break,
            Ok(len) => out(&piece[..len])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let stored = decoder.decoder.get_checksum_from_data();
    if stored.is_some() && stored != decoder.decoder.get_calculated_checksum() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "zstd frame fails its content checksum",
        ));
    }
    Ok(())
}
