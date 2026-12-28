//! The `image` item: a PNG made into black and white dots, no wider than its paper.

use std::io::Cursor;

use base64::prelude::{Engine, BASE64_STANDARD};
use print_contract::v2::{MAX_IMAGE_DATA, MAX_IMAGE_DOTS, MAX_IMAGE_ROWS};

use crate::picture::Picture;

/// Darker than this is black, of 0 (black) to 255 (white).
const HALF: u64 = 128;

/// The PNG in `data` (base64), made smaller by a whole number of times until it is at most `width`
/// dots wide: a dot of the paper is the mean of the dots it stands for. What is transparent is white.
pub fn picture(data: &str, width: u16) -> Result<Picture, String> {
    if data.len() > MAX_IMAGE_DATA {
        return Err(format!(
            "image.data is {} characters, more than {MAX_IMAGE_DATA}",
            data.len()
        ));
    }
    let file = BASE64_STANDARD
        .decode(data)
        .map_err(|e| format!("image.data is not base64: {e}"))?;
    let wrong = |e: png::DecodingError| format!("image.data is not a PNG that can be read: {e}");
    let mut decoder = png::Decoder::new(Cursor::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    decoder.set_ignore_text_chunk(true);
    let mut reader = decoder.read_info().map_err(wrong)?;
    // Looked at before a byte of it is unpacked: a small file may unpack to a very large picture.
    let (w, h) = reader.info().size();
    let largest = || format!("image.data is {w} x {h} dots, more than {MAX_IMAGE_DOTS} together");
    if u64::from(w) * u64::from(h) > MAX_IMAGE_DOTS {
        return Err(largest());
    }
    let step = w.div_ceil(u32::from(width.max(1))).max(1);
    let rows = h.div_ceil(step);
    if rows > MAX_IMAGE_ROWS {
        return Err(format!(
            "image.data would be {rows} dots high on this paper, more than {MAX_IMAGE_ROWS}"
        ));
    }
    let mut dots = vec![0; reader.output_buffer_size().ok_or_else(largest)?];
    let frame = reader.next_frame(&mut dots).map_err(wrong)?;
    let (samples, line) = (frame.color_type.samples(), frame.line_size);
    let light = |x: u32, y: u32| -> u64 {
        let at = y as usize * line + x as usize * samples;
        let sample = |i: usize| u64::from(dots[at + i]);
        let (grey, seen) = match samples {
            1 => (sample(0), 255),
            2 => (sample(0), sample(1)),
            _ => {
                let grey = (299 * sample(0) + 587 * sample(1) + 114 * sample(2)) / 1000;
                (grey, if samples == 4 { sample(3) } else { 255 })
            }
        };
        (grey * seen + 255 * (255 - seen)) / 255
    };
    let dark = |x: u32, y: u32| {
        let (mut sum, mut count) = (0, 0);
        for y in (y * step..h).take(step as usize) {
            for x in (x * step..w).take(step as usize) {
                sum += light(x, y);
                count += 1;
            }
        }
        sum < HALF * count
    };
    Ok(Picture::of(w.div_ceil(step), rows, dark))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG of `width` dots across, `samples` a dot.
    fn file(width: u32, color: png::ColorType, dots: &[u8]) -> String {
        let height = dots.len() as u32 / width / color.samples() as u32;
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(dots).unwrap();
        writer.finish().unwrap();
        BASE64_STANDARD.encode(out)
    }

    fn drawn(data: &str, width: u16) -> Vec<String> {
        let p = &picture(data, width).unwrap();
        let row = |y| (0..p.width()).map(move |x| if p.dark(x, y) { '#' } else { '.' });
        (0..p.height()).map(|y| row(y).collect()).collect()
    }

    #[test]
    fn darker_than_half_is_black() {
        use png::ColorType::{Grayscale, GrayscaleAlpha, Rgb, Rgba};
        assert_eq!(drawn(&file(4, Grayscale, &[0, 127, 128, 255]), 9), ["##.."]);
        // Black that is seen whole, by half and a little less, and not at all.
        let dots = [0, 255, 0, 128, 0, 127, 0, 0];
        assert_eq!(drawn(&file(4, GrayscaleAlpha, &dots), 9), ["##.."]);
        // Red and blue are dark, green and yellow light.
        let dots = [255, 0, 0, 0, 0, 255, 0, 255, 0, 255, 255, 0];
        assert_eq!(drawn(&file(4, Rgb, &dots), 9), ["##.."]);
        let dots = [0, 0, 0, 255, 0, 0, 0, 0];
        assert_eq!(drawn(&file(2, Rgba, &dots), 9), ["#."]);
    }

    #[test]
    fn a_wide_one_is_made_smaller_by_whole_steps() {
        // Five dots a row, two rows alike and a third one.
        let row = [0, 0, 255, 255, 0];
        let dots = [row, row, [255; 5]].concat();
        let data = file(5, png::ColorType::Grayscale, &dots);
        assert_eq!(drawn(&data, 100), ["##..#", "##..#", "....."]);
        assert_eq!(drawn(&data, 5), ["##..#", "##..#", "....."]);
        // By 2: columns 0-1, 2-3 and 4 alone; the last row alone.
        for width in [4, 3] {
            assert_eq!(drawn(&data, width), ["#.#", "..."]);
        }
        // By 3: of the first nine dots five are light. By 5: one dot of the paper.
        assert_eq!(drawn(&data, 2), [".."]);
        assert_eq!(drawn(&data, 1), ["."]);
    }

    #[test]
    fn what_is_not_an_image_is_named() {
        let good = file(1, png::ColorType::Grayscale, &[0]);
        let text = BASE64_STANDARD.encode("not a picture");
        let cut = BASE64_STANDARD.encode(&BASE64_STANDARD.decode(&good).unwrap()[..40]);
        let wide = file(8_000, png::ColorType::Grayscale, &vec![0; 8_000 * 1_001]);
        let high = file(1, png::ColorType::Grayscale, &vec![0; 4097]);
        for (data, why) in [
            ("?".into(), "not base64"),
            (String::new(), "not a PNG"),
            (text, "not a PNG"),
            (cut, "not a PNG"),
            ("A".repeat(MAX_IMAGE_DATA + 4), "262148 characters"),
            (wide, "8000 x 1001 dots"),
            (high, "4097 dots high"),
        ] {
            let e = picture(&data, 384).unwrap_err();
            assert!(e.starts_with("image.data") && e.contains(why), "{e}");
        }
        assert_eq!(drawn(&good, 384), ["#"]);
    }
}
