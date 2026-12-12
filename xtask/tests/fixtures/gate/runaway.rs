#[test]
fn runaway() {
    let mut blocks = Vec::new();
    for _ in 0..2048 {
        blocks.push(vec![1u8; 1 << 20]);
    }
    assert_eq!(blocks.len(), 2048);
}
