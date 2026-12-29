//! A PNG of what is on the screen.

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Eight bits for each of red, green, and blue.
const PNG_DEPTH: u8 = 8;
const PNG_RGB: u8 = 2;
/// The rows go unfiltered. Screens of flat areas and text deflate well
/// without, and the fastest level keeps a screenshot short of the guest's
/// pace.
const PNG_NO_FILTER: u8 = 0;
const PNG_LEVEL: u8 = 1;

/// `width` by `height` pixels of `rgb`, row by row from the top left, each
/// one byte of red, green, and blue, as a PNG. Pixels past the end of `rgb`
/// are black. `width` and `height` are each at least 1, as a PNG's are.
pub fn png(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let row = width as usize * 3;
    let mut rows = Vec::with_capacity((row + 1) * height as usize);
    for y in 0..height as usize {
        rows.push(PNG_NO_FILTER);
        let start = rows.len();
        let line = rgb.get(y * row..).unwrap_or_default();
        rows.extend_from_slice(&line[..row.min(line.len())]);
        rows.resize(start + row, 0);
    }
    let mut header = Vec::with_capacity(13);
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    // The depth, the color type, and the standard compression, filtering,
    // and no interlace.
    header.extend([PNG_DEPTH, PNG_RGB, 0, 0, 0]);
    let data = miniz_oxide::deflate::compress_to_vec_zlib(&rows, PNG_LEVEL);
    let mut png = PNG_SIGNATURE.to_vec();
    for (kind, body) in [(b"IHDR", &header[..]), (b"IDAT", &data), (b"IEND", &[])] {
        png.extend((body.len() as u32).to_be_bytes());
        let start = png.len();
        png.extend(kind);
        png.extend(body);
        png.extend(crc32(&png[start..]).to_be_bytes());
    }
    png
}

/// The CRC-32 that PNG and zlib use, a byte at a time.
fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0; 256];
        let mut at = 0;
        while at < 256 {
            let mut value = at as u32;
            let mut bit = 0;
            while bit < 8 {
                value = match value & 1 {
                    1 => 0xedb8_8320 ^ (value >> 1),
                    _ => value >> 1,
                };
                bit += 1;
            }
            table[at] = value;
            at += 1;
        }
        table
    };
    !bytes.iter().fold(!0, |crc, byte| {
        TABLE[((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `png` gives for a PNG, as red, green, and blue, and its size.
    fn decoded(png: &[u8]) -> Result<(Vec<u8>, u32, u32), png::DecodingError> {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info()?;
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels)?;
        assert_eq!(
            (info.color_type, info.bit_depth),
            (png::ColorType::Rgb, png::BitDepth::Eight)
        );
        pixels.truncate(info.buffer_size());
        Ok((pixels, info.width, info.height))
    }

    #[test]
    fn any_size_of_image_decodes_to_its_pixels_and_black_past_their_end() {
        let rgb: Vec<u8> = (0..=255).cycle().take(3 * 7 * 5).collect();
        for (width, height) in [(1, 1), (7, 5), (5, 7), (1, 105), (300, 2)] {
            let (pixels, ..) = decoded(&png(&rgb, width, height)).unwrap();
            let mut expected = rgb.clone();
            expected.resize((3 * width * height) as usize, 0);
            expected.truncate((3 * width * height) as usize);
            assert_eq!(pixels, expected, "{width} by {height}");
        }
    }

    #[test]
    fn the_oracle_refuses_a_png_whose_checksum_is_wrong() {
        let mut screenshot = png(&[1, 2, 3], 1, 1);
        decoded(&screenshot).unwrap();
        // The last byte of the image data's checksum.
        let at = screenshot.len() - 12 - 1;
        screenshot[at] ^= 1;
        assert!(decoded(&screenshot).is_err());
    }
}
