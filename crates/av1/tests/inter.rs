//! Multi-frame verification of damage-driven inter skip blocks, residual
//! coding, and AV1 screen-content palette mode against `nanocodec` (`av1`
//! dev-dependency), `dav1d`, and `ffmpeg`.

mod common;

use av1::{
    Config, DEFAULT_BASE_Q_IDX, DEFAULT_DIRTY_MASK_WORDS, DEFAULT_HEIGHT, DEFAULT_WIDTH, Encoder,
    Frame, MotionHint, SETTLE_BASE_Q_IDX, SUPERBLOCK_SIZE, dirty_mask_words,
};
use common::{
    assert_sequence_matches_decoders, flatten_visible_i420, mark_dirty_rect, render_desktop_xrgb,
    set_xrgb,
};

fn check_sequence(width: u32, height: u32, bitstreams: &[Vec<u8>], recons: &[Frame], label: &str) {
    let bs_refs: Vec<&[u8]> = bitstreams.iter().map(Vec::as_slice).collect();
    let recon_refs: Vec<&Frame> = recons.iter().collect();
    assert_sequence_matches_decoders(width, height, &bs_refs, &recon_refs, label);
}

#[test]
fn static_and_blinking_cursor_sequences_compress_tightly_with_zero_drift() {
    let w = DEFAULT_WIDTH as usize;
    let h = DEFAULT_HEIGHT as usize;
    let mut enc = Encoder::new(Config::default()).unwrap();

    let base_xrgb = render_desktop_xrgb(w, h, 0, false, None);
    let cursor_xrgb = render_desktop_xrgb(w, h, 0, true, None);

    let mut bitstreams = Vec::new();
    let mut recons = Vec::new();

    // Frame 0: full keyframe.
    let kf_bytes = enc.encode_keyframe_xrgb(&base_xrgb).unwrap();
    let kf_len = kf_bytes.len();
    bitstreams.push(kf_bytes);
    recons.push(enc.reconstructed().clone());

    // Frames 1..=3: completely static desktop (all clean superblocks -> O(1) inter SKIP).
    // Pass garbage magenta pixels to prove clean SBs never read or convert XRGB.
    let garbage_xrgb = vec![0xFFu8; w * h * 4];
    let zero_mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
    for _ in 0..3 {
        let bytes = enc.encode_inter_xrgb(&garbage_xrgb, &zero_mask).unwrap();
        assert!(
            bytes.len() < 160,
            "static 1280x800 inter frame unexpectedly large: {} bytes (keyframe = {kf_len})",
            bytes.len()
        );
        assert_eq!(
            enc.reconstructed(),
            &recons[0],
            "static inter frame drifted from keyframe"
        );
        bitstreams.push(bytes);
        recons.push(enc.reconstructed().clone());
    }

    // Frames 4..=11: blinking cursor inside one superblock (`[200..210) x [200..218)`).
    let mut cursor_mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
    mark_dirty_rect(&mut cursor_mask, w, h, 200, 200, 10, 18);
    for step in 0usize..8 {
        let src = if step.is_multiple_of(2) {
            &cursor_xrgb
        } else {
            &base_xrgb
        };
        let bytes = enc.encode_inter_xrgb(src, &cursor_mask).unwrap();
        // A small dirty cursor region must compress to a small fraction of the keyframe.
        assert!(
            bytes.len() * 20 < kf_len,
            "blinking cursor frame {step} too large: {} bytes vs keyframe {kf_len} bytes",
            bytes.len(),
        );
        bitstreams.push(bytes);
        recons.push(enc.reconstructed().clone());
    }

    check_sequence(
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        &bitstreams,
        &recons,
        "static-and-blinking-cursor",
    );
}

