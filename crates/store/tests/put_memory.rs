//! Putting a layer holds no second copy of it. A build puts the harness layer
//! of hundreds of megabytes, and a proof builds several agents side by side
//! under one memory limit.
//!
//! This binary counts the heap, so it holds this one test, and no other runs
//! beside it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use store::Layers;

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let held = HELD.fetch_add(by, Ordering::SeqCst) + by;
    PEAK.fetch_max(held, Ordering::SeqCst);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            grew(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            grew(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        HELD.fetch_sub(layout.size(), Ordering::SeqCst);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, size) };
        if !moved.is_null() {
            // Counted as both at once, as a copy to a new place holds them.
            grew(size);
            HELD.fetch_sub(layout.size(), Ordering::SeqCst);
        }
        moved
    }
}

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

    let before = HELD.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    layers.put(&data, 3).unwrap();
    let held = PEAK.load(Ordering::SeqCst) - before;

    assert!(
        held < data.len() / 2,
        "putting {} bytes held {held} more",
        data.len()
    );
    assert_eq!(layers.get(&store::sha256(&data)).unwrap(), data);
}
