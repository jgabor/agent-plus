//! Putting a layer holds no second copy of it. A build puts a harness layer
//! of hundreds of megabytes, and a proof builds several agents side by side
//! under one memory limit. The test counts what its thread allocates.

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
    // Text that compresses well, so that its frame is small beside it.
    let data: Vec<u8> = (0..1u32 << 20)
        .flat_map(|line| format!("line {line:>26}\n").into_bytes())
        .collect();
    assert_eq!(data.len(), 32 << 20);

    let (put, held) = peak(|| layers.put(&data, 3));
    put.unwrap();

    assert!(
        held < data.len() / 2,
        "putting {} bytes held {held} more",
        data.len()
    );
    assert_eq!(layers.get(&store::sha256(&data)).unwrap(), data);
}
