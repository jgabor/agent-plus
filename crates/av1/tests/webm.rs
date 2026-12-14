//! Integration tests for `av1::WebmMuxer`: variable-frame-rate timestamps,
//! `V_AV1` + `av1C` probing, seeking cues, bit-exact decoding in `ffmpeg` /
//! `libdav1d` / `dav1d`, and truncation / abrupt-stop resilience.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use av1::{
    Config, DEFAULT_DIRTY_MASK_WORDS, DEFAULT_HEIGHT, DEFAULT_WIDTH, Encoder, Frame, WebmMuxer,
};
use common::{TempDir, flatten_visible_i420, mark_dirty_rect, render_desktop_xrgb};

fn tool_available(name: &str, flag: &str) -> bool {
    Command::new(name)
        .arg(flag)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Probe packet `(pts_ms, is_keyframe)` entries using `ffprobe`.
fn probe_packets(path: &Path) -> Vec<(i64, bool)> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts,flags",
            "-of",
            "csv=p=0",
            path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn ffprobe");
    assert!(
        output.status.success(),
        "ffprobe packet probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let (pts, flags) = line
                .trim()
                .split_once(',')
                .unwrap_or_else(|| panic!("unexpected ffprobe packet line: {line:?}"));
            let pts_ms: i64 = pts
                .trim()
                .parse()
                .unwrap_or_else(|e| panic!("bad pts {pts:?}: {e}"));
            let is_key = flags.contains('K');
            (pts_ms, is_key)
        })
        .collect()
}

