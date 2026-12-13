//! Shared AV1 oracle helpers (`nanocodec`, `dav1d`, `ffmpeg`) for integration tests.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use av1::Frame;
use nanocodec::PlaneIndex;
use nanocodec::av1::Decoder as NanocodecDecoder;

pub fn flatten_visible_i420(frame: &Frame) -> Vec<u8> {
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

/// Wrap one or more AV1 temporal units into an IVF container.
fn wrap_ivf_sequence(width: u32, height: u32, frames: &[&[u8]]) -> Vec<u8> {
    let total_payload: usize = frames.iter().map(|f| 12 + f.len()).sum();
    let mut out = Vec::with_capacity(32 + total_payload);
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes()); // version
    out.extend_from_slice(&32u16.to_le_bytes()); // header size
    out.extend_from_slice(b"AV01");
    out.extend_from_slice(&(width as u16).to_le_bytes());
    out.extend_from_slice(&(height as u16).to_le_bytes());
    out.extend_from_slice(&30u32.to_le_bytes()); // timebase den
    out.extend_from_slice(&1u32.to_le_bytes()); // timebase num
    out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for (pts, frame) in frames.iter().enumerate() {
        out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        out.extend_from_slice(&(pts as u64).to_le_bytes());
        out.extend_from_slice(frame);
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

/// Decode a sequence of AV1 temporal units through `nanocodec::av1::Decoder`,
/// `dav1d`, and `ffmpeg`, asserting bit-exact match with `expected_recons` on
/// every visible Y, U, and V sample of every frame.
pub fn assert_sequence_matches_decoders(
    width: u32,
    height: u32,
    bitstreams: &[&[u8]],
    expected_recons: &[&Frame],
    label: &str,
) {
    assert_eq!(bitstreams.len(), expected_recons.len());

    // 1. Sequential decode in `nanocodec::av1::Decoder`.
    let mut dec = NanocodecDecoder::new();
    for (idx, (bs, recon)) in bitstreams.iter().zip(expected_recons).enumerate() {
        let pic = dec
            .decode(bs)
            .unwrap_or_else(|e| panic!("{label} frame {idx}: nanocodec decode failed: {e:?}"));
        let y_view = pic.plane(PlaneIndex::Y).view();
        for r in 0..recon.height() {
            assert_eq!(
                &y_view.row(r)[..recon.width()],
                recon.y_row(r),
                "{label} frame {idx}: Y row {r} mismatch against nanocodec"
            );
        }
        let u_view = pic.plane(PlaneIndex::U).view();
        for r in 0..recon.height() / 2 {
            assert_eq!(
                &u_view.row(r)[..recon.width() / 2],
                recon.u_row(r),
                "{label} frame {idx}: U row {r} mismatch against nanocodec"
            );
        }
        let v_view = pic.plane(PlaneIndex::V).view();
        for r in 0..recon.height() / 2 {
            assert_eq!(
                &v_view.row(r)[..recon.width() / 2],
                recon.v_row(r),
                "{label} frame {idx}: V row {r} mismatch against nanocodec"
            );
        }
    }

    // 2. IVF decode in `dav1d` and `ffmpeg` when available on PATH.
    let dir = TempDir::new(label);
    let ivf = wrap_ivf_sequence(width, height, bitstreams);
    let ivf_path = dir.path("seq.ivf");
    fs::write(&ivf_path, &ivf).unwrap();

    let mut expected_all = Vec::new();
    for recon in expected_recons {
        expected_all.extend_from_slice(&flatten_visible_i420(recon));
    }

    if let Ok(output) = Command::new("dav1d").arg("--version").output()
        && output.status.success()
    {
        let yuv_path = dir.path("dav1d.yuv");
        let output = Command::new("dav1d")
            .args([
                "-i",
                ivf_path.to_str().unwrap(),
                "-o",
                yuv_path.to_str().unwrap(),
                "--muxer",
                "yuv",
                "-q",
            ])
            .output()
            .expect("spawn dav1d");
        assert!(
            output.status.success(),
            "{label}: dav1d failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let decoded = fs::read(&yuv_path).unwrap();
        assert_eq!(
            decoded.len(),
            expected_all.len(),
            "{label}: dav1d output length mismatch"
        );
        assert_eq!(
            decoded, expected_all,
            "{label}: dav1d decoded frames differ from encoder reconstruction"
        );
    }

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
            expected_all.len(),
            "{label}: ffmpeg output length mismatch"
        );
        assert_eq!(
            decoded, expected_all,
            "{label}: ffmpeg decoded frames differ from encoder reconstruction"
        );
    }
}

/// Convenience wrapper for single-frame verification.
#[allow(dead_code, reason = "used by keyframe integration tests")]
pub fn assert_frame_matches_decoders(bitstream: &[u8], recon: &Frame, label: &str) {
    assert_sequence_matches_decoders(
        recon.width() as u32,
        recon.height() as u32,
        &[bitstream],
        &[recon],
        label,
    );
}
