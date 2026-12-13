//! Bit-exact verification of `crates/av1` keyframes against `nanocodec` (`av1`
//! dev-dependency), `dav1d`, and `ffmpeg`.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use av1::{Config, DEFAULT_HEIGHT, DEFAULT_WIDTH, Encoder, Error, Frame};
use nanocodec::PlaneIndex;
use nanocodec::av1::Decoder as NanocodecDecoder;

/// Build a synthetic desktop-like 1280x800 XRGB8888 framebuffer with solid
/// background, window chrome, color gradients, crisp 1px borders, and small
/// high-contrast text-like glyphs.
fn desktop_xrgb_frame(width: usize, height: usize) -> Vec<u8> {
    let mut buf = vec![0u8; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let (r, g, b) = if y < 32 {
                // Top panel bar with horizontal gradient
                (30, 34, (44 + (x * 40 / width.max(1))) as u8)
            } else if (80..720).contains(&y) && (100..1180).contains(&x) {
                if y < 112 {
                    // Window title bar
                    (46, 52, 64)
                } else if y == 112 || x == 100 || x == 1179 || y == 719 {
                    // Crisp 1px window border
                    (136, 192, 208)
                } else if (160..660).contains(&y) && (140..1140).contains(&x) {
                    // Terminal area with crisp text-like glyph stripes
                    let row = (y - 160) % 16;
                    let col = (x - 140) % 8;
                    let line = (y - 160) / 16;
                    let ch = (x - 140) / 8;
                    let ink = (2..12).contains(&row)
                        && (1..7).contains(&col)
                        && ((line * 31 + ch * 17 + row * 7 + col * 13) % 5 == 0);
                    if ink { (236, 239, 244) } else { (24, 28, 36) }
                } else {
                    // Window margin
                    (36, 40, 50)
                }
            } else if y >= 768 {
                // Bottom partial superblock row (rows 768..800 for 1280x800)
                let grad = ((x * 255) / width.max(1)) as u8;
                (grad, 255 - grad, 180)
            } else {
                // Desktop wallpaper diagonal gradient
                let r = (20 + (x * 60 / width.max(1))) as u8;
                let g = (35 + (y * 80 / height.max(1))) as u8;
                let b = (70 + ((x + y) * 90 / (width + height).max(1))) as u8;
                (r, g, b)
            };
            let off = (y * width + x) * 4;
            buf[off] = b;
            buf[off + 1] = g;
            buf[off + 2] = r;
            buf[off + 3] = 0;
        }
    }
    buf
}

fn solid_i420(width: u32, height: u32, y: u8, u: u8, v: u8) -> Frame {
    let w = width as usize;
    let h = height as usize;
    Frame::from_i420(
        width,
        height,
        &vec![y; w * h],
        &vec![u; (w / 2) * (h / 2)],
        &vec![v; (w / 2) * (h / 2)],
    )
    .unwrap()
}

fn noise_i420(width: u32, height: u32, mut seed: u64) -> Frame {
    let mut next_u8 = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 56) as u8
    };
    let w = width as usize;
    let h = height as usize;
    let y: Vec<u8> = (0..w * h).map(|_| next_u8()).collect();
    let u: Vec<u8> = (0..(w / 2) * (h / 2)).map(|_| next_u8()).collect();
    let v: Vec<u8> = (0..(w / 2) * (h / 2)).map(|_| next_u8()).collect();
    Frame::from_i420(width, height, &y, &u, &v).unwrap()
}

/// Assert that `nanocodec::av1::Decoder` decodes `bitstream` without error and
/// matches `recon` bit-for-bit on every visible Y, U, and V sample.
fn assert_matches_nanocodec(bitstream: &[u8], recon: &Frame, label: &str) {
    let mut dec = NanocodecDecoder::new();
    let pic = dec
        .decode(bitstream)
        .unwrap_or_else(|e| panic!("{label}: nanocodec decode failed: {e:?}"));

    let y_view = pic.plane(PlaneIndex::Y).view();
    for r in 0..recon.height() {
        assert_eq!(
            &y_view.row(r)[..recon.width()],
            recon.y_row(r),
            "{label}: Y row {r} mismatch against nanocodec"
        );
    }

    let u_view = pic.plane(PlaneIndex::U).view();
    for r in 0..recon.height() / 2 {
        assert_eq!(
            &u_view.row(r)[..recon.width() / 2],
            recon.u_row(r),
            "{label}: U row {r} mismatch against nanocodec"
        );
    }

    let v_view = pic.plane(PlaneIndex::V).view();
    for r in 0..recon.height() / 2 {
        assert_eq!(
            &v_view.row(r)[..recon.width() / 2],
            recon.v_row(r),
            "{label}: V row {r} mismatch against nanocodec"
        );
    }
}