#[test]
fn a_repeated_frame_shows_the_last_one_and_the_frames_after_it_decode_bit_identically() {
    // A whole number of superblocks, the desktop's size, and an odd size.
    for (w, h, q) in [(128, 64, 0), (1280, 800, DEFAULT_BASE_Q_IDX), (130, 90, 48)] {
        let mut enc = Encoder::new(Config {
            width: w as u32,
            height: h as u32,
            base_q_idx: q,
        })
        .unwrap();
        let repeat = enc.repeat_frame();
        assert!(repeat.len() < 200, "{w}x{h}: {} bytes", repeat.len());
        let dirty = vec![u64::MAX; enc.dirty_mask_words()];
        let mut bitstreams = Vec::new();
        let mut recons = Vec::new();
        // The repeat follows a keyframe, itself, and an inter frame, and an
        // inter frame and a keyframe follow it.
        for (step, key) in [true, false, false, true].into_iter().enumerate() {
            let xrgb = render_desktop_xrgb(w, h, step, step % 2 == 1, None);
            bitstreams.push(if key {
                enc.encode_keyframe_xrgb(&xrgb).unwrap()
            } else {
                enc.encode_inter_xrgb(&xrgb, &dirty).unwrap()
            });
            // It is the same whatever the encoder coded.
            assert_eq!(enc.repeat_frame(), repeat);
            bitstreams.extend([repeat.clone(), repeat.clone()]);
            recons.extend([(); 3].map(|()| enc.reconstructed().clone()));
        }
        let label = format!("repeat-{w}x{h}");
        check_sequence(w as u32, h as u32, &bitstreams, &recons, &label);
    }
}

#[test]
fn scrolling_text_sequence_uses_crisp_palette_and_decodes_bit_identically() {
    let w = DEFAULT_WIDTH as usize;
    let h = DEFAULT_HEIGHT as usize;
    let mut enc = Encoder::new(Config::default()).unwrap();

    let mut bitstreams = Vec::new();
    let mut recons = Vec::new();

    let f0 = render_desktop_xrgb(w, h, 0, false, None);
    bitstreams.push(enc.encode_keyframe_xrgb(&f0).unwrap());
    recons.push(enc.reconstructed().clone());

    let mut term_mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
    mark_dirty_rect(&mut term_mask, w, h, 140, 160, 1000, 500);

    for scroll in 1..=8 {
        let fx = render_desktop_xrgb(w, h, scroll, scroll.is_multiple_of(2), None);
        let bytes = enc.encode_inter_xrgb(&fx, &term_mask).unwrap();
        bitstreams.push(bytes);
        recons.push(enc.reconstructed().clone());

        // Verify crisp terminal text fidelity inside the scrolled region: palette mode
        // preserves sharp 2-color desktop glyphs with high PSNR even at base_q_idx = 48.
        let src_frame = Frame::from_xrgb8888(DEFAULT_WIDTH, DEFAULT_HEIGHT, &fx).unwrap();
        let mut sum_sq = 0u64;
        let mut count = 0u64;
        for y in 160..660 {
            let srow = src_frame.y_row(y);
            let rrow = enc.reconstructed().y_row(y);
            for x in 140..1140 {
                let d = i64::from(srow[x]) - i64::from(rrow[x]);
                sum_sq += (d * d) as u64;
                count += 1;
            }
        }
        let mse = sum_sq as f64 / count as f64;
        let psnr = 10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10();
        assert!(
            psnr > 45.0,
            "scrolling text frame {scroll}: terminal PSNR too low ({psnr:.2} dB)"
        );
    }

    check_sequence(
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        &bitstreams,
        &recons,
        "scrolling-text",
    );
}

#[test]
fn moving_window_sequence_decodes_bit_identically_with_zero_drift() {
    let w = DEFAULT_WIDTH as usize;
    let h = DEFAULT_HEIGHT as usize;
    let mut enc = Encoder::new(Config::default()).unwrap();

    let mut bitstreams = Vec::new();
    let mut recons = Vec::new();

    let mut prev_pos = (80usize, 96usize);
    let f0 = render_desktop_xrgb(w, h, 0, false, Some(prev_pos));
    bitstreams.push(enc.encode_keyframe_xrgb(&f0).unwrap());
    recons.push(enc.reconstructed().clone());

    for _ in 1..=8 {
        let next_pos = (prev_pos.0 + 44, prev_pos.1 + 32);
        let mut mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
        // Mark both old and new window footprints dirty.
        mark_dirty_rect(&mut mask, w, h, prev_pos.0, prev_pos.1, 240, 160);
        mark_dirty_rect(&mut mask, w, h, next_pos.0, next_pos.1, 240, 160);

        let fx = render_desktop_xrgb(w, h, 0, false, Some(next_pos));
        bitstreams.push(enc.encode_inter_xrgb(&fx, &mask).unwrap());
        recons.push(enc.reconstructed().clone());
        prev_pos = next_pos;
    }

    check_sequence(
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        &bitstreams,
        &recons,
        "moving-window",
    );
}

