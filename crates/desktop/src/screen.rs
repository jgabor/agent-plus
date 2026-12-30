//! The screen's size, when it has settled, and what the compositor says about
//! what moved on it.

use std::time::{Duration, Instant};

/// The width of the screen, in pixels.
pub const WIDTH: u32 = 1280;
/// The height of the screen, in pixels.
pub const HEIGHT: u32 = 800;

/// Maximum number of untrusted motion hints carried per flush.
pub const MAX_MOTION_HINTS: usize = 16;
/// Wire header bytes for a guest-to-VMM motion hint transfer (`APMHINT1`,
/// count, reserved).
pub const MOTION_HINT_HEADER: usize = 16;
/// Wire bytes for one [`MotionHint`] (`x, y, width, height, dx, dy`).
pub const MOTION_HINT_SIZE: usize = 24;
/// Bytes of the guest hint transfer buffer (`100 x 1` 32-bit pixels = 400 B).
pub const MOTION_HINT_BUFFER_BYTES: usize =
    MOTION_HINT_HEADER + MAX_MOTION_HINTS * MOTION_HINT_SIZE;
pub const MOTION_HINT_MAGIC: [u8; 8] = *b"APMHINT1";
/// Number of `u32` words per hint in the shared mailbox (`x, y, w, h, dx, dy`).
pub const SHARED_HINT_WORDS: usize = 6;
/// How long the screen must go without a flush to have settled.
pub const QUIET: Duration = Duration::from_millis(250);
/// How long after an action's last input the screen has to settle.
pub const LIMIT: Duration = Duration::from_secs(3);

/// A bounded, untrusted optimization hint from the guest compositor saying
/// that pixels in destination rectangle `(x, y, width, height)` moved by
/// `(dx, dy)` pixels from the previous frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionHint {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub dx: i32,
    pub dy: i32,
}

/// Strictly validates an untrusted [`MotionHint`] against the screen bounds.
pub fn validate_motion_hint(hint: MotionHint) -> Option<MotionHint> {
    if hint.width == 0 || hint.height == 0 || (hint.dx == 0 && hint.dy == 0) {
        return None;
    }
    if hint.dx == i32::MIN || hint.dy == i32::MIN {
        return None;
    }
    let right = hint.x.checked_add(hint.width)?;
    let bottom = hint.y.checked_add(hint.height)?;
    if right > WIDTH || bottom > HEIGHT {
        return None;
    }
    if hint.dx.abs() >= WIDTH as i32 || hint.dy.abs() >= HEIGHT as i32 {
        return None;
    }
    // At least part of the shifted source rectangle must lie on the screen.
    let sx0 = (i64::from(hint.x) - i64::from(hint.dx)).max(0);
    let sy0 = (i64::from(hint.y) - i64::from(hint.dy)).max(0);
    let sx1 = (i64::from(right) - i64::from(hint.dx)).min(i64::from(WIDTH));
    let sy1 = (i64::from(bottom) - i64::from(hint.dy)).min(i64::from(HEIGHT));
    if sx0 >= sx1 || sy0 >= sy1 {
        return None;
    }
    Some(hint)
}

/// Packs a [`MotionHint`] into its 6 wire `u32` words (`x, y, width, height, dx, dy`).
pub const fn hint_words(hint: MotionHint) -> [u32; SHARED_HINT_WORDS] {
    [
        hint.x,
        hint.y,
        hint.width,
        hint.height,
        hint.dx as u32,
        hint.dy as u32,
    ]
}

/// Encodes up to [`MAX_MOTION_HINTS`] hints into `out` (at least
/// [`MOTION_HINT_BUFFER_BYTES`] bytes) for transfer over a 2D virtio-gpu buffer.
pub fn encode_motion_hints(hints: &[MotionHint], out: &mut [u8]) {
    if out.len() < MOTION_HINT_HEADER {
        return;
    }
    let max_fit = ((out.len() - MOTION_HINT_HEADER) / MOTION_HINT_SIZE).min(MAX_MOTION_HINTS);
    let mut written = 0usize;
    for &hint in hints {
        if written >= max_fit {
            break;
        }
        let Some(hint) = validate_motion_hint(hint) else {
            continue;
        };
        let off = MOTION_HINT_HEADER + written * MOTION_HINT_SIZE;
        for (i, field) in hint_words(hint).into_iter().enumerate() {
            out[off + i * 4..off + i * 4 + 4].copy_from_slice(&field.to_le_bytes());
        }
        written += 1;
    }
    out[..8].copy_from_slice(&MOTION_HINT_MAGIC);
    out[8..12].copy_from_slice(&(written as u32).to_le_bytes());
    out[12..16].copy_from_slice(&0_u32.to_le_bytes());
}

/// A wait for the screen to settle after an action's last input. It has
/// settled once it goes [`QUIET`] without a flush, unless [`LIMIT`] passes
/// first. The caller says what time it is, each time.
#[derive(Clone, Copy, Debug)]
pub struct Settling {
    /// When the limit passes.
    limit: Instant,
    /// When the action's last input was sent, or the last flush since.
    last: Instant,
    /// Whether a quiet time has passed already.
    settled: bool,
}

/// Where a [`Settling`] wait stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle {
    /// The screen settled.
    Settled,
    /// The limit passed before the screen settled.
    Unsettled,
    /// Nothing is known before this time, unless a flush comes first.
    Until(Instant),
}

impl Settling {
    /// A wait that starts at `input`, when the action's last input was sent.
    pub fn after(input: Instant) -> Self {
        Self {
            limit: input + LIMIT,
            last: input,
            settled: false,
        }
    }

    /// The screen was flushed at `now`.
    pub fn drawn(&mut self, now: Instant) {
        self.settled |= self.quiet_by(now);
        self.last = self.last.max(now);
    }