/// Wrap one AV1 temporal unit into a minimal 1-frame IVF container.
fn wrap_ivf(width: u32, height: u32, frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + 12 + frame.len());
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes()); // version
    out.extend_from_slice(&32u16.to_le_bytes()); // header size
    out.extend_from_slice(b"AV01");
    out.extend_from_slice(&(width as u16).to_le_bytes());
    out.extend_from_slice(&(height as u16).to_le_bytes());
    out.extend_from_slice(&30u32.to_le_bytes()); // timebase den
    out.extend_from_slice(&1u32.to_le_bytes()); // timebase num
    out.extend_from_slice(&1u32.to_le_bytes()); // frame count
    out.extend_from_slice(&0u32.to_le_bytes()); // unused
    // Frame header: 4-byte size + 8-byte PTS
    out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(frame);
    out
}

fn flatten_visible_i420(frame: &Frame) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.width() * frame.height() * 3 / 2);
    for r in 0..frame.height() {
        out.extend_from_slice(frame.y_row(r));
    }
    for r in 0..frame.height() / 2 {
        out.extend_from_slice(frame.u_row(r));
    }
    for r in 0..frame.height() / 2 {
        out.extend_from_slice(frame.v_row(r));
    }
    out
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("av1-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_matches_external_decoders(bitstream: &[u8], recon: &Frame, label: &str) {
    let dir = TempDir::new(label);
    let ivf = wrap_ivf(recon.width() as u32, recon.height() as u32, bitstream);
    let ivf_path = dir.path("frame.ivf");
    fs::write(&ivf_path, &ivf).unwrap();
    let expected = flatten_visible_i420(recon);

    // Check `dav1d` if available on PATH.
    if let Ok(output) = Command::new("dav1d").arg("--version").output()
        && output.status.success()
    {
        let yuv_path = dir.path("dav1d.yuv");
        let status = Command::new("dav1d")
            .args([
                "-i",
                ivf_path.to_str().unwrap(),
                "-o",
                yuv_path.to_str().unwrap(),
                "--muxer",
                "yuv",
                "-q",
            ])
            .status()
            .expect("spawn dav1d");
        assert!(status.success(), "{label}: dav1d failed with {status}");
        let decoded = fs::read(&yuv_path).unwrap();
        assert_eq!(
            decoded.len(),
            expected.len(),
            "{label}: dav1d output length mismatch"
        );
        assert_eq!(
            decoded, expected,
            "{label}: dav1d decoded pixels differ from encoder reconstructed reference"
        );
    }

    // Check `ffmpeg` if available on PATH.
    if let Ok(output) = Command::new("ffmpeg").arg("-version").output()
        && output.status.success()
    {
        let yuv_path = dir.path("ffmpeg.yuv");
        let output = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-i",
                ivf_path.to_str().unwrap(),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "yuv420p",
                yuv_path.to_str().unwrap(),
            ])
            .output()
            .expect("spawn ffmpeg");
        assert!(
            output.status.success(),
            "{label}: ffmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let decoded = fs::read(&yuv_path).unwrap();
        assert_eq!(
            decoded.len(),
            expected.len(),
            "{label}: ffmpeg output length mismatch"
        );
        assert_eq!(
            decoded, expected,
            "{label}: ffmpeg decoded pixels differ from encoder reconstructed reference"
        );
    }
}

