//! Inflates a zlib stream from a file a piece at a time, so reading it holds
//! one piece of the file, whatever length the file says it has.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_COMPUTE_ADLER32, TINFL_FLAG_HAS_MORE_INPUT, TINFL_FLAG_PARSE_ZLIB_HEADER,
    TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY,
};
use miniz_oxide::inflate::core::{DecompressorOxide, TINFL_LZ_DICT_SIZE, decompress};

use crate::{Error, corrupt};

/// The most of a file read at a time.
pub(crate) const CHUNK: u64 = 1 << 16;

/// What an object or a delta counts for at least, however small it is, and
/// what each block of its zlib stream after the first counts for, however
/// little it holds. To start either takes about as long as to copy this.
pub const LEAST: u64 = 16 << 10;
const BLOCK: u64 = 4 << 10;

/// How many more bytes reading objects may take, in all, where the most a
/// number holds is no limit.
pub(crate) struct Total(AtomicU64);

impl Total {
    pub(crate) fn new(bytes: u64) -> Total {
        Total(AtomicU64::new(bytes))
    }

    /// Counts an object or a delta that is about to be read, and makes
    /// `bytes`.
    pub(crate) fn take(&self, bytes: usize) -> Result<(), Error> {
        self.take_exactly((bytes as u64).max(LEAST))
    }

    fn take_exactly(&self, bytes: u64) -> Result<(), Error> {
        let take = |left: u64| match left {
            u64::MAX => Some(left),
            _ => left.checked_sub(bytes),
        };
        match (self.0).try_update(Ordering::Relaxed, Ordering::Relaxed, take) {
            Ok(_) => Ok(()),
            Err(_) => Err(corrupt(
                "the objects take more than the limit in all to read",
            )),
        }
    }
}

/// Why a stream couldn't be inflated.
pub(crate) enum Why {
    /// The file couldn't be read, or the total is spent.
    Other(Error),
    /// The file ends inside the stream.
    Short,
    NotZlib,
}

impl From<io::Error> for Why {
    fn from(error: io::Error) -> Why {
        Why::Other(error.into())
    }
}

/// A zlib stream that starts at `at` in a file, and can't go past `end`.
pub(crate) struct Stream<'a> {
    file: &'a File,
    at: u64,
    end: u64,
    total: &'a Total,
    state: Box<DecompressorOxide>,
    input: Vec<u8>,
    /// What of `input` is read but not yet inflated.
    start: usize,
    len: usize,
    /// The last of what was inflated, which the stream can refer back to,
    /// where the next goes in it, and how much before that is not yet given.
    window: Vec<u8>,
    next: usize,
    ready: usize,
    ended: bool,
}

impl<'a> Stream<'a> {
    /// Reads at most `piece` bytes of the file at a time, and counts each
    /// block after the first toward `total`.
    pub(crate) fn new(
        file: &'a File,
        at: u64,
        end: u64,
        piece: usize,
        total: &'a Total,
    ) -> Stream<'a> {
        Stream {
            file,
            at,
            end,
            total,
            state: Box::default(),
            input: vec![0; piece.max(1)],
            start: 0,
            len: 0,
            window: vec![0; TINFL_LZ_DICT_SIZE],
            next: 0,
            ready: 0,
            ended: false,
        }
    }

    /// Inflates into `output`, which mustn't be empty, reading more of the
    /// file as it needs to. Returns how many bytes it wrote, and whether the
    /// stream ended. It writes at least one byte unless the stream ends.
    pub(crate) fn next(&mut self, output: &mut [u8]) -> Result<(usize, bool), Why> {
        while self.ready == 0 && !self.ended {
            self.inflate()?;
        }
        let written = self.ready.min(output.len());
        // What is ready never wraps, because inflating stops at the end of
        // the window.
        let end = match self.next {
            0 => self.window.len(),
            next => next,
        };
        let from = end - self.ready;
        output[..written].copy_from_slice(&self.window[from..from + written]);
        self.ready -= written;
        Ok((written, self.ended && self.ready == 0))
    }

    /// Where in the file what was inflated so far ends.
    pub(crate) fn end(&self) -> u64 {
        self.at - (self.len - self.start) as u64
    }

    /// Inflates up to the end of the window, a block, or the input.
    fn inflate(&mut self) -> Result<(), Why> {
        if self.start == self.len && self.at < self.end {
            let len = (self.end - self.at).min(self.input.len() as u64) as usize;
            self.file.read_exact_at(&mut self.input[..len], self.at)?;
            self.at += len as u64;
            (self.start, self.len) = (0, len);
        }
        let input = &self.input[self.start..self.len];
        let flags = TINFL_FLAG_PARSE_ZLIB_HEADER
            | TINFL_FLAG_COMPUTE_ADLER32
            | TINFL_FLAG_HAS_MORE_INPUT
            | TINFL_FLAG_STOP_ON_BLOCK_BOUNDARY;
        let (status, read, written) =
            decompress(&mut self.state, input, &mut self.window, self.next, flags);
        self.start += read;
        self.ready = written;
        self.next = (self.next + written) % self.window.len();
        match status {
            TINFLStatus::Done => self.ended = true,
            TINFLStatus::BlockBoundary => {
                (self.total.take_exactly(BLOCK)).map_err(Why::Other)?;
            }
            // Only the end of the file leaves it nothing to do.
            TINFLStatus::NeedsMoreInput if read == 0 && written == 0 => {
                return Err(Why::Short);
            }
            TINFLStatus::NeedsMoreInput | TINFLStatus::HasMoreOutput => {}
            _ => return Err(Why::NotZlib),
        }
        Ok(())
    }
}

/// How much of `size` bytes to inflate at a time. A small object needs small
/// buffers. Zlib adds a few bytes to data it can't compress, and one byte more
/// than the size is enough to find a stream that is too long.
pub(crate) fn piece(size: usize) -> usize {
    (size as u64).saturating_add(64).min(CHUNK) as usize
}

/// What a stream inflates to, a byte at a time, until it ends or fails.
pub(crate) struct Bytes<'a> {
    stream: Stream<'a>,
    /// What was inflated last, how much of it there is, and what is next.
    piece: Vec<u8>,
    filled: usize,
    next: usize,
    ended: bool,
    /// Why it stopped before the stream ended, if it did.
    pub(crate) failed: Option<Why>,
}

impl<'a> Bytes<'a> {
    /// Inflates at most `piece` bytes of `stream` at a time, which isn't 0.
    pub(crate) fn new(stream: Stream<'a>, piece: usize) -> Bytes<'a> {
        Bytes {
            stream,
            piece: vec![0; piece],
            filled: 0,
            next: 0,
            ended: false,
            failed: None,
        }
    }
}

impl Iterator for Bytes<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        if self.next == self.filled && !self.ended {
            self.next = 0;
            (self.filled, self.ended) = self.stream.next(&mut self.piece).unwrap_or_else(|why| {
                self.failed = Some(why);
                (0, true)
            });
        }
        let byte = self.piece[..self.filled].get(self.next).copied();
        self.next += usize::from(byte.is_some());
        byte
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_limit_is_never_spent() {
        let total = Total::new(u64::MAX);
        for bytes in [usize::MAX, usize::MAX] {
            total.take(bytes).unwrap();
        }
    }
}