#[test]
fn mixed_inter_intra_palette_checkerboard_and_odd_dimensions_decode_bit_identically() {
    // Exercise non-64-aligned and non-8-aligned dimensions (including bottom/right
    // partial superblocks, palette cache row boundaries, and mixed inter/intra neighbors
    // that trigger every `NewMvContext`, `intra_inter_ctx`, and `single_ref_ctx` path).
    for (w, h) in [(2u32, 2u32), (24, 24), (40, 40), (130, 74), (320, 200)] {
        let wu = w as usize;
        let hu = h as usize;
        let mut enc = Encoder::new(Config {
            width: w,
            height: h,
            base_q_idx: 40,
        })
        .unwrap();

        let mut bitstreams = Vec::new();
        let mut recons = Vec::new();

        let f0 = render_desktop_xrgb(wu, hu, 0, false, None);
        bitstreams.push(enc.encode_keyframe_xrgb(&f0).unwrap());
        recons.push(enc.reconstructed().clone());

        let words = dirty_mask_words(w, h);
        let sb_cols = enc.superblock_cols();
        let sb_rows = enc.superblock_rows();

        // Frame 1: all clean.
        let clean_mask = vec![0u64; words];
        bitstreams.push(enc.encode_inter_xrgb(&f0, &clean_mask).unwrap());
        recons.push(enc.reconstructed().clone());

        // Frame 2: checkerboard dirty SBs with mixed subtle residuals and sharp palette blocks.
        let mut f2 = f0.clone();
        let mut mask2 = vec![0u64; words];
        for sr in 0..sb_rows {
            for sc in 0..sb_cols {
                if (sr + sc).is_multiple_of(2) {
                    let idx = sr * sb_cols + sc;
                    mask2[idx / 64] |= 1u64 << (idx % 64);
                    let x0 = sc * SUPERBLOCK_SIZE;
                    let y0 = sr * SUPERBLOCK_SIZE;
                    let x1 = (x0 + SUPERBLOCK_SIZE).min(wu);
                    let y1 = (y0 + SUPERBLOCK_SIZE).min(hu);
                    for y in y0..y1 {
                        for x in x0..x1 {
                            if (sr + sc).is_multiple_of(4) {
                                // Crisp 3-color text-like pattern -> palette mode.
                                let v = match (x / 2 + y / 2) % 3 {
                                    0 => (20, 24, 32),
                                    1 => (235, 240, 245),
                                    _ => (120, 180, 220),
                                };
                                set_xrgb(&mut f2, wu, x, y, v.0, v.1, v.2);
                            } else {
                                // Subtle shift -> `(0, 0)` inter DCT residual.
                                let off = (y * wu + x) * 4;
                                f2[off] = f2[off].wrapping_add(12);
                                f2[off + 1] = f2[off + 1].wrapping_add(8);
                                f2[off + 2] = f2[off + 2].wrapping_add(16);
                            }
                        }
                    }
                }
            }
        }
        bitstreams.push(enc.encode_inter_xrgb(&f2, &mask2).unwrap());
        recons.push(enc.reconstructed().clone());

        // Frame 3: invert checkerboard dirty mask so inter blocks sit adjacent to intra/palette blocks.
        let mut f3 = f2.clone();
        let mut mask3 = vec![0u64; words];
        for sr in 0..sb_rows {
            for sc in 0..sb_cols {
                if (sr + sc) % 2 == 1 || (sb_cols == 1 && sb_rows == 1) {
                    let idx = sr * sb_cols + sc;
                    mask3[idx / 64] |= 1u64 << (idx % 64);
                    let x0 = sc * SUPERBLOCK_SIZE;
                    let y0 = sr * SUPERBLOCK_SIZE;
                    let x1 = (x0 + SUPERBLOCK_SIZE).min(wu);
                    let y1 = (y0 + SUPERBLOCK_SIZE).min(hu);
                    for y in y0..y1 {
                        for x in x0..x1 {
                            let off = (y * wu + x) * 4;
                            f3[off] = f3[off].saturating_add(18);
                            f3[off + 1] = f3[off + 1].saturating_sub(14);
                            f3[off + 2] = f3[off + 2].saturating_add(10);
                        }
                    }
                }
            }
        }
        bitstreams.push(enc.encode_inter_xrgb(&f3, &mask3).unwrap());
        recons.push(enc.reconstructed().clone());

        check_sequence(w, h, &bitstreams, &recons, &format!("checkerboard-{w}x{h}"));
    }
}