#[test]
fn desktop_1280x800_keyframes_match_nanocodec_dav1d_and_ffmpeg() {
    let xrgb = desktop_xrgb_frame(DEFAULT_WIDTH as usize, DEFAULT_HEIGHT as usize);
    let src = Frame::from_xrgb8888(DEFAULT_WIDTH, DEFAULT_HEIGHT, &xrgb).unwrap();

    for q in [0u8, 24, 48, 96, 160] {
        let mut enc = Encoder::new(Config {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            base_q_idx: q,
        })
        .unwrap();
        let bytes = enc.encode_keyframe(&src).unwrap();
        let label = format!("desktop-1280x800-q{q}");
        assert_matches_nanocodec(&bytes, enc.reconstructed(), &label);
        assert_matches_external_decoders(&bytes, enc.reconstructed(), &label);

        if q == 0 {
            // Lossless mode must reproduce every source pixel bit-for-bit.
            assert_eq!(
                flatten_visible_i420(enc.reconstructed()),
                flatten_visible_i420(&src),
                "lossless keyframe must match source pixels identically"
            );
        } else {
            // Lossy mode should maintain good fidelity on desktop UI content.
            let mut sum_sq = 0u64;
            for r in 0..src.height() {
                for (&a, &b) in src.y_row(r).iter().zip(enc.reconstructed().y_row(r)) {
                    let d = i64::from(a) - i64::from(b);
                    sum_sq += (d * d) as u64;
                }
            }
            let mse = sum_sq as f64 / (src.width() * src.height()) as f64;
            let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10();
            assert!(
                psnr > 26.0,
                "{label}: PSNR too low ({psnr:.2} dB, bytes = {})",
                bytes.len()
            );
        }
    }
}

#[test]
fn solid_and_noisy_1280x800_keyframes_decode_bit_identically() {
    // Solid frame exercises 64x64 / 32x32 skip blocks and bottom partial superblock row.
    let solid = solid_i420(DEFAULT_WIDTH, DEFAULT_HEIGHT, 42, 128, 128);
    let mut enc = Encoder::new(Config::default()).unwrap();
    let solid_bytes = enc.encode_keyframe(&solid).unwrap();
    assert_matches_nanocodec(&solid_bytes, enc.reconstructed(), "solid-1280x800");
    assert_matches_external_decoders(&solid_bytes, enc.reconstructed(), "solid-1280x800");
    // A solid 1280x800 keyframe should compress to a tiny bitstream.
    assert!(
        solid_bytes.len() < 512,
        "solid 1280x800 keyframe unexpectedly large: {} bytes",
        solid_bytes.len()
    );

    // Pseudo-random noise stresses Golomb remainders, coeff_br, and CDF adaptation.
    let noise = noise_i420(DEFAULT_WIDTH, DEFAULT_HEIGHT, 0xCAFE_BABE_1234_5678);
    let mut enc_low_q = Encoder::new(Config {
        width: DEFAULT_WIDTH,
        height: DEFAULT_HEIGHT,
        base_q_idx: 16,
    })
    .unwrap();
    let noise_bytes = enc_low_q.encode_keyframe(&noise).unwrap();
    assert_matches_nanocodec(
        &noise_bytes,
        enc_low_q.reconstructed(),
        "noise-1280x800-q16",
    );
    assert_matches_external_decoders(
        &noise_bytes,
        enc_low_q.reconstructed(),
        "noise-1280x800-q16",
    );
}

#[test]
fn xrgb_entrypoint_and_various_dimensions_decode_bit_identically() {
    for (w, h) in [
        (2u32, 2u32),
        (24, 24),
        (40, 40),
        (48, 48),
        (56, 56),
        (64, 64),
        (130, 74),
        (320, 200),
        (800, 600),
        (1280, 800),
        (1920, 1080),
    ] {
        let xrgb = desktop_xrgb_frame(w as usize, h as usize);
        let mut enc = Encoder::new(Config {
            width: w,
            height: h,
            base_q_idx: 40,
        })
        .unwrap();
        let bytes = enc.encode_keyframe_xrgb(&xrgb).unwrap();
        let label = format!("xrgb-{w}x{h}");
        assert_matches_nanocodec(&bytes, enc.reconstructed(), &label);
        assert_matches_external_decoders(&bytes, enc.reconstructed(), &label);
    }
}

#[test]
fn extreme_q_indices_preserve_contrast_and_decode_bit_identically() {
    // High-contrast 64x64 frame: top 16 rows black (0), rest white (255).
    // At base_q_idx = 1 (dc_q = 8), a 16x16 white block below black has
    // residual = +255 -> 16x16 DCT DC = 32640 -> qcoeff = 4080 > 2047.
    let w = 64u32;
    let h = 64u32;
    let mut y = vec![255u8; (w * h) as usize];
    y[..(w as usize * 16)].fill(0);
    let u = vec![128u8; ((w / 2) * (h / 2)) as usize];
    let v = vec![128u8; ((w / 2) * (h / 2)) as usize];
    let src = Frame::from_i420(w, h, &y, &u, &v).unwrap();

    for q in [1u8, 255] {
        let mut enc = Encoder::new(Config {
            width: w,
            height: h,
            base_q_idx: q,
        })
        .unwrap();
        let bytes = enc.encode_keyframe(&src).unwrap();
        let label = format!("contrast-64x64-q{q}");
        assert_matches_nanocodec(&bytes, enc.reconstructed(), &label);
        assert_matches_external_decoders(&bytes, enc.reconstructed(), &label);

        if q == 1 {
            // Near-lossless must reconstruct the white band accurately (not clip to gray).
            for r in 16..h as usize {
                for &px in enc.reconstructed().y_row(r) {
                    assert!(
                        px >= 250,
                        "q=1 white band row {r} clipped to {px} (expected >= 250)"
                    );
                }
            }
        }
    }
}

