//! AV1 §7.11.2 8-bit intra prediction (with `enable_intra_edge_filter = 0`).

/// AV1 intra prediction modes used by the keyframe encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum IntraMode {
    Dc = 0,
    Vertical = 1,
    Horizontal = 2,
    Smooth = 9,
    SmoothVertical = 10,
    SmoothHorizontal = 11,
    Paeth = 12,
}

impl IntraMode {
    pub(crate) const LUMA_CANDIDATES: [Self; 7] = [
        Self::Dc,
        Self::Vertical,
        Self::Horizontal,
        Self::Smooth,
        Self::SmoothVertical,
        Self::SmoothHorizontal,
        Self::Paeth,
    ];

    pub(crate) const fn symbol(self) -> usize {
        self as usize
    }

    /// Whether AV1 codes an `angle_delta` symbol for this mode (for blocks >= 8x8).
    pub(crate) const fn is_directional(self) -> bool {
        matches!(self, Self::Vertical | Self::Horizontal)
    }
}

/// Normative AV1 §7.11.2.6 smooth weights for sizes 4, 8, 16, 32, and 64.
#[rustfmt::skip]
const SMOOTH_WEIGHTS: [u8; 124] = [
    // 4
    255, 149, 85, 64,
    // 8
    255, 197, 146, 105, 73, 50, 37, 32,
    // 16
    255, 225, 196, 170, 145, 123, 102, 84, 68, 54, 43, 33, 26, 20, 17, 16,
    // 32
    255, 240, 225, 210, 196, 182, 169, 157, 145, 133, 122, 111, 101, 92, 83, 74,
    66, 59, 52, 45, 39, 34, 29, 25, 21, 17, 14, 12, 10, 9, 8, 8,
    // 64
    255, 248, 240, 233, 225, 218, 210, 203, 196, 189, 182, 176, 169, 163, 156, 150,
    144, 138, 133, 127, 121, 116, 111, 106, 101, 96, 91, 86, 82, 77, 73, 69,
    65, 61, 57, 54, 50, 47, 44, 41, 38, 35, 32, 29, 27, 25, 22, 20,
    18, 16, 15, 13, 12, 10, 9, 8, 7, 6, 6, 5, 5, 4, 4, 4,
];

fn smooth_weights(n: usize) -> &'static [u8] {
    &SMOOTH_WEIGHTS[n - 4..2 * n - 4]
}

/// Prepared above, left, and top-left reference edges for an `n x n` block (AV1 §7.11.2.1).
pub(crate) struct IntraEdges {
    above: [u8; 64],
    left: [u8; 64],
    top_left: u8,
    have_top: bool,
    have_left: bool,
    size: usize,
}

impl IntraEdges {
    /// Gather reference pixels for a square `size x size` block at `(x, y)` from
    /// already-reconstructed `plane` (dimensions `coded_w x coded_h`, row stride `stride`).
    pub(crate) fn gather(
        plane: &[u8],
        stride: usize,
        coded_w: usize,
        coded_h: usize,
        x: usize,
        y: usize,
        size: usize,
    ) -> Self {
        let have_top = y > 0;
        let have_left = x > 0;
        let mut above = [127u8; 64];
        let mut left = [129u8; 64];

        if have_top {
            let max_x = coded_w - 1;
            let row_off = (y - 1) * stride;
            for (c, dst) in above.iter_mut().enumerate().take(size) {
                let sx = (x + c).min(max_x);
                *dst = plane[row_off + sx];
            }
        }
        if have_left {
            let max_y = coded_h - 1;
            for (r, dst) in left.iter_mut().enumerate().take(size) {
                let sy = (y + r).min(max_y);
                *dst = plane[sy * stride + (x - 1)];
            }
        }

        if !have_top && have_left {
            above[..size].fill(left[0]);
        } else if have_top && !have_left {
            left[..size].fill(above[0]);
        }

        let top_left = match (have_top, have_left) {
            (true, true) => plane[(y - 1) * stride + (x - 1)],
            (true, false) => above[0],
            (false, true) => left[0],
            (false, false) => 128,
        };

        Self {
            above,
            left,
            top_left,
            have_top,
            have_left,
            size,
        }
    }

    /// Predict a square `size x size` block into contiguous row-major `dst` (`size * size`).
    pub(crate) fn predict(&self, mode: IntraMode, dst: &mut [u8]) {
        let n = self.size;
        debug_assert!(dst.len() >= n * n);
        match mode {
            IntraMode::Dc => {
                let dc = match (self.have_top, self.have_left) {
                    (true, true) => {
                        let sum: u32 = self.above[..n]
                            .iter()
                            .chain(&self.left[..n])
                            .map(|&v| u32::from(v))
                            .sum();
                        ((sum + n as u32) / (2 * n as u32)) as u8
                    }
                    (true, false) => {
                        let sum: u32 = self.above[..n].iter().map(|&v| u32::from(v)).sum();
                        ((sum + (n as u32 >> 1)) / n as u32) as u8
                    }
                    (false, true) => {
                        let sum: u32 = self.left[..n].iter().map(|&v| u32::from(v)).sum();
                        ((sum + (n as u32 >> 1)) / n as u32) as u8
                    }
                    (false, false) => 128,
                };
                dst[..n * n].fill(dc);
            }
            IntraMode::Vertical => {
                for r in 0..n {
                    dst[r * n..r * n + n].copy_from_slice(&self.above[..n]);
                }
            }
            IntraMode::Horizontal => {
                for r in 0..n {
                    dst[r * n..r * n + n].fill(self.left[r]);
                }
            }
            IntraMode::Smooth | IntraMode::SmoothVertical | IntraMode::SmoothHorizontal => {
                let weights = smooth_weights(n);
                let bottom = u32::from(self.left[n - 1]);
                let right = u32::from(self.above[n - 1]);
                for r in 0..n {
                    let wy = u32::from(weights[r]);
                    let l = u32::from(self.left[r]);
                    for c in 0..n {
                        let wx = u32::from(weights[c]);
                        let t = u32::from(self.above[c]);
                        let vert = wy * t + (256 - wy) * bottom;
                        let horz = wx * l + (256 - wx) * right;
                        dst[r * n + c] = match mode {
                            IntraMode::Smooth => ((vert + horz + 256) >> 9) as u8,
                            IntraMode::SmoothVertical => ((vert + 128) >> 8) as u8,
                            _ => ((horz + 128) >> 8) as u8,
                        };
                    }
                }
            }
            IntraMode::Paeth => {
                let tl = i32::from(self.top_left);
                for r in 0..n {
                    let l = i32::from(self.left[r]);
                    for c in 0..n {
                        let t = i32::from(self.above[c]);
                        let base = l + t - tl;
                        let dl = (base - l).abs();
                        let dt = (base - t).abs();
                        let dc = (base - tl).abs();
                        dst[r * n + c] = if dl <= dt && dl <= dc {
                            self.left[r]
                        } else if dt <= dc {
                            self.above[c]
                        } else {
                            self.top_left
                        };
                    }
                }
            }
        }
    }
}