#[test]
fn palette_edge_cases_antialiased_duplicate_u_v_wrap_and_keyframe_refresh() {
    // Exercise:
    // - Anti-aliased text (>8 unique luma values, high contrast -> quantized palette)
    // - Duplicate U with V delta == 128 (forces V literal fallback) and small V deltas
    // - Periodic keyframe refresh (`keyframe -> inter -> keyframe -> inter`)
    let w = 128u32;
    let h = 128u32;
    let wu = w as usize;
    let hu = h as usize;

    let mut y0 = vec![24u8; wu * hu];
    let mut u0 = vec![128u8; (wu / 2) * (hu / 2)];
    let mut v0 = vec![128u8; (wu / 2) * (hu / 2)];

    // Top-left 64x64: anti-aliased text with 14 distinct high-contrast luma levels (20..240).
    let aa_shades: [u8; 14] = [
        20, 22, 24, 30, 48, 72, 100, 128, 156, 184, 210, 232, 238, 240,
    ];
    for r in 0..64 {
        for c in 0..64 {
            let idx = if (r % 8) < 2 || (c % 8) < 2 {
                0
            } else {
                (r * 3 + c * 5) % aa_shades.len()
            };
            y0[r * wu + c] = aa_shades[idx];
        }
    }

    // Top-right 64x64: exact 3-color Y + duplicate U=128 with V in {0, 128} (delta=128 -> literal).
    for r in 0..64 {
        for c in 64..128 {
            let k = (r / 2 + c / 2) % 3;
            y0[r * wu + c] = [20, 140, 250][k];
        }
    }
    for r in 0..32 {
        for c in 32..64 {
            let k = (r + c) % 2;
            u0[r * (wu / 2) + c] = 128;
            v0[r * (wu / 2) + c] = if k == 0 { 0 } else { 128 };
        }
    }

    // Bottom-left 64x64: exact 4-color Y + sorted U with small V deltas (delta coding path).
    for r in 64..128 {
        for c in 0..64 {
            let k = ((r / 2) * 3 + (c / 2)) % 4;
            y0[r * wu + c] = [16, 90, 170, 244][k];
        }
    }
    for r in 32..64 {
        for c in 0..32 {
            let k = (r + c) % 4;
            u0[r * (wu / 2) + c] = [100, 110, 110, 125][k];
            v0[r * (wu / 2) + c] = [120, 124, 128, 132][k];
        }
    }

    let f0 = Frame::from_i420(w, h, &y0, &u0, &v0).unwrap();
    let mut enc = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: 44,
    })
    .unwrap();

    let mut bitstreams = Vec::new();
    let mut recons = Vec::new();

    // Keyframe 0
    bitstreams.push(enc.encode_keyframe(&f0).unwrap());
    recons.push(enc.reconstructed().clone());

    // Inter 1: dirty only bottom-right 64x64 SB (touches palette neighbors across SB boundary).
    let mut y1 = y0.clone();
    for r in 64..128 {
        for c in 64..128 {
            y1[r * wu + c] = if (r + c).is_multiple_of(4) { 254 } else { 255 };
        }
    }
    let f1 = Frame::from_i420(w, h, &y1, &u0, &v0).unwrap();
    let mut mask1 = vec![0u64; dirty_mask_words(w, h)];
    mark_dirty_rect(&mut mask1, wu, hu, 64, 64, 64, 64);
    bitstreams.push(enc.encode_inter(&f1, &mask1).unwrap());
    recons.push(enc.reconstructed().clone());

    // Keyframe 2 (periodic refresh resets CDFs cleanly) + Inter 3 (all clean).
    bitstreams.push(enc.encode_keyframe(&f1).unwrap());
    recons.push(enc.reconstructed().clone());
    let clean = vec![0u64; dirty_mask_words(w, h)];
    bitstreams.push(enc.encode_inter(&f1, &clean).unwrap());
    recons.push(enc.reconstructed().clone());

    check_sequence(w, h, &bitstreams, &recons, "palette-edge-cases-and-refresh");
}

