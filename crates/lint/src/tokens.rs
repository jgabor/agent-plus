//! Token count estimation for `ap lint --cost`.
//!
//! `ap` links no tokenizer crate, because the bundled `o200k_base` vocabulary
//! pushes `binary_bytes` past its band (`tiktoken-rs` also ships C test files
//! under `fancy-regex`). Instead, [`tokens`] estimates a text's tokens as its
//! byte length divided by [`BYTES_PER_TOKEN`], rounded up, and tests compare
//! it against `bpe-openai`'s `o200k_base` oracle.

/// The number of UTF-8 bytes per estimated token.
pub const BYTES_PER_TOKEN: usize = 4;

/// Estimates the tokens for `bytes` UTF-8 bytes as `bytes` divided by
/// [`BYTES_PER_TOKEN`], rounded up.
pub fn tokens_for_bytes(bytes: usize) -> usize {
    bytes.div_ceil(BYTES_PER_TOKEN)
}

/// Estimates the tokens that `text` adds to an agent's context as its byte
/// length divided by [`BYTES_PER_TOKEN`], rounded up. The count depends only
/// on `text`, so the same text gets the same count under every `AGENT` and
/// `MODEL`.
pub fn tokens(text: &[u8]) -> usize {
    tokens_for_bytes(text.len())
}
