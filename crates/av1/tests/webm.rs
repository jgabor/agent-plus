//! Integration tests for `av1::WebmWriter`: variable-frame-rate timestamps,
//! `V_AV1` + `av1C` probing, seeking cues, bit-exact decoding in `ffmpeg` /
//! `libdav1d` / `dav1d`, and truncation / abrupt-stop resilience.

mod common;

use std::fs::{self, File};
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use av1::{
    Config, DEFAULT_DIRTY_MASK_WORDS, DEFAULT_HEIGHT, DEFAULT_WIDTH, Encoder, Frame, WebmWriter,
};
use common::{
    TempDir, flatten_all_visible_i420, flatten_visible_i420, mark_dirty_rect, render_desktop_xrgb,
    tool_available,
};

/// Each video packet's `(pts_ms, is_keyframe)`, as ffmpeg reads them.
/// ffmpeg's AV1 parser sets the keyframe flag from the frame header, so the
/// block's own flag is checked by `av1`'s unit tests and the cue count.
/// `framecrc` prints `F=<flags>` only for a packet whose flags aren't just
/// the keyframe bit.
fn probe_packets(path: &Path) -> Vec<(i64, bool)> {
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-c", "copy", "-f", "framecrc", "-"])
        .output()
        .expect("spawn ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg framecrc failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let fields: Vec<&str> = line.split(',').map(str::trim).collect();
            let pts_ms: i64 = fields[2]
                .parse()
                .unwrap_or_else(|e| panic!("bad pts in framecrc line {line:?}: {e}"));
            let is_key = fields
                .iter()
                .find_map(|field| field.strip_prefix("F=0x"))
                .is_none_or(|flags| u32::from_str_radix(flags, 16).unwrap() & 1 == 1);
            (pts_ms, is_key)
        })
        .collect()
}

/// The frames a finished file holds: `recons`, and the closing frame, which
/// shows the last one again.
fn closed(recons: &[Frame]) -> Vec<Frame> {
    [recons, &recons[recons.len() - 1..]].concat()
}

