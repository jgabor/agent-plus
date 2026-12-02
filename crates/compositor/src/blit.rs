//! Draws a window's shared-memory buffer onto the screen. Every pixel is 32
//! bits, little-endian, as `wl_shm` and DRM lay them out: blue, green, red,
//! then alpha or an unused byte. A client chose every number of its buffer,
//! so nothing here trusts one: what lies outside a slice isn't drawn.

/// How a client's buffer holds its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Colours premultiplied by the alpha in the fourth byte.
    Argb8888,
    /// Opaque colours, with the fourth byte unused.
    Xrgb8888,
}

/// Pixels in rows, `stride` bytes apart.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    pub pixels: &'a [u8],
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub format: Format,
}

/// The screen's pixels, as XRGB8888 in rows `stride` bytes apart.
#[derive(Debug)]
pub struct Canvas<'a> {
    pub pixels: &'a mut [u8],
    pub width: i32,
    pub height: i32,
    pub stride: i32,
}

/// A rectangle of the screen, from its top left corner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// The columns and the rows of `self`, of `canvas`, and of `width` by
    /// `height` at `at` that all three share, each as a start and an end.
    fn shared(self, canvas: &Canvas, at: (i32, i32), width: i32, height: i32) -> [(i64, i64); 2] {
        let span =
            |start: i32, length: i32| (i64::from(start), i64::from(start) + i64::from(length));
        let overlap = |spans: [(i64, i64); 3]| {
            let start = spans.iter().map(|span| span.0).max().unwrap_or(0);
            let end = spans.iter().map(|span| span.1).min().unwrap_or(0);
            (start, end.max(start))
        };
        [
            overlap([
                span(self.x, self.width),
                span(0, canvas.width),
                span(at.0, width),
            ]),
            overlap([
                span(self.y, self.height),
                span(0, canvas.height),
                span(at.1, height),
            ]),
        ]
    }
}

/// Paints the part of `canvas` inside `clip` black.
pub fn clear(canvas: &mut Canvas, clip: Rect) {
    let [columns, rows] = clip.shared(canvas, (0, 0), canvas.width, canvas.height);
    for y in rows.0..rows.1 {
        if let Some(row) = row_mut(canvas, y, columns) {
            row.fill(0);
        }
    }
}

/// Draws `image` over `canvas` with its top left corner at `at`, inside
/// `clip` only.
pub fn blit(canvas: &mut Canvas, image: &Image, at: (i32, i32), clip: Rect) {
    let [columns, rows] = clip.shared(canvas, at, image.width, image.height);
    let stride = i64::from(image.stride);
    for y in rows.0..rows.1 {
        let start = (y - i64::from(at.1)) * stride + (columns.0 - i64::from(at.0)) * 4;
        let end = start + (columns.1 - columns.0) * 4;
        let source = usize::try_from(start)
            .ok()
            .zip(usize::try_from(end).ok())
            .and_then(|(start, end)| image.pixels.get(start..end));
        let (Some(source), Some(row)) = (source, row_mut(canvas, y, columns)) else {
            continue;
        };
        match image.format {
            Format::Xrgb8888 => row.copy_from_slice(source),
            Format::Argb8888 => {
                let pixels = row.as_chunks_mut::<4>().0.iter_mut();
                for (drawn, over) in pixels.zip(source.as_chunks::<4>().0) {
                    let behind = u32::from(255 - over[3]);
                    for channel in 0..3 {
                        // Premultiplied "over", rounded to the nearest.
                        let sum =
                            u32::from(over[channel]) * 255 + u32::from(drawn[channel]) * behind;
                        drawn[channel] = u8::try_from((sum + 127) / 255).unwrap_or(255);
                    }
                }
            }
        }
    }
}

/// The bytes of `canvas`'s row `y`, from column `columns.0` to `columns.1`.
fn row_mut<'a>(canvas: &'a mut Canvas, y: i64, columns: (i64, i64)) -> Option<&'a mut [u8]> {
    let start = y * i64::from(canvas.stride) + columns.0 * 4;
    let end = start + (columns.1 - columns.0) * 4;
    let range = usize::try_from(start).ok()?..usize::try_from(end).ok()?;
    canvas.pixels.get_mut(range)
}
