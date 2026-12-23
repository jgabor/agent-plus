//! A frame that `store` writes is a zstd frame, and `store` reads it back.

/// Bytes with enough repetition for the encoder to find matches.
fn sample() -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..10_000u32 {
        data.extend_from_slice(format!("line {} of a layer\n", i % 97).as_bytes());
    }
    data
}

#[test]
fn a_frame_round_trips() {
    let data = sample();
    let frame = store::compress(&data, 3);
    assert_eq!(frame[..4], [0x28, 0xB5, 0x2F, 0xFD], "zstd frame magic");
    assert!(
        frame.len() < data.len() / 4,
        "frame is {} bytes",
        frame.len()
    );
    assert_eq!(store::decompress(&frame).unwrap(), data);
}

#[test]
fn an_empty_input_round_trips() {
    let frame = store::compress(&[], 3);
    assert_eq!(store::decompress(&frame).unwrap(), Vec::<u8>::new());
}

#[test]
fn a_corrupt_frame_is_an_error() {
    let mut frame = store::compress(&sample(), 3);
    frame[0] ^= 0xFF;
    assert!(store::decompress(&frame).is_err());
}

#[test]
fn a_frame_whose_content_fails_its_checksum_is_an_error() {
    let mut frame = store::compress(b"checksum example", 3);
    // A raw block's literal byte, past the frame and block headers.
    frame[9] ^= 1;
    assert!(store::decompress(&frame).is_err());
}

#[test]
fn every_level_makes_a_frame_that_round_trips() {
    let data = sample();
    for level in (-7..=-1).chain(1..=22) {
        let frame = store::compress(&data, level);
        assert_eq!(frame[..4], [0x28, 0xB5, 0x2F, 0xFD], "level {level}");
        assert_eq!(store::decompress(&frame).unwrap(), data, "level {level}");
    }
}

#[test]
fn a_higher_level_makes_a_smaller_frame() {
    let data = varied();
    let size = |level| store::compress(&data, level).len();
    // A fast mode trades ratio for speed, and so does each lower level.
    assert!(size(-7) > size(-1), "{} {}", size(-7), size(-1));
    assert!(size(-1) > size(1), "{} {}", size(-1), size(1));
    assert!(size(1) > size(3), "{} {}", size(1), size(3));
    assert!(size(3) > size(19), "{} {}", size(3), size(19));
}

/// The bytes of [`varied`] in a frame of the reference `zstd` 1.6.0, for each
/// of its fast modes, from `--fast=7` to `--fast=1`, and then for each of its
/// levels, from `-1` to `--ultra -22`. Each is of `zstd -c <level>`, which
/// reads the bytes from a pipe, as a layer's encoder gets them.
const REFERENCE: [usize; 29] = [
    316_834, 311_631, 306_061, 299_412, 288_507, 284_883, 281_571, 253_686, 268_223, 234_165,
    233_883, 258_295, 249_982, 241_276, 231_139, 230_968, 220_725, 213_674, 213_560, 206_886,
    195_575, 195_574, 181_372, 181_397, 181_003, 180_480, 180_480, 180_480, 180_480,
];

// spec(COMPRESSION): Levels `1` to `22` follow zstd.
// spec(COMPRESSION): Negative levels `-1` to `-7` select the fast modes, like `zstd --fast=N`.
#[test]
fn each_level_compresses_as_far_as_the_same_level_of_zstd() {
    let data = varied();
    for (level, reference) in (-7..=-1).chain(1..=22).zip(REFERENCE) {
        let size = store::compress(&data, level).len();
        // Most levels here are further than this from the next one.
        let near = reference / 400;
        assert!(
            size.abs_diff(reference) <= near,
            "level {level}: {size} bytes, and zstd makes {reference}"
        );
    }
}

/// Bytes that are neither random nor easy, so each level finds a different
/// set of matches: words picked by a fixed pseudorandom sequence.
fn varied() -> Vec<u8> {
    const WORDS: [&str; 16] = [
        "agent", "layer", "store", "guest", "host", "grant", "frame", "level", "image", "build",
        "share", "model", "shell", "token", "cache", "block",
    ];
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let mut data = Vec::new();
    while data.len() < 1 << 20 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(WORDS[(state % 16) as usize].as_bytes());
        data.push(if state.is_multiple_of(11) {
            b'\n'
        } else {
            b' '
        });
        if state.is_multiple_of(5) {
            data.extend_from_slice(format!("{}", state % 1000).as_bytes());
        }
    }
    data
}
