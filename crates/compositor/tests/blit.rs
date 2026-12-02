//! The blitter against tiny-skia, a rasterizer its author didn't write.
#![cfg(target_os = "linux")]

mod oracle;

use compositor::blit::{self, Canvas, Format, Image, Rect};

/// A small generator, so that each run checks the same cases.
struct Numbers(u64);

impl Numbers {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, end: i32) -> i32 {
        i32::try_from(self.next() % u64::try_from(end).unwrap()).unwrap()
    }

    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

/// A buffer as a client lays it out, with any stride at least a row long.
/// Its alpha is the full range, to blend, but mostly 0 or 255, as windows
/// are. The colours are premultiplied, which tiny-skia needs.
fn image(numbers: &mut Numbers, format: Format) -> (Vec<u8>, i32, i32, i32) {
    let (width, height) = (1 + numbers.below(12), 1 + numbers.below(12));
    let stride = (width + numbers.below(3)) * 4;
    let mut pixels = vec![0; usize::try_from(stride * height).unwrap()];
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = match numbers.below(4) {
            0 => 0,
            1 => numbers.byte(),
            _ => 255,
        };
        for channel in &mut pixel[..3] {
            *channel = match format {
                Format::Argb8888 => {
                    u8::try_from(u16::from(numbers.byte()) * u16::from(alpha) / 255).unwrap()
                }
                Format::Xrgb8888 => numbers.byte(),
            };
        }
        pixel[3] = match format {
            Format::Argb8888 => alpha,
            Format::Xrgb8888 => numbers.byte(),
        };
    }
    (pixels, width, height, stride)
}

#[test]
fn the_blitter_draws_as_tiny_skia_does_inside_the_clip_and_nothing_outside_it() {
    let mut numbers = Numbers(0x2545_f491_4f6c_dd1d);
    for case in 0..2000 {
        let (width, height) = (1 + numbers.below(16), 1 + numbers.below(16));
        let stride = (width + numbers.below(3)) * 4;
        let mut screen: Vec<u8> = (0..stride * height).map(|_| numbers.byte()).collect();
        let format = [Format::Argb8888, Format::Xrgb8888][usize::from(numbers.byte() % 2)];
        let (pixels, image_width, image_height, image_stride) = image(&mut numbers, format);
        let at = (numbers.below(32) - 16, numbers.below(32) - 16);
        let clip = Rect {
            x: numbers.below(24) - 4,
            y: numbers.below(24) - 4,
            width: numbers.below(20),
            height: numbers.below(20),
        };
        let image = Image {
            pixels: &pixels,
            width: image_width,
            height: image_height,
            stride: image_stride,
            format,
        };
        let mut canvas = Canvas {
            pixels: &mut screen,
            width,
            height,
            stride,
        };
        let expected = oracle::blit(&canvas, &image, at, clip).unwrap();
        blit::blit(&mut canvas, &image, at, clip);
        assert_eq!(
            oracle::pixels(&canvas),
            expected,
            "case {case}: {format:?} at {at:?}, clip {clip:?}"
        );
    }
}

#[test]
fn the_blitter_draws_no_row_that_the_buffer_holds_only_part_of() {
    let pixels = [0xff; 4 * 3];
    let image = Image {
        pixels: &pixels,
        width: 2,
        height: 2,
        stride: 8,
        format: Format::Xrgb8888,
    };
    let mut screen = vec![0; 4 * 2 * 2];
    let mut canvas = Canvas {
        pixels: &mut screen,
        width: 2,
        height: 2,
        stride: 8,
    };
    let everywhere = Rect {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
    };
    blit::blit(&mut canvas, &image, (0, 0), everywhere);
    assert_eq!(screen, [[0xff; 8], [0; 8]].concat());
}

#[test]
fn clear_paints_only_the_clip_black() {
    let mut screen = vec![0xff; 4 * 3 * 2];
    let mut canvas = Canvas {
        pixels: &mut screen,
        width: 3,
        height: 2,
        stride: 12,
    };
    let clip = Rect {
        x: 1,
        y: 1,
        width: 5,
        height: 5,
    };
    blit::clear(&mut canvas, clip);
    assert_eq!(
        screen,
        [[0xff; 12].as_slice(), &[0xff; 4], &[0; 8]].concat()
    );
}
