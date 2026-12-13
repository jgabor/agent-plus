//! Multi-frame verification of damage-driven inter skip blocks, residual
//! coding, and AV1 screen-content palette mode against `nanocodec` (`av1`
//! dev-dependency), `dav1d`, and `ffmpeg`.

mod common;

use av1::{
    Config, DEFAULT_DIRTY_MASK_WORDS, DEFAULT_HEIGHT, DEFAULT_WIDTH, Encoder, Frame,
    SUPERBLOCK_SIZE, dirty_mask_words,
};
use common::{assert_sequence_matches_decoders, flatten_visible_i420};

/// Mark all 64x64 superblocks intersecting pixel rectangle `[x, x+w) x [y, y+h)`.
fn mark_dirty_rect(
    mask: &mut [u64],
    frame_w: usize,
    frame_h: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
) {
    if w == 0 || h == 0 {
        return;
    }
    let sb_cols = frame_w.div_ceil(SUPERBLOCK_SIZE);
    let x1 = (x + w).min(frame_w);
    let y1 = (y + h).min(frame_h);
    if x >= x1 || y >= y1 {
        return;
    }
    let c0 = x / SUPERBLOCK_SIZE;
    let c1 = (x1 - 1) / SUPERBLOCK_SIZE;
    let r0 = y / SUPERBLOCK_SIZE;
    let r1 = (y1 - 1) / SUPERBLOCK_SIZE;
    for sr in r0..=r1 {
        for sc in c0..=c1 {
            let idx = sr * sb_cols + sc;
            mask[idx / 64] |= 1u64 << (idx % 64);
        }
    }
}

/// Set one XRGB8888 pixel `(r, g, b)` at `(x, y)` in `[B, G, R, X]` order.
#[inline]
fn set_xrgb(buf: &mut [u8], width: usize, x: usize, y: usize, r: u8, g: u8, b: u8) {
    let off = (y * width + x) * 4;
    buf[off] = b;
    buf[off + 1] = g;
    buf[off + 2] = r;
    buf[off + 3] = 0;
}

/// Draw a synthetic desktop frame with top bar, wallpaper gradient, window
/// chrome, and terminal text lines scrolled by `scroll_lines`, plus an optional
/// blinking cursor and floating window offset.
fn render_desktop_xrgb(
    width: usize,
    height: usize,
    scroll_lines: usize,
    cursor_on: bool,
    window_pos: Option<(usize, usize)>,
) -> Vec<u8> {
    let mut buf = vec![0u8; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let (r, g, b) = if y < 32 {
                (30, 34, (44 + (x * 40 / width.max(1))) as u8)
            } else if (80..720).contains(&y) && (100..1180).contains(&x) {
                if y < 112 {
                    (46, 52, 64)
                } else if y == 112 || x == 100 || x == 1179 || y == 719 {
                    (136, 192, 208)
                } else if (160..660).contains(&y) && (140..1140).contains(&x) {
                    let row = (y - 160) % 16;
                    let col = (x - 140) % 8;
                    let line = (y - 160) / 16 + scroll_lines;
                    let ch = (x - 140) / 8;
                    let ink = (2..12).contains(&row)
                        && (1..7).contains(&col)
                        && (line * 31 + ch * 17 + row * 7 + col * 13).is_multiple_of(5);
                    if ink {
                        // Colored syntax-highlighted text lines exercise both Y and UV palettes.
                        match line % 3 {
                            0 => (236, 239, 244),
                            1 => (163, 190, 140),
                            _ => (136, 192, 208),
                        }
                    } else {
                        (24, 28, 36)
                    }
                } else {
                    (36, 40, 50)
                }
            } else {
                let r = (20 + (x * 60 / width.max(1))) as u8;
                let g = (35 + (y * 80 / height.max(1))) as u8;
                let b = (70 + ((x + y) * 90 / (width + height).max(1))) as u8;
                (r, g, b)
            };
            set_xrgb(&mut buf, width, x, y, r, g, b);
        }
    }

    // Optional blinking terminal cursor inside one superblock at (200..210, 200..218).
    if cursor_on && width >= 220 && height >= 220 {
        for y in 200..218 {
            for x in 200..210 {
                set_xrgb(&mut buf, width, x, y, 235, 203, 139);
            }
        }
    }

    // Optional floating window (240x160) with title bar, 2px border, and crisp text.
    if let Some((wx, wy)) = window_pos {
        let ww = 240usize;
        let wh = 160usize;
        for dy in 0..wh {
            let y = wy + dy;
            if y >= height {
                break;
            }
            for dx in 0..ww {
                let x = wx + dx;
                if x >= width {
                    break;
                }
                let (r, g, b) = if dy < 2 || dx < 2 || dy >= wh - 2 || dx >= ww - 2 {
                    (191, 97, 106)
                } else if dy < 26 {
                    (59, 66, 82)
                } else {
                    let row = (dy - 26) % 12;
                    let col = (dx - 2) % 6;
                    let ink = (2..9).contains(&row)
                        && (1..5).contains(&col)
                        && (dy / 12 * 13 + dx / 6 * 7 + row + col).is_multiple_of(3);
                    if ink { (248, 248, 242) } else { (40, 42, 54) }
                };
                set_xrgb(&mut buf, width, x, y, r, g, b);
            }
        }
    }

    buf
}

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
