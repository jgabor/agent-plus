//! tiny-skia's answer for what the blitter draws. Its author didn't write
//! the blitter, so the crate's test and the nightly fuzzer both compare
//! against it.

use compositor::blit::{Canvas, Format, Image, Rect};
use tiny_skia::{BlendMode, FilterQuality, IntSize, Pixmap, PixmapPaint, Transform};

/// The farthest from the canvas that tiny-skia places a buffer exactly. It
/// panics on positions near `i32::MAX`, and its `f32`s lose whole pixels
/// past 2 to the 24th.
const FAR: u32 = 1 << 20;

/// The red, green, and blue of each pixel of `canvas`, row by row, once
/// `image` is drawn over it at `at`, inside `clip` only. `None` if tiny-skia
/// can't judge `image`: its sides aren't positive, its rows don't fit its
/// stride and its pixels, its colours aren't premultiplied, or it is so far
/// away that tiny-skia's arithmetic overflows.
pub fn blit(canvas: &Canvas, image: &Image, at: (i32, i32), clip: Rect) -> Option<Vec<[u8; 3]>> {
    if at.0.unsigned_abs().max(at.1.unsigned_abs()) > FAR {
        return None;
    }
    let opaque = image.format == Format::Xrgb8888;
    let mut expected = pixmap(
        canvas.pixels,
        canvas.width,
        canvas.height,
        canvas.stride,
        true,
    )?;
    let source = pixmap(
        image.pixels,
        image.width,
        image.height,
        image.stride,
        opaque,
    )?;
    let paint = PixmapPaint {
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Nearest,
        ..PixmapPaint::default()
    };
    expected.draw_pixmap(
        at.0,
        at.1,
        source.as_ref(),
        &paint,
        Transform::identity(),
        None,
    );
    let before = pixmap(
        canvas.pixels,
        canvas.width,
        canvas.height,
        canvas.stride,
        true,
    )?;
    let holds =
        |start: i32, length: i32, at: i32| (start..start.saturating_add(length)).contains(&at);
    // tiny-skia rounds -1 to 0, and draws at least a pixel each way, so it
    // draws a buffer one pixel wide or high at -1 on the canvas's edge. What
    // it draws outside the buffer's own rectangle doesn't count.
    let mut drawn = Vec::new();
    for y in 0..canvas.height {
        for x in 0..canvas.width {
            let inside = holds(clip.x, clip.width, x)
                && holds(clip.y, clip.height, y)
                && holds(at.0, image.width, x)
                && holds(at.1, image.height, y);
            let from = if inside { &expected } else { &before };
            let pixel = from.pixel(x.try_into().ok()?, y.try_into().ok()?)?;
            drawn.push([pixel.red(), pixel.green(), pixel.blue()]);
        }
    }
    Some(drawn)
}

/// The red, green, and blue of each pixel of `canvas`, row by row.
pub fn pixels(canvas: &Canvas) -> Vec<[u8; 3]> {
    let mut seen = Vec::new();
    for y in 0..canvas.height {
        for x in 0..canvas.width {
            let at = usize::try_from(y * canvas.stride + x * 4).unwrap();
            seen.push([
                canvas.pixels[at + 2],
                canvas.pixels[at + 1],
                canvas.pixels[at],
            ]);
        }
    }
    seen
}

/// `pixels`, `stride` bytes a row, as tiny-skia's premultiplied RGBA.
fn pixmap(pixels: &[u8], width: i32, height: i32, stride: i32, opaque: bool) -> Option<Pixmap> {
    let row = usize::try_from(width).ok()?.checked_mul(4)?;
    let stride = usize::try_from(stride)
        .ok()
        .filter(|stride| *stride >= row)?;
    let mut data = Vec::new();
    for y in 0..usize::try_from(height).ok()? {
        let start = y.checked_mul(stride)?;
        for pixel in pixels
            .get(start..start.checked_add(row)?)?
            .as_chunks::<4>()
            .0
        {
            let alpha = if opaque { 255 } else { pixel[3] };
            if pixel[..3].iter().any(|channel| *channel > alpha) {
                return None;
            }
            data.extend([pixel[2], pixel[1], pixel[0], alpha]);
        }
    }
    let size = IntSize::from_wh(width.try_into().ok()?, height.try_into().ok()?)?;
    Pixmap::from_vec(data, size)
}