#[test]
fn lossless_inter_sequence_reproduces_every_source_pixel_bit_identically() {
    let w = 200u32;
    let h = 136u32;
    let wu = w as usize;
    let hu = h as usize;
    let mut enc = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: 0,
    })
    .unwrap();

    let mut bitstreams = Vec::new();
    let mut recons = Vec::new();

    let xrgb0 = render_desktop_xrgb(wu, hu, 0, false, None);
    let f0 = Frame::from_xrgb8888(w, h, &xrgb0).unwrap();
    bitstreams.push(enc.encode_keyframe(&f0).unwrap());
    assert_eq!(
        flatten_visible_i420(enc.reconstructed()),
        flatten_visible_i420(&f0)
    );
    recons.push(enc.reconstructed().clone());

    // Frame 1: dirty top-left and bottom-right partial superblocks with mixed
    // crisp palette blocks and subtle pixel edits.
    let mut xrgb1 = xrgb0.clone();
    for y in 0usize..64 {
        for x in 0usize..64 {
            let val = if (x + y).is_multiple_of(5) { 240 } else { 20 };
            set_xrgb(&mut xrgb1, wu, x, y, val, val, val);
        }
    }
    for y in 128..hu {
        for x in 192..wu {
            set_xrgb(&mut xrgb1, wu, x, y, 180, 90, 210);
        }
    }
    let f1 = Frame::from_xrgb8888(w, h, &xrgb1).unwrap();
    let mut mask = vec![0u64; dirty_mask_words(w, h)];
    mark_dirty_rect(&mut mask, wu, hu, 0, 0, 64, 64);
    mark_dirty_rect(&mut mask, wu, hu, 192, 128, wu - 192, hu - 128);
    bitstreams.push(enc.encode_inter(&f1, &mask).unwrap());
    assert_eq!(
        flatten_visible_i420(enc.reconstructed()),
        flatten_visible_i420(&f1),
        "lossless inter frame must reproduce every visible pixel identically"
    );
    recons.push(enc.reconstructed().clone());

    // Frame 2: static clean frame.
    let clean = vec![0u64; dirty_mask_words(w, h)];
    bitstreams.push(enc.encode_inter(&f1, &clean).unwrap());
    assert_eq!(
        flatten_visible_i420(enc.reconstructed()),
        flatten_visible_i420(&f1)
    );
    recons.push(enc.reconstructed().clone());

    check_sequence(w, h, &bitstreams, &recons, "lossless-inter");
}

#[test]
fn clean_64x64_neighbors_of_partial_palette_dirty_superblock_decode_bit_identically() {
    // Regression test for AV1 §7.10.2 `useStep16` (step = 4 MI = 16 px, not 16 MI):
    // In a 192x192 (3x3 superblock) frame, dirty ONLY superblock (0, 0), placing
    // high-contrast 2-color palette blocks at its top-right corner (x=48..64, y=0..16)
    // and bottom-left corner (x=0..16, y=48..64) while leaving the rest of SB (0, 0)
    // unchanged (inter SKIP). Clean 64x64 superblocks at (1, 0) and (0, 1) then have
    // an intra/palette block at edge offset 0 and inter blocks at offsets +4..+16 MI.
    let w = 192u32;
    let h = 192u32;
    let wu = w as usize;
    let hu = h as usize;
    let mut enc = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: 48,
    })
    .unwrap();

    let f0 = vec![0x40u8; wu * hu * 4];
    let mut f1 = f0.clone();
    // Paint high-contrast 2-color text-like pattern at top-right and bottom-left 16x16
    // corners of SB (0, 0), forcing intra/palette at offset 0 along SB (1, 0)'s left edge
    // and SB (0, 1)'s top edge while the rest of SB (0, 0) stays inter SKIP.
    for &(bx, by) in &[(48usize, 0usize), (0usize, 48usize)] {
        for r in 0usize..16 {
            for c in 0usize..16 {
                let ink = (r + c).is_multiple_of(2);
                let v = if ink { 245 } else { 15 };
                set_xrgb(&mut f1, wu, bx + c, by + r, v, v, v);
            }
        }
    }

    let mut mask = vec![0u64; dirty_mask_words(w, h)];
    mark_dirty_rect(&mut mask, wu, hu, 0, 0, 64, 64);

    let b0 = enc.encode_keyframe_xrgb(&f0).unwrap();
    let r0 = enc.reconstructed().clone();
    let b1 = enc.encode_inter_xrgb(&f1, &mask).unwrap();
    let r1 = enc.reconstructed().clone();

    check_sequence(w, h, &[b0, b1], &[r0, r1], "use-step-16-64x64-edges");
}

