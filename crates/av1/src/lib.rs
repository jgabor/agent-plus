//! Pure-Rust, encode-only AV1 Main Profile (8-bit 4:2:0, 64x64 superblocks,
//! 1 tile) encoder with damage-driven inter skip, residual coding, and
//! screen-content palette mode, and a WebM writer for its frames.

#![forbid(unsafe_code)]

mod bitwriter;
mod cdf;
mod coeff;
mod encoder;
mod intra;
mod motion;
mod obu;
mod palette;
mod quant;
mod range;
mod tables;
mod transform;
mod webm;

pub use encoder::{
    Config, DEFAULT_BASE_Q_IDX, DEFAULT_DIRTY_MASK_WORDS, DEFAULT_HEIGHT, DEFAULT_WIDTH, Encoder,
    Error, Frame, MotionHint, SETTLE_BASE_Q_IDX, SUPERBLOCK_SIZE, dirty_mask_words,
};
pub use webm::{WebmError, WebmWriter};