/// Decode a `.webm` file with `ffmpeg` (`libdav1d` if available) in passthrough
/// VFR mode (no frame duplication) and assert bit-exact match with `expected`.
fn assert_webm_decodes_bit_exact(
    path: &Path,
    expected_recons: &[Frame],
    allow_truncation_warnings: bool,
    label: &str,
) {
    let dir = TempDir::new(&format!("webm-dec-{label}"));
    let yuv_path = dir.path("out.yuv");
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error", "-c:v", "libdav1d", "-i"]);
    cmd.arg(path);
    cmd.args([
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
    ]);
    cmd.arg(&yuv_path);
    let output = cmd.output().expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "{label}: ffmpeg decode failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if !allow_truncation_warnings {
        assert!(
            output.stderr.is_empty(),
            "{label}: unexpected ffmpeg stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let decoded = fs::read(&yuv_path).unwrap();
    let mut expected_all = Vec::new();
    for recon in expected_recons {
        expected_all.extend_from_slice(&flatten_visible_i420(recon));
    }
    assert_eq!(
        decoded.len(),
        expected_all.len(),
        "{label}: decoded byte count mismatch ({} vs {} for {} frames)",
        decoded.len(),
        expected_all.len(),
        expected_recons.len()
    );
    assert_eq!(
        decoded, expected_all,
        "{label}: ffmpeg/libdav1d decoded pixels differ from encoder reconstruction"
    );
}

#[test]
fn vfr_webm_probes_decodes_and_seeks_cleanly_in_ffmpeg_and_dav1d() {
    let w = DEFAULT_WIDTH as usize;
    let h = DEFAULT_HEIGHT as usize;
    let mut enc = Encoder::new(Config::default()).unwrap();
    let mut muxer = WebmMuxer::new(Cursor::new(Vec::new()), DEFAULT_WIDTH, DEFAULT_HEIGHT).unwrap();

    let base_xrgb = render_desktop_xrgb(w, h, 0, false, None);
    let cursor_xrgb = render_desktop_xrgb(w, h, 0, true, None);
    let scrolled_xrgb = render_desktop_xrgb(w, h, 6, false, None);
    let window_xrgb = render_desktop_xrgb(w, h, 6, false, Some((320, 220)));

    let mut cursor_mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
    mark_dirty_rect(&mut cursor_mask, w, h, 200, 200, 10, 18);
    let mut window_mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
    mark_dirty_rect(&mut window_mask, w, h, 320, 220, 240, 160);

    struct FrameSpec<'a> {
        ts_ms: u64,
        is_key: bool,
        xrgb: &'a [u8],
        mask: Option<&'a [u64]>,
    }

    // Non-uniform VFR timestamps including a >32.767s settled gap (forcing a
    // new inter cluster) and three keyframes for seeking cues.
    let plan = [
        FrameSpec {
            ts_ms: 0,
            is_key: true,
            xrgb: &base_xrgb,
            mask: None,
        },
        FrameSpec {
            ts_ms: 33,
            is_key: false,
            xrgb: &cursor_xrgb,
            mask: Some(&cursor_mask),
        },
        FrameSpec {
            ts_ms: 250,
            is_key: false,
            xrgb: &base_xrgb,
            mask: Some(&cursor_mask),
        },
        // 39.75s idle gap -> exceeds i16::MAX relative timestamp, starts new Cluster.
        FrameSpec {
            ts_ms: 40_000,
            is_key: false,
            xrgb: &cursor_xrgb,
            mask: Some(&cursor_mask),
        },
        FrameSpec {
            ts_ms: 45_000,
            is_key: true,
            xrgb: &scrolled_xrgb,
            mask: None,
        },
        FrameSpec {
            ts_ms: 45_500,
            is_key: false,
            xrgb: &window_xrgb,
            mask: Some(&window_mask),
        },
        FrameSpec {
            ts_ms: 90_000,
            is_key: true,
            xrgb: &base_xrgb,
            mask: None,
        },
    ];

    let mut recons = Vec::with_capacity(plan.len());
    let mut last_projected = 0u64;
    for spec in &plan {
        let tu = if spec.is_key {
            enc.encode_keyframe_xrgb(spec.xrgb).unwrap()
        } else {
            enc.encode_inter_xrgb(spec.xrgb, spec.mask.unwrap())
                .unwrap()
        };
        last_projected = muxer
            .projected_total_bytes(&tu, spec.ts_ms, spec.is_key)
            .unwrap();
        muxer.write_frame(&tu, spec.ts_ms, spec.is_key).unwrap();
        recons.push(enc.reconstructed().clone());
    }

    assert_eq!(muxer.frame_count(), plan.len() as u64);
    assert_eq!(muxer.last_timestamp_ms(), Some(90_000));

    let webm = muxer.finish_with_duration(95_000).unwrap().into_inner();
    assert_eq!(
        webm.len() as u64,
        last_projected,
        "finalized WebM size must match projected_total_bytes to the byte"
    );

    let dir = TempDir::new("vfr-full");
    let webm_path = dir.path("desktop.webm");
    fs::write(&webm_path, &webm).unwrap();

    if tool_available("ffprobe", "-version") {
        // 1. Container + stream metadata probe.
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=format_name,duration:stream=codec_name,width,height,pix_fmt,color_range,color_primaries,color_transfer,color_space",
                "-of",
                "default=noprint_wrappers=1",
                webm_path.to_str().unwrap(),
            ])
            .output()
            .expect("spawn ffprobe");
        assert!(
            probe.status.success(),
            "ffprobe failed: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let meta = String::from_utf8_lossy(&probe.stdout);
        assert!(meta.contains("codec_name=av1"), "meta:\n{meta}");
        assert!(meta.contains("width=1280"), "meta:\n{meta}");
        assert!(meta.contains("height=800"), "meta:\n{meta}");
        assert!(meta.contains("pix_fmt=yuv420p"), "meta:\n{meta}");
        assert!(meta.contains("color_range=pc"), "meta:\n{meta}");
        assert!(meta.contains("color_primaries=bt709"), "meta:\n{meta}");
        assert!(meta.contains("color_transfer=bt709"), "meta:\n{meta}");
        assert!(meta.contains("color_space=bt709"), "meta:\n{meta}");
        assert!(meta.contains("webm"), "meta:\n{meta}");
        let dur_line = meta
            .lines()
            .find(|l| l.starts_with("duration="))
            .expect("duration line in ffprobe");
        let dur: f64 = dur_line.strip_prefix("duration=").unwrap().parse().unwrap();
        assert!(
            (dur - 95.0).abs() < 0.05,
            "expected ~95.0s duration, got {dur}"
        );

        // 2. Exact VFR packet timestamps and keyframe flags.
        let packets = probe_packets(&webm_path);
        let expected_packets: Vec<(i64, bool)> = plan
            .iter()
            .map(|spec| (spec.ts_ms as i64, spec.is_key))
            .collect();
        assert_eq!(
            packets, expected_packets,
            "WebM packet timestamps / keyframe flags did not match VFR input"
        );
    }

    if tool_available("ffmpeg", "-version") {
        // 3. Bit-exact full decode via ffmpeg + libdav1d.
        assert_webm_decodes_bit_exact(&webm_path, &recons, false, "vfr-full");

        // 4. Seek directly to keyframes at 45s and 90s using WebM Cues.
        for &(seek_s, frame_idx) in &[("45.0", 4usize), ("90.0", 6usize)] {
            let seek_yuv = dir.path(&format!("seek-{frame_idx}.yuv"));
            let output = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-ss",
                    seek_s,
                    "-c:v",
                    "libdav1d",
                    "-i",
                    webm_path.to_str().unwrap(),
                    "-frames:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "yuv420p",
                    seek_yuv.to_str().unwrap(),
                ])
                .output()
                .expect("spawn ffmpeg seek");
            assert!(
                output.status.success(),
                "ffmpeg seek to {seek_s}s failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let decoded = fs::read(&seek_yuv).unwrap();
            assert_eq!(
                decoded,
                flatten_visible_i420(&recons[frame_idx]),
                "seek to {seek_s}s decoded wrong pixels for frame {frame_idx}"
            );
        }

        // 5. Remux WebM -> IVF and verify strict decode directly in the `dav1d` binary.
        if tool_available("dav1d", "--version") {
            let ivf_path = dir.path("remux.ivf");
            let remux = Command::new("ffmpeg")
                .args([
                    "-y",
                    "-v",
                    "error",
                    "-i",
                    webm_path.to_str().unwrap(),
                    "-c:v",
                    "copy",
                    ivf_path.to_str().unwrap(),
                ])
                .output()
                .expect("spawn ffmpeg remux");
            assert!(
                remux.status.success(),
                "ffmpeg WebM->IVF remux failed: {}",
                String::from_utf8_lossy(&remux.stderr)
            );

            let dav1d_yuv = dir.path("dav1d.yuv");
            let dec = Command::new("dav1d")
                .args([
                    "-i",
                    ivf_path.to_str().unwrap(),
                    "-o",
                    dav1d_yuv.to_str().unwrap(),
                    "--muxer",
                    "yuv",
                    "--strict",
                    "1",
                    "-q",
                ])
                .output()
                .expect("spawn dav1d");
            assert!(
                dec.status.success(),
                "dav1d --strict 1 decode of remuxed WebM failed: {}",
                String::from_utf8_lossy(&dec.stderr)
            );
            let decoded = fs::read(&dav1d_yuv).unwrap();
            let mut expected_all = Vec::new();
            for recon in &recons {
                expected_all.extend_from_slice(&flatten_visible_i420(recon));
            }
            assert_eq!(
                decoded, expected_all,
                "dav1d --strict 1 decoded frames differ from encoder reconstruction"
            );
        }
    }

    if tool_available("mkvinfo", "--version") {
        let info = Command::new("mkvinfo")
            .args(["--all", webm_path.to_str().unwrap()])
            .output()
            .expect("spawn mkvinfo");
        assert!(
            info.status.success(),
            "mkvinfo failed: {}",
            String::from_utf8_lossy(&info.stderr)
        );
        let text = String::from_utf8_lossy(&info.stdout);
        assert!(text.contains("Seek head"), "missing Seek head:\n{text}");
        assert!(text.contains("Cues"), "missing Cues:\n{text}");
        assert_eq!(
            text.matches("Cue point").count(),
            3,
            "expected 3 Cue points for 3 keyframes:\n{text}"
        );
    }
}

