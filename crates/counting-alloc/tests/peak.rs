//! `peak` counts what a closure holds on its thread, and the most it held at
//! once. Each call here allocates exactly what it asserts, so the counts are
//! exact. A compiler may leave out an allocation that nothing reads, so each
//! one goes through `black_box`.

use std::hint::black_box;

use counting_alloc::{Counting, peak};

#[global_allocator]
static COUNTING: Counting = Counting;

const SIZE: usize = 1 << 20;

#[test]
fn peak_counts_the_most_a_closure_held_at_once() {
    // What the thread held before isn't counted.
    let before = black_box(vec![1u8; SIZE]);
    let (_, held) = peak(|| black_box(Vec::<u8>::with_capacity(SIZE)));
    assert_eq!(held, SIZE);
    let (_, held) = peak(|| black_box(vec![0u8; SIZE]));
    assert_eq!(held, SIZE);
    // What it frees is no longer held.
    let (_, held) = peak(|| {
        drop(black_box(vec![0u8; SIZE]));
        black_box(vec![0u8; SIZE])
    });
    assert_eq!(held, SIZE);
    // What it grows holds its new size, and no longer its old one.
    let (_, held) = peak(|| {
        let mut grown = black_box(Vec::<u8>::with_capacity(SIZE));
        grown.reserve_exact(3 * SIZE);
        black_box(grown)
    });
    assert_eq!(held, 3 * SIZE);
    drop(before);
}
