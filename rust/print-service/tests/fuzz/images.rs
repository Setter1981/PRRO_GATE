//! Images of a job: made as a trading program would, and what the contract says is printed of them.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Cursor;

use base64::prelude::{Engine, BASE64_STANDARD};
use png::ColorType::{Grayscale, GrayscaleAlpha, Rgb, Rgba};
use proptest::prelude::*;
use proptest::sample::select;

use crate::paper::Dots;

/// A PNG in base64, small or wider than a paper; its dots are black, white and anything between, in
/// spots of 4 by 4.
pub fn image() -> impl Strategy<Value = String> {
    let size = prop_oneof![
        2 => (1..=40u32, 1..=60u32),
        2 => (200..=900u32, 1..=24u32),
    ];
    let color = select(&[Grayscale, GrayscaleAlpha, Rgb, Rgba][..]);
    (size, color, any::<u64>()).prop_map(|((width, height), color, seed)| {
        let sample = |x: u32, y: u32, i: usize| {
            let mut spot = DefaultHasher::new();
            (seed, x / 4, y / 4, i).hash(&mut spot);
            match spot.finish().to_le_bytes() {
                [0..=99, ..] => 0,
                [100..=199, ..] => 255,
                [_, any, ..] => any,
            }
        };
        let samples = color.samples();
        let mut dots = Vec::new();
        for y in 0..height {
            for x in 0..width {
                dots.extend((0..samples).map(|i| sample(x, y, i)));
            }
        }
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, width, height);
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&dots).unwrap();
        writer.finish().unwrap();
        BASE64_STANDARD.encode(file)
    })
}

/// The width of an image of [`image`] in its own dots, and its dots on paper, at most `most` across:
/// each stands for a square of them, and is black when they are darker than half on the average.
pub fn on_paper(data: &str, most: usize) -> (usize, Dots) {
    let file = BASE64_STANDARD.decode(data).unwrap();
    let mut reader = png::Decoder::new(Cursor::new(file)).read_info().unwrap();
    let mut samples = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut samples).unwrap();
    let (width, height) = (frame.width as usize, frame.height as usize);
    let light: Vec<u64> = samples
        .chunks(frame.color_type.samples())
        .map(|dot| {
            let dot: Vec<u64> = dot.iter().map(|sample| u64::from(*sample)).collect();
            match dot[..] {
                [grey] => over_white(grey, 255),
                [grey, seen] => over_white(grey, seen),
                [r, g, b] => over_white(grey(r, g, b), 255),
                [r, g, b, seen] => over_white(grey(r, g, b), seen),
                _ => panic!("{dot:?}"),
            }
        })
        .collect();
    let mut step = 1;
    while width.div_ceil(step) > most {
        step += 1;
    }
    let dot = |x: usize, y: usize| {
        let mut square = Vec::new();
        for y in y * step..height.min((y + 1) * step) {
            for x in x * step..width.min((x + 1) * step) {
                square.push(light[y * width + x]);
            }
        }
        square.iter().sum::<u64>() < 128 * square.len() as u64
    };
    let row = |y| (0..width.div_ceil(step)).map(|x| dot(x, y)).collect();
    (width, (0..height.div_ceil(step)).map(row).collect())
}

/// How light an eye sees a colour.
fn grey(r: u64, g: u64, b: u64) -> u64 {
    (299 * r + 587 * g + 114 * b) / 1000
}

/// A dot that is seen by `seen` of 255 on white paper.
fn over_white(grey: u64, seen: u64) -> u64 {
    (grey * seen + 255 * (255 - seen)) / 255
}