#[test]
fn scrolling_with_motion_hints_reduces_bits_and_decodes_bit_identically() {
    let w = DEFAULT_WIDTH as usize;
    let h = DEFAULT_HEIGHT as usize;
    // Scroll terminal region `(140, 160, 1000, 500)` by both even (16 px) and odd (15 px)
    // vertical steps, comparing encoded size with and without compositor scroll hints.
    let mut base_enc = Encoder::new(Config::default()).unwrap();
    let mut hint_enc = Encoder::new(Config::default()).unwrap();

    let mut f = render_desktop_xrgb(w, h, 0, false, None);
    let _ = base_enc.encode_keyframe_xrgb(&f).unwrap();
    let kf = hint_enc.encode_keyframe_xrgb(&f).unwrap();

    let mut bitstreams = vec![kf];
    let mut recons = vec![hint_enc.reconstructed().clone()];

    let mut term_mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
    mark_dirty_rect(&mut term_mask, w, h, 140, 160, 1000, 500);

    let mut base_bytes = 0usize;
    let mut hint_bytes = 0usize;

    // Alternating even and odd vertical scroll deltas (up and down) plus horizontal scroll.
    let shifts: [(i32, i32); 6] = [(0, -16), (0, -15), (0, -32), (0, 17), (0, -24), (-13, 0)];
    for (step, &(dx, dy)) in shifts.iter().enumerate() {
        let mut next = f.clone();
        // Shift interior of `(140..1140, 160..660)` by `(dx, dy)` and paint new revealed strip.
        for y in 160usize..660 {
            for x in 140usize..1140 {
                let sx = x as i32 - dx;
                let sy = y as i32 - dy;
                if (140..1140).contains(&sx) && (160..660).contains(&sy) {
                    let src_off = (sy as usize * w + sx as usize) * 4;
                    let dst_off = (y * w + x) * 4;
                    next[dst_off..dst_off + 4].copy_from_slice(&f[src_off..src_off + 4]);
                } else {
                    let ink = ((x + step * 7) % 10 < 4) && ((y + step * 3) % 12 < 6);
                    let (r, g, b) = if ink { (220, 230, 240) } else { (24, 28, 36) };
                    set_xrgb(&mut next, w, x, y, r, g, b);
                }
            }
        }
        let hint = MotionHint {
            x: 140,
            y: 160,
            width: 1000,
            height: 500,
            dx,
            dy,
        };
        let b_no_hint = base_enc.encode_inter_xrgb(&next, &term_mask).unwrap();
        let b_hint = hint_enc
            .encode_inter_xrgb_with_hints(&next, &term_mask, &[hint])
            .unwrap();
        base_bytes += b_no_hint.len();
        hint_bytes += b_hint.len();
        bitstreams.push(b_hint);
        recons.push(hint_enc.reconstructed().clone());
        f = next;
    }

    assert!(
        hint_bytes * 2 < base_bytes,
        "scroll motion hints must cut bits by >2x (hint={hint_bytes} B vs baseline={base_bytes} B)"
    );
    check_sequence(
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        &bitstreams,
        &recons,
        "scrolling-motion-hints",
    );
}

#[test]
fn window_drag_with_motion_hints_reduces_bits_and_decodes_bit_identically() {
    let w = DEFAULT_WIDTH as usize;
    let h = DEFAULT_HEIGHT as usize;
    let mut base_enc = Encoder::new(Config::default()).unwrap();
    let mut hint_enc = Encoder::new(Config::default()).unwrap();

    let mut prev_pos = (80usize, 96usize);
    let win_w = 240usize;
    let win_h = 160usize;

    let f0 = render_desktop_xrgb(w, h, 0, false, Some(prev_pos));
    let _ = base_enc.encode_keyframe_xrgb(&f0).unwrap();
    let kf = hint_enc.encode_keyframe_xrgb(&f0).unwrap();

    let mut bitstreams = vec![kf];
    let mut recons = vec![hint_enc.reconstructed().clone()];

    let mut base_bytes = 0usize;
    let mut hint_bytes = 0usize;

    // Include both even and odd diagonal drag vectors.
    let deltas: [(i32, i32); 6] = [
        (44, 32),
        (37, 25),
        (48, -19),
        (-31, 29),
        (40, 24),
        (-45, -21),
    ];
    for &(dx, dy) in &deltas {
        let next_pos = (
            (prev_pos.0 as i32 + dx) as usize,
            (prev_pos.1 as i32 + dy) as usize,
        );
        let mut mask = [0u64; DEFAULT_DIRTY_MASK_WORDS];
        mark_dirty_rect(&mut mask, w, h, prev_pos.0, prev_pos.1, win_w, win_h);
        mark_dirty_rect(&mut mask, w, h, next_pos.0, next_pos.1, win_w, win_h);

        let fx = render_desktop_xrgb(w, h, 0, false, Some(next_pos));
        let hint = MotionHint {
            x: next_pos.0 as u32,
            y: next_pos.1 as u32,
            width: win_w as u32,
            height: win_h as u32,
            dx,
            dy,
        };
        let b_no_hint = base_enc.encode_inter_xrgb(&fx, &mask).unwrap();
        let b_hint = hint_enc
            .encode_inter_xrgb_with_hints(&fx, &mask, &[hint])
            .unwrap();
        base_bytes += b_no_hint.len();
        hint_bytes += b_hint.len();
        bitstreams.push(b_hint);
        recons.push(hint_enc.reconstructed().clone());
        prev_pos = next_pos;
    }

    assert!(
        hint_bytes * 5 < base_bytes * 4,
        "window-drag motion hints must measurably reduce bits (hint={hint_bytes} B vs baseline={base_bytes} B)"
    );
    check_sequence(
        DEFAULT_WIDTH,
        DEFAULT_HEIGHT,
        &bitstreams,
        &recons,
        "window-drag-motion-hints",
    );
}