#[test]
fn truncated_and_unfinalized_webm_streams_remain_valid_up_to_last_completed_frame() {
    let w = 256u32;
    let h = 192u32;
    let mut enc = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: 48,
    })
    .unwrap();
    let mut muxer = WebmMuxer::new(Cursor::new(Vec::new()), w, h).unwrap();

    let f0 = render_desktop_xrgb(w as usize, h as usize, 0, false, None);
    let f1 = render_desktop_xrgb(w as usize, h as usize, 0, true, None);
    let f2 = render_desktop_xrgb(w as usize, h as usize, 2, true, None);
    let f3 = render_desktop_xrgb(w as usize, h as usize, 5, false, None);
    let f4 = render_desktop_xrgb(w as usize, h as usize, 5, false, Some((40, 30)));

    let all_dirty = [u64::MAX; 1];
    let frames: &[(u64, bool, &[u8])] = &[
        (0, true, &f0),
        (120, false, &f1),
        (550, false, &f2),
        (4_000, true, &f3),
        (4_250, false, &f4),
    ];

    let mut recons = Vec::new();
    let mut offsets = Vec::new();
    for &(ts, is_key, xrgb) in frames {
        let tu = if is_key {
            enc.encode_keyframe_xrgb(xrgb).unwrap()
        } else {
            enc.encode_inter_xrgb(xrgb, &all_dirty).unwrap()
        };
        muxer.write_frame(&tu, ts, is_key).unwrap();
        offsets.push(muxer.bytes_written() as usize);
        recons.push(enc.reconstructed().clone());
    }

    // Grab raw bytes WITHOUT calling `finish()` (simulating SIGKILL / abrupt stop).
    let unfinalized = muxer.into_inner().into_inner();
    assert_eq!(unfinalized.len(), *offsets.last().unwrap());

    let dir = TempDir::new("webm-trunc");

    // Case A: Abruptly stopped right after frame 4 (no finish(), unknown Segment/Cluster sizes).
    let unfin_path = dir.path("unfinalized.webm");
    fs::write(&unfin_path, &unfinalized).unwrap();
    if tool_available("ffprobe", "-version") {
        let packets = probe_packets(&unfin_path);
        assert_eq!(
            packets,
            vec![
                (0, true),
                (120, false),
                (550, false),
                (4_000, true),
                (4_250, false),
            ]
        );
    }
    if tool_available("ffmpeg", "-version") {
        assert_webm_decodes_bit_exact(&unfin_path, &recons, false, "unfinalized");
    }

    // Case B: Truncated mid-SimpleBlock of frame 4 -> frames 0..=3 survive intact.
    let mid_frame4 = offsets[3] + (offsets[4] - offsets[3]) / 2;
    let trunc_block_path = dir.path("trunc-block.webm");
    fs::write(&trunc_block_path, &unfinalized[..mid_frame4]).unwrap();
    if tool_available("ffprobe", "-version") {
        let packets = probe_packets(&trunc_block_path);
        assert_eq!(
            packets,
            vec![(0, true), (120, false), (550, false), (4_000, true)]
        );
    }
    if tool_available("ffmpeg", "-version") {
        assert_webm_decodes_bit_exact(&trunc_block_path, &recons[..4], true, "trunc-block");
    }

    // Case C: Truncated 8 bytes into Cluster 1's header -> frames 0..=2 of Cluster 0 survive.
    let mid_cluster1 = offsets[2] + 8;
    let trunc_cluster_path = dir.path("trunc-cluster.webm");
    fs::write(&trunc_cluster_path, &unfinalized[..mid_cluster1]).unwrap();
    if tool_available("ffprobe", "-version") {
        let packets = probe_packets(&trunc_cluster_path);
        assert_eq!(packets, vec![(0, true), (120, false), (550, false)]);
    }
    if tool_available("ffmpeg", "-version") {
        assert_webm_decodes_bit_exact(&trunc_cluster_path, &recons[..3], true, "trunc-cluster");
    }

    // Case D: Non-seekable streaming finish (`Vec<u8>` only, no Seek).
    let mut enc2 = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: 48,
    })
    .unwrap();
    let mut stream_muxer = WebmMuxer::new(Vec::new(), w, h).unwrap();
    for &(ts, is_key, xrgb) in frames {
        let tu = if is_key {
            enc2.encode_keyframe_xrgb(xrgb).unwrap()
        } else {
            enc2.encode_inter_xrgb(xrgb, &all_dirty).unwrap()
        };
        stream_muxer.write_frame(&tu, ts, is_key).unwrap();
    }
    let streamed = stream_muxer.finish_streaming().unwrap();
    let stream_path = dir.path("streamed.webm");
    fs::write(&stream_path, &streamed).unwrap();
    if tool_available("ffprobe", "-version") {
        let packets = probe_packets(&stream_path);
        assert_eq!(
            packets,
            vec![
                (0, true),
                (120, false),
                (550, false),
                (4_000, true),
                (4_250, false),
            ]
        );
    }
    if tool_available("ffmpeg", "-version") {
        assert_webm_decodes_bit_exact(&stream_path, &recons, false, "streamed");
    }
}

