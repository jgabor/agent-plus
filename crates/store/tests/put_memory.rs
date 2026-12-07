//! Putting a layer holds no second copy of it, and no copy of its frame. A
//! build puts a harness layer of hundreds of megabytes, and a proof builds
//! several agents side by side under one memory limit. Each test counts what
//! its thread allocates.

use std::fs;
use std::path::Path;

use counting_alloc::{Counting, peak};
use store::Layers;

#[global_allocator]
static COUNTING: Counting = Counting;

#[test]
fn putting_a_layer_holds_no_second_copy_of_it() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("put-memory");
    let _ = fs::remove_dir_all(&dir);
    let layers = Layers::new(&dir);
    // Bytes that don't compress, so that a frame of them is as large as they
    // are.
    let data = noise(32 << 20);

    let (put, held) = peak(|| layers.put(&data, 3));
    put.unwrap();

    assert!(
        held < data.len() / 4,
        "putting {} bytes held {held} more",
        data.len()
    );
    assert_eq!(layers.get(&store::sha256(&data)).unwrap(), data);
}

/// `len` bytes from a fixed pseudorandom sequence.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(&state.to_le_bytes());
    }
    data.truncate(len);
    data
}