    /// Where the wait stands at `now`.
    pub fn at(&self, now: Instant) -> Settle {
        if self.settled || self.quiet_by(now) {
            Settle::Settled
        } else if now >= self.limit {
            Settle::Unsettled
        } else {
            Settle::Until((self.last + QUIET).min(self.limit))
        }
    }

    /// Whether the screen had gone a quiet time without a flush by `now`,
    /// within the limit.
    fn quiet_by(&self, now: Instant) -> bool {
        let quiet = self.last + QUIET;
        quiet <= now && quiet <= self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The time `millis` after `start`.
    fn after(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    // spec(OS): **Settled results.** An action returns once the screen has stopped changing, which is when the compositor has drawn nothing new for 250 milliseconds.
    #[test]
    fn the_screen_settles_once_a_quiet_time_passes_with_no_flush() {
        let start = Instant::now();
        let settling = Settling::after(start);
        assert_eq!(settling.at(start), Settle::Until(after(start, 250)));
        assert_eq!(
            settling.at(after(start, 249)),
            Settle::Until(after(start, 250))
        );
        assert_eq!(settling.at(after(start, 250)), Settle::Settled);
        // A flush starts the quiet time again.
        let mut settling = Settling::after(start);
        settling.drawn(after(start, 100));
        assert_eq!(
            settling.at(after(start, 250)),
            Settle::Until(after(start, 350))
        );
        assert_eq!(
            settling.at(after(start, 349)),
            Settle::Until(after(start, 350))
        );
        assert_eq!(settling.at(after(start, 350)), Settle::Settled);
        // A quiet time that ended before a flush counts, though nobody
        // looked until after the flush.
        let mut settling = Settling::after(start);
        settling.drawn(after(start, 250));
        settling.drawn(after(start, 251));
        assert_eq!(settling.at(after(start, 251)), Settle::Settled);
    }

    // spec(OS): If the screen is still changing 3 seconds after the action sent its last input, as with a video or a spinner, the action returns anyway and says so.
    #[test]
    fn a_screen_that_keeps_changing_is_unsettled_at_the_limit() {
        let start = Instant::now();
        let mut settling = Settling::after(start);
        for millis in (200..3000).step_by(200) {
            settling.drawn(after(start, millis));
        }
        assert_eq!(
            settling.at(after(start, 2999)),
            Settle::Until(after(start, 3000))
        );
        assert_eq!(settling.at(after(start, 3000)), Settle::Unsettled);
        // A quiet time that ends after the limit doesn't count, whenever
        // anybody looks.
        assert_eq!(settling.at(after(start, 60_000)), Settle::Unsettled);
        settling.drawn(after(start, 60_000));
        assert_eq!(settling.at(after(start, 60_000)), Settle::Unsettled);
        // One that ends at the limit does.
        let mut settling = Settling::after(start);
        settling.drawn(after(start, 2750));
        assert_eq!(settling.at(after(start, 3000)), Settle::Settled);
    }

    /// A hint that is valid, for a test to change.
    const HINT: MotionHint = MotionHint {
        x: 100,
        y: 120,
        width: 300,
        height: 200,
        dx: 24,
        dy: -16,
    };

    #[test]
    fn a_motion_hint_stays_on_the_screen_and_moves_by_less_than_it() {
        let whole = MotionHint {
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
            dx: 1279,
            dy: -799,
        };
        let last = MotionHint {
            x: 1279,
            y: 799,
            width: 1,
            height: 1,
            dx: 0,
            dy: 1,
        };
        let across = MotionHint { dy: 0, ..HINT };
        for hint in [HINT, whole, last, across] {
            assert_eq!(validate_motion_hint(hint), Some(hint));
        }
        for hint in [
            MotionHint { width: 0, ..HINT },
            MotionHint { height: 0, ..HINT },
            MotionHint {
                dx: 0,
                dy: 0,
                ..HINT
            },
            MotionHint { x: 981, ..HINT },
            MotionHint { y: 601, ..HINT },
            MotionHint {
                x: u32::MAX,
                ..HINT
            },
            MotionHint {
                y: u32::MAX,
                ..HINT
            },
            MotionHint { dx: 1280, ..whole },
            MotionHint { dy: -800, ..whole },
            MotionHint {
                dx: i32::MIN,
                ..HINT
            },
            MotionHint {
                dy: i32::MIN,
                ..HINT
            },
            // What moved here came from past an edge of the screen, whole.
            MotionHint { dx: 400, ..HINT },
            MotionHint { dx: -1180, ..HINT },
            MotionHint { dy: 320, ..HINT },
            MotionHint { dy: -680, ..HINT },
        ] {
            assert_eq!(validate_motion_hint(hint), None, "{hint:?}");
        }
    }

    #[test]
    fn hints_are_a_header_then_each_valid_hint_s_six_numbers() {
        let invalid = MotionHint { width: 0, ..HINT };
        let mut wire = [0xff; 44];
        encode_motion_hints(&[invalid, HINT], &mut wire);
        let mut expected = b"APMHINT1".to_vec();
        for word in [1, 0, 100, 120, 300, 200, 24, -16_i32] {
            expected.extend(word.to_le_bytes());
        }
        expected.extend([0xff; 4]);
        assert_eq!(wire[..], expected);

        // As many as fit, and 16 at the most.
        for (bytes, fit) in [(16, 0), (39, 0), (40, 1), (400, 16), (424, 16)] {
            let mut wire = vec![0; bytes];
            encode_motion_hints(&[HINT; 17], &mut wire);
            assert_eq!(wire[8..12], [fit, 0, 0, 0], "{bytes} bytes");
        }
        let mut short = [7; 15];
        encode_motion_hints(&[HINT], &mut short);
        assert_eq!(short, [7; 15]);
    }
}