/// Decode a `.webm` file with `ffmpeg` and `libdav1d` in passthrough VFR mode
/// (no frame duplication) and assert bit-exact match with `expected`.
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
        // Keeps frames 1 ms apart distinct in the raw output too.
        "-enc_time_base",
        "1:1000",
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
    let expected_all = flatten_all_visible_i420(expected_recons);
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
    let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();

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

    // Non-uniform VFR timestamps including a 39.75 s settled gap (past the
    // longest cluster, so an inter frame starts one) and three keyframes for
    // seeking cues.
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
        FrameSpec {
            ts_ms: 90_040,
            is_key: false,
            xrgb: &cursor_xrgb,
            mask: Some(&cursor_mask),
        },
    ];

    let mut recons = Vec::with_capacity(plan.len());
    for spec in &plan {
        let tu = if spec.is_key {
            enc.encode_keyframe_xrgb(spec.xrgb).unwrap()
        } else {
            enc.encode_inter_xrgb(spec.xrgb, spec.mask.unwrap())
                .unwrap()
        };
        webm.write_frame(&tu, spec.ts_ms).unwrap();
        recons.push(enc.reconstructed().clone());
    }
    let written = webm.bytes_written();
    // The recording ends long after the last change, so the closing frame
    // starts a cluster of its own.
    let file = webm.finish(100_000).unwrap().into_inner();
    let recons = closed(&recons);
    assert!(file.len() as u64 > written, "finish appends the Cues");

    let dir = TempDir::new("vfr-full");
    let webm_path = dir.path("desktop.webm");
    fs::write(&webm_path, &file).unwrap();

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
        // The video lasts until the recording ended.
        assert!(
            (dur - 100.0).abs() < 0.0005,
            "expected a 100 s duration, got {dur}"
        );
    }

    if tool_available("ffmpeg", "-version") {
        // 2. Exact VFR packet timestamps and keyframe flags.
        let expected_packets: Vec<(i64, bool)> = plan
            .iter()
            .map(|spec| (spec.ts_ms as i64, spec.is_key))
            .chain([(99_999, false)])
            .collect();
        assert_eq!(
            probe_packets(&webm_path),
            expected_packets,
            "WebM packet timestamps / keyframe flags did not match VFR input"
        );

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
            assert_eq!(
                decoded,
                flatten_all_visible_i420(&recons),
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
fn truncated_and_unfinished_webm_files_play_up_to_the_last_completed_frame() {
    let w = 256u32;
    let h = 192u32;
    let mut enc = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: 48,
    })
    .unwrap();
    let dir = TempDir::new("webm-trunc");
    let unfinished_path = dir.path("unfinished.webm");
    let mut webm = WebmWriter::new(File::create(&unfinished_path).unwrap(), &enc).unwrap();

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
    let mut units = Vec::new();
    let mut offsets = Vec::new();
    for &(ts, is_key, xrgb) in frames {
        let tu = if is_key {
            enc.encode_keyframe_xrgb(xrgb).unwrap()
        } else {
            enc.encode_inter_xrgb(xrgb, &all_dirty).unwrap()
        };
        webm.write_frame(&tu, ts).unwrap();
        offsets.push(webm.bytes_written() as usize);
        recons.push(enc.reconstructed().clone());
        units.push((ts, tu));
    }

    // Stop without `finish`, as when the process is killed: the Segment and
    // the last Cluster keep unknown sizes, and there are no Cues.
    drop(webm);
    let unfinished = fs::read(&unfinished_path).unwrap();
    assert_eq!(unfinished.len(), *offsets.last().unwrap());
    let all_packets = vec![
        (0, true),
        (120, false),
        (550, false),
        (4_000, true),
        (4_250, false),
    ];
    if tool_available("ffmpeg", "-version") {
        assert_eq!(probe_packets(&unfinished_path), all_packets);
        assert_webm_decodes_bit_exact(&unfinished_path, &recons, false, "unfinished");
    }

    // Cut in the middle of frame 4's block: frames 0 to 3 survive.
    let mid_frame4 = offsets[3] + (offsets[4] - offsets[3]) / 2;
    let trunc_block_path = dir.path("trunc-block.webm");
    fs::write(&trunc_block_path, &unfinished[..mid_frame4]).unwrap();
    if tool_available("ffmpeg", "-version") {
        assert_eq!(probe_packets(&trunc_block_path), all_packets[..4]);
        assert_webm_decodes_bit_exact(&trunc_block_path, &recons[..4], true, "trunc-block");
    }

    // Cut 8 bytes into the second Cluster's header: the first Cluster's
    // frames 0 to 2 survive.
    let mid_cluster1 = offsets[2] + 8;
    let trunc_cluster_path = dir.path("trunc-cluster.webm");
    fs::write(&trunc_cluster_path, &unfinished[..mid_cluster1]).unwrap();
    if tool_available("ffmpeg", "-version") {
        assert_eq!(probe_packets(&trunc_cluster_path), all_packets[..3]);
        assert_webm_decodes_bit_exact(&trunc_cluster_path, &recons[..3], true, "trunc-cluster");
    }

    // A finished file cut in the middle of frame 4's block, which also cuts
    // off the Cues after it: frames 0 to 3 survive.
    let mut again = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
    for (ts, tu) in &units {
        again.write_frame(tu, *ts).unwrap();
    }
    let finished = again.finish(4_500).unwrap().into_inner();
    let trunc_finished_path = dir.path("trunc-finished.webm");
    fs::write(&trunc_finished_path, &finished[..mid_frame4]).unwrap();
    if tool_available("ffmpeg", "-version") {
        assert_eq!(probe_packets(&trunc_finished_path), all_packets[..4]);
        assert_webm_decodes_bit_exact(&trunc_finished_path, &recons[..4], true, "trunc-finished");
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
    let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();

    let xrgb0 = render_desktop_xrgb(w as usize, h as usize, 0, false, None);
    let xrgb1 = render_desktop_xrgb(w as usize, h as usize, 1, false, None);
    let xrgb2 = render_desktop_xrgb(w as usize, h as usize, 2, false, None);

    let kf = enc.encode_keyframe_xrgb(&xrgb0).unwrap();
    let r0 = enc.reconstructed().clone();
    webm.write_frame(&kf, 0).unwrap();

    let inter = enc.encode_inter_xrgb(&xrgb1, &[0b1010_1111u64]).unwrap();
    let r1 = enc.reconstructed().clone();
    webm.write_frame(&inter, 750).unwrap();

    // A frame in the same millisecond goes 1 ms later.
    let inter = enc.encode_inter_xrgb(&xrgb2, &[u64::MAX]).unwrap();
    let r2 = enc.reconstructed().clone();
    webm.write_frame(&inter, 750).unwrap();

    let file = webm.finish(800).unwrap().into_inner();
    let dir = TempDir::new("webm-lossless-odd");
    let path = dir.path("lossless.webm");
    fs::write(&path, &file).unwrap();

    if tool_available("ffmpeg", "-version") {
        assert_eq!(
            probe_packets(&path),
            vec![(0, true), (750, false), (751, false), (799, false)]
        );
        let recons = closed(&[r0, r1, r2]);
        assert_webm_decodes_bit_exact(&path, &recons, false, "lossless-odd");
    }
}

#[test]
fn a_file_ends_with_its_last_frame_when_the_encoder_has_gone_on() {
    let (w, h) = (256usize, 192usize);
    let mut enc = Encoder::new(Config {
        width: w as u32,
        height: h as u32,
        base_q_idx: 48,
    })
    .unwrap();
    let mut webm = WebmWriter::new(Cursor::new(Vec::new()), &enc).unwrap();
    let key = enc
        .encode_keyframe_xrgb(&render_desktop_xrgb(w, h, 0, false, None))
        .unwrap();
    let last = enc.reconstructed().clone();
    webm.write_frame(&key, 0).unwrap();
    // A frame that is never written, as when it would take the file past its
    // bound.
    enc.encode_inter_xrgb(&render_desktop_xrgb(w, h, 5, true, None), &[u64::MAX])
        .unwrap();
    assert_ne!(*enc.reconstructed(), last);
    let file = webm.finish(3_000).unwrap().into_inner();

    let dir = TempDir::new("webm-gone-on");
    let path = dir.path("gone-on.webm");
    fs::write(&path, &file).unwrap();
    if tool_available("ffmpeg", "-version") {
        assert_eq!(probe_packets(&path), [(0, true), (2_999, false)]);
        assert_webm_decodes_bit_exact(&path, &closed(&[last]), false, "gone-on");
    }
}