#[test]
fn adversarial_untrusted_motion_hints_never_panic_or_corrupt_output() {
    common::on_encoder_stack(|| {
        let w = 256u32;
        let h = 192u32;
        let wu = w as usize;
        let hu = h as usize;
        let mut enc = Encoder::new(Config {
            width: w,
            height: h,
            base_q_idx: DEFAULT_BASE_Q_IDX,
        })
        .unwrap();

        let f0 = render_desktop_xrgb(wu, hu, 0, false, Some((32, 32)));
        let f1 = render_desktop_xrgb(wu, hu, 1, true, Some((64, 48)));
        let mut mask = vec![u64::MAX; dirty_mask_words(w, h)];

        let mut adversarial = vec![
            MotionHint {
                x: u32::MAX,
                y: u32::MAX,
                width: u32::MAX,
                height: u32::MAX,
                dx: i32::MAX,
                dy: i32::MIN,
            },
            MotionHint {
                x: 0,
                y: 0,
                width: 0,
                height: 100,
                dx: 10,
                dy: 10,
            },
            MotionHint {
                x: 0,
                y: 0,
                width: 100,
                height: 0,
                dx: 10,
                dy: 10,
            },
            MotionHint {
                x: 0,
                y: 0,
                width: w,
                height: h,
                dx: 0,
                dy: 0,
            },
            MotionHint {
                x: 0,
                y: 0,
                width: w,
                height: h,
                dx: 5000,
                dy: -5000,
            },
            MotionHint {
                x: 10,
                y: 10,
                width: 200,
                height: 150,
                dx: -120,
                dy: 110,
            },
            MotionHint {
                x: 10,
                y: 10,
                width: 200,
                height: 150,
                dx: 120,
                dy: -110,
            },
            MotionHint {
                x: w - 4,
                y: h - 4,
                width: 100,
                height: 100,
                dx: 3,
                dy: 3,
            },
        ];
        // Flood past the internal MAX_HINTS cap with bogus overlapping hints.
        for i in 0..40i32 {
            adversarial.push(MotionHint {
                x: (i as u32 * 7) % w,
                y: (i as u32 * 5) % h,
                width: 96,
                height: 96,
                dx: i * 3 - 50,
                dy: 40 - i * 2,
            });
        }

        let b0 = enc.encode_keyframe_xrgb(&f0).unwrap();
        let r0 = enc.reconstructed().clone();
        let b1 = enc
            .encode_inter_xrgb_with_hints(&f1, &mask, &adversarial)
            .unwrap();
        let r1 = enc.reconstructed().clone();
        // Follow up with a clean frame to ensure CDFs and motion grid stay bit-exact.
        mask.fill(0);
        let b2 = enc.encode_inter_xrgb(&f1, &mask).unwrap();
        let r2 = enc.reconstructed().clone();

        check_sequence(
            w,
            h,
            &[b0, b1, b2],
            &[r0, r1, r2],
            "adversarial-motion-hints",
        );
    });
}

