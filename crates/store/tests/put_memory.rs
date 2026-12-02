//! Putting a layer holds no second copy of it. A build puts a harness layer
//! of hundreds of megabytes, and a proof builds several agents side by side
//! under one memory limit. Each test counts what its thread allocates.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;
use std::path::Path;

use store::Layers;

/// Counts the bytes each thread holds, and the most it has held.
struct Counting;

thread_local! {
    static HELD: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn count(change: isize) {
    let _ = HELD.try_with(|held| {
        held.set(held.get() + change);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(held.get())));
    });
}

// SAFETY: every call passes its arguments to `System` unchanged, and returns
// what `System` returned. Counting touches no memory that it hands out.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `GlobalAlloc`, which is
        // the contract of `System` too.
        let at = unsafe { System.alloc(layout) };
        if !at.is_null() {
            count(layout.size() as isize);
        }
        at
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `GlobalAlloc`, which is
        // the contract of `System` too.
        let at = unsafe { System.alloc_zeroed(layout) };
        if !at.is_null() {
            count(layout.size() as isize);
        }
        at
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: the caller keeps the contract of `GlobalAlloc`, which is
        // the contract of `System` too.
        unsafe { System.dealloc(at, layout) };
        count(-(layout.size() as isize));
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `GlobalAlloc`, which is
        // the contract of `System` too.
        let moved = unsafe { System.realloc(at, layout, size) };
        if !moved.is_null() {
            count(size as isize - layout.size() as isize);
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

    let start = HELD.with(Cell::get);
    PEAK.with(|peak| peak.set(start));
    layers.put(&data, 3).unwrap();
    let held = (PEAK.with(Cell::get) - start) as usize;

    assert!(
        held < data.len() / 2,
        "putting {} bytes held {held} more",
        data.len()
    );
    assert_eq!(layers.get(&store::sha256(&data)).unwrap(), data);
}