#[test]
fn invalid_dimensions_and_buffers_return_errors() {
    for (width, height) in [(0, 800), (1281, 800), (4096, 2368), (4096, 4096)] {
        assert!(
            matches!(
                Encoder::new(Config {
                    width,
                    height,
                    base_q_idx: 48
                }),
                Err(Error::InvalidDimensions { .. })
            ),
            "expected InvalidDimensions for {width}x{height}"
        );
    }
    // Single-tile MAX_TILE_AREA boundary (4096x2304) is accepted.
    assert!(
        Config {
            width: 4096,
            height: 2304,
            base_q_idx: 48
        }
        .validate()
        .is_ok()
    );
    let mut enc = Encoder::new(Config::default()).unwrap();
    let seq = enc.sequence_header_obu();
    let frame_bytes = enc
        .encode_keyframe(&solid_i420(DEFAULT_WIDTH, DEFAULT_HEIGHT, 42, 128, 128))
        .unwrap();
    // Temporal unit starts with 2-byte Temporal Delimiter OBU (0x12, 0x00), then Sequence Header OBU.
    assert_eq!(&frame_bytes[..2], &[0x12, 0x00]);
    assert_eq!(&frame_bytes[2..2 + seq.len()], seq.as_slice());

    // Passing a valid frame with mismatched dimensions reports FrameDimensionsMismatch.
    let small = solid_i420(64, 64, 16, 128, 128);
    assert!(matches!(
        enc.encode_keyframe(&small),
        Err(Error::FrameDimensionsMismatch {
            expected_width: DEFAULT_WIDTH,
            expected_height: DEFAULT_HEIGHT,
            actual_width: 64,
            actual_height: 64,
        })
    ));

    assert!(matches!(
        enc.encode_keyframe_xrgb(&[0u8; 16]),
        Err(Error::InvalidBufferSize { .. })
    ));
}

#[test]
fn repeated_keyframes_and_non_sb_aligned_lossless_decode_bit_identically() {
    // Calling `encode_keyframe` twice on one `Encoder` must reset all state cleanly.
    let mut enc = Encoder::new(Config {
        width: 130,
        height: 74,
        base_q_idx: 36,
    })
    .unwrap();
    let f1 = noise_i420(130, 74, 0x1111_2222_3333_4444);
    let b1 = enc.encode_keyframe(&f1).unwrap();
    assert_matches_nanocodec(&b1, enc.reconstructed(), "repeat-1");
    assert_matches_external_decoders(&b1, enc.reconstructed(), "repeat-1");

    let f2 = solid_i420(130, 74, 200, 96, 160);
    let b2 = enc.encode_keyframe(&f2).unwrap();
    assert_matches_nanocodec(&b2, enc.reconstructed(), "repeat-2");
    assert_matches_external_decoders(&b2, enc.reconstructed(), "repeat-2");

    // Lossless (`base_q_idx = 0`) on small non-64-aligned frames must reproduce every source pixel.
    for (w, h) in [(2u32, 2u32), (40, 40)] {
        let src = noise_i420(w, h, 0x5555_6666_7777_8888);
        let mut lossless_enc = Encoder::new(Config {
            width: w,
            height: h,
            base_q_idx: 0,
        })
        .unwrap();
        let bytes = lossless_enc.encode_keyframe(&src).unwrap();
        let label = format!("lossless-{w}x{h}");
        assert_eq!(
            flatten_visible_i420(lossless_enc.reconstructed()),
            flatten_visible_i420(&src),
            "{label}: lossless reconstruction differs from source"
        );
        assert_matches_nanocodec(&bytes, lossless_enc.reconstructed(), &label);
        assert_matches_external_decoders(&bytes, lossless_enc.reconstructed(), &label);
    }
}