#[test]
fn settle_quality_frame_snaps_antialiased_text_and_skips_once_settled() {
    let w = 256u32;
    let h = 192u32;
    let wu = w as usize;
    let hu = h as usize;
    let mut enc = Encoder::new(Config {
        width: w,
        height: h,
        base_q_idx: DEFAULT_BASE_Q_IDX,
    })
    .unwrap();

    // Synthesize rich anti-aliased desktop text + colored UI gradient that loses
    // crispness at `DEFAULT_BASE_Q_IDX = 48`.
    let mut xrgb = vec![0u8; wu * hu * 4];
    for y in 0..hu {
        for x in 0..wu {
            let glyph_x = x % 11;
            let glyph_y = y % 15;
            let shade = match (glyph_x, glyph_y) {
                (2 | 8, 2..=12) | (3..=7, 2 | 7) => 240u8,
                (1 | 3 | 7 | 9, 2..=12) => ((x * 19 + y * 29) % 180 + 40) as u8,
                _ => (20 + ((x + y) % 16)) as u8,
            };
            let r = shade;
            let g = shade.saturating_sub(((x * 3) % 17) as u8);
            let b = shade.saturating_add(((y * 5) % 13) as u8);
            set_xrgb(&mut xrgb, wu, x, y, r, g, b);
        }
    }
    let src_frame = Frame::from_xrgb8888(w, h, &xrgb).unwrap();
    let all_dirty = vec![u64::MAX; dirty_mask_words(w, h)];

    let b0 = enc.encode_keyframe_xrgb(&xrgb).unwrap();
    let r0 = enc.reconstructed().clone();

    let err_metric = |recon: &Frame| -> (u64, u8) {
        let mut sad = 0u64;
        let mut max_e = 0u8;
        for y in 0..hu {
            for (&s, &r) in src_frame.y_row(y).iter().zip(recon.y_row(y)) {
                let d = s.abs_diff(r);
                sad += u64::from(d);
                max_e = max_e.max(d);
            }
        }
        (sad, max_e)
    };
    let (sad_before, max_before) = err_metric(&r0);

    // First settle emits a crisp frame at `SETTLE_BASE_Q_IDX`.
    let b1 = enc
        .encode_settle_xrgb(&xrgb, &all_dirty, SETTLE_BASE_Q_IDX)
        .unwrap()
        .expect("anti-aliased text should require settle refinement");
    let r1 = enc.reconstructed().clone();
    let (sad_after, max_after) = err_metric(&r1);
    assert!(
        sad_after * 2 < sad_before && max_after < max_before,
        "settle frame must sharpen text (before: sad={sad_before}, max={max_before}; after: sad={sad_after}, max={max_after})"
    );

    // Calling settle again on the settled frame produces no extra frame once crisp.
    assert!(
        enc.encode_settle_xrgb(&xrgb, &all_dirty, SETTLE_BASE_Q_IDX)
            .unwrap()
            .is_none(),
        "already-settled frame should emit no redundant settle frame"
    );

    // Also verify a lossless settle (`q = 0`) followed by returning to `DEFAULT_BASE_Q_IDX`.
    let b2 = enc
        .encode_settle_xrgb(&xrgb, &all_dirty, 0)
        .unwrap()
        .expect("lossless settle refines remaining 1-2 level diffs");
    let r2 = enc.reconstructed().clone();
    assert_eq!(flatten_visible_i420(&r2), flatten_visible_i420(&src_frame));

    let clean = vec![0u64; dirty_mask_words(w, h)];
    let b3 = enc.encode_inter_xrgb(&xrgb, &clean).unwrap();
    let r3 = enc.reconstructed().clone();

    // A keyframe at the settle quality is as crisp as a settle frame, and the
    // frames after it, at `DEFAULT_BASE_Q_IDX`, build on it.
    let b4 = enc
        .encode_keyframe_xrgb_at(&xrgb, SETTLE_BASE_Q_IDX)
        .unwrap();
    let r4 = enc.reconstructed().clone();
    let (sad_key, max_key) = err_metric(&r4);
    assert!(
        sad_key * 4 < sad_before && max_key <= 4,
        "keyframe at the settle quality isn't crisp (before: sad={sad_before}; keyframe: sad={sad_key}, max={max_key})"
    );
    assert!(
        enc.encode_settle_xrgb(&xrgb, &all_dirty, SETTLE_BASE_Q_IDX)
            .unwrap()
            .is_none(),
        "a crisp keyframe should need no settle frame"
    );
    for y in 0..hu {
        for x in 0..64 {
            set_xrgb(&mut xrgb, wu, x, y, 200, (x * 3) as u8, (y * 2) as u8);
        }
    }
    let mut left = vec![0u64; dirty_mask_words(w, h)];
    mark_dirty_rect(&mut left, wu, hu, 0, 0, 64, hu);
    let b5 = enc.encode_inter_xrgb(&xrgb, &left).unwrap();
    let r5 = enc.reconstructed().clone();

    check_sequence(
        w,
        h,
        &[b0, b1, b2, b3, b4, b5],
        &[r0, r1, r2, r3, r4, r5],
        "settle-quality-sequence",
    );
}
