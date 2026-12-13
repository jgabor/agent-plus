//! Pure-Rust, encode-only AV1 Main Profile (8-bit 4:2:0, 64x64 superblocks,
//! 1 tile) encoder.

#![forbid(unsafe_code)]

mod bitwriter;
mod cdf;
mod coeff;
mod encoder;
mod intra;
mod obu;
mod quant;
mod range;
mod tables;
mod transform;

pub use encoder::{
    Config, DEFAULT_BASE_Q_IDX, DEFAULT_HEIGHT, DEFAULT_WIDTH, Encoder, Error, Frame,
    SUPERBLOCK_SIZE,
};