#[test]
fn non_multiple_of_eight_and_lossless_webm_decodes_bit_identically() {
    let w = 130u32;
    let h = 90u32;
    let mut enc = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: 0,
    })
    .unwrap();
    let mut muxer = WebmMuxer::new(Cursor::new(Vec::new()), w, h).unwrap();

    let xrgb0 = render_desktop_xrgb(w as usize, h as usize, 0, false, None);
    let xrgb1 = render_desktop_xrgb(w as usize, h as usize, 1, false, None);

    let kf = enc.encode_keyframe_xrgb(&xrgb0).unwrap();
    let r0 = enc.reconstructed().clone();
    muxer.write_frame(&kf, 0, true).unwrap();

    let inter = enc.encode_inter_xrgb(&xrgb1, &[0b1010_1111u64]).unwrap();
    let r1 = enc.reconstructed().clone();
    muxer.write_frame(&inter, 750, false).unwrap();

    let webm = muxer.finish().unwrap().into_inner();
    let dir = TempDir::new("webm-lossless-odd");
    let path = dir.path("lossless.webm");
    fs::write(&path, &webm).unwrap();

    if tool_available("ffprobe", "-version") {
        assert_eq!(probe_packets(&path), vec![(0, true), (750, false)]);
    }
    if tool_available("ffmpeg", "-version") {
        assert_webm_decodes_bit_exact(&path, &[r0, r1], false, "lossless-odd");
    }
}
