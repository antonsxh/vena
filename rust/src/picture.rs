//! Pictures for terminals: as pixels, as PNG for the Kitty protocol, and as Sixel.

use base64::Engine;
use image::imageops::FilterType;
use image::{DynamicImage, RgbImage, RgbaImage};
use serde_json::{Value, json};

use crate::error::OpError;

/// Decodes an untrusted picture. A small file can claim to be a huge one.
pub fn decode(data: &[u8]) -> Result<DynamicImage, OpError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_000);
    limits.max_image_height = Some(16_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().map_err(|e| OpError::invalid(format!("the image cannot be shown: {e}")))
}

/// The picture within `width` by `height` pixels, in the format asked for. With the size of a
/// `cell`, a PNG fills whole cells: transparent where the picture does not reach, so that a terminal
/// that stretches it over those cells has nothing to stretch.
pub fn render(
    data: &[u8],
    width: u32,
    height: u32,
    format: &str,
    cell: Option<(u32, u32)>,
) -> Result<Value, OpError> {
    let picture = decode(data)?;
    if let (Some(cell), "png") = (cell, format) {
        return filling(picture, width, height, cell);
    }
    let mut small = picture.thumbnail(width, height);
    // Small pictures keep their size: enlarging them is the terminal's business.
    if small.width() > picture.width() {
        small = picture;
    }
    let small = small.to_rgb8();
    let content = match format {
        "png" => png(&DynamicImage::ImageRgb8(small.clone()))?,
        "sixel" => sixel(&small),
        _ => small.as_raw().iter().map(|b| format!("{b:02x}")).collect(),
    };
    Ok(
        json!({ "width": small.width(), "height": small.height(), "format": format, "pixels": content }),
    )
}

fn png(picture: &DynamicImage) -> Result<String, OpError> {
    let mut png = std::io::Cursor::new(Vec::new());
    picture
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| OpError::new("internal", e.to_string()))?;
    Ok(base64::engine::general_purpose::STANDARD.encode(png.into_inner()))
}

/// The picture at the top left of as many whole cells as it needs. What it leaves see-through stays
/// so, as in the stickers that are no rectangle. These are looked at pixel by pixel, so they are
/// made smaller with more care than a thumbnail takes, which leaves small writing ragged.
fn filling(
    picture: DynamicImage,
    width: u32,
    height: u32,
    (w, h): (u32, u32),
) -> Result<Value, OpError> {
    let picture = if picture.width() > width || picture.height() > height {
        picture.resize(width, height, FilterType::Lanczos3)
    } else {
        picture
    };
    let (width, height) =
        (picture.width().next_multiple_of(w), picture.height().next_multiple_of(h));
    let mut cells = RgbaImage::new(width, height);
    image::imageops::replace(&mut cells, &picture.to_rgba8(), 0, 0);
    let content = png(&DynamicImage::ImageRgba8(cells))?;
    Ok(json!({
        "width": width, "height": height, "format": "png", "pixels": content,
        "cell_width": w, "cell_height": h,
    }))
}

/// Sixel: bands of six rows, each painted once per colour.
fn sixel(picture: &RgbImage) -> String {
    use std::fmt::Write;
    let (width, height) = (picture.width() as usize, picture.height() as usize);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for pixel in picture.pixels() {
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    let palette = color_quant::NeuQuant::new(10, 256, &rgba);
    let index: Vec<u8> =
        rgba.as_chunks::<4>().0.iter().map(|p| palette.index_of(p) as u8).collect();
    let mut out = format!("\x1bP0;1q\"1;1;{width};{height}");
    for (at, color) in palette.color_map_rgb().as_chunks::<3>().0.iter().enumerate() {
        let part = |v: u8| u32::from(v) * 100 / 255;
        let _ = write!(out, "#{at};2;{};{};{}", part(color[0]), part(color[1]), part(color[2]));
    }
    for band in index.chunks(width * 6) {
        let mut used = [false; 256];
        band.iter().for_each(|c| used[*c as usize] = true);
        for color in (0..256).filter(|c| used[*c]) {
            let _ = write!(out, "#{color}");
            let bits = |x: usize| {
                (0..6).fold(0u8, |bits, row| {
                    let hit = band.get(row * width + x).is_some_and(|c| *c as usize == color);
                    bits | (u8::from(hit) << row)
                })
            };
            let mut x = 0;
            while x < width {
                let now = bits(x);
                let run = (x..width).take_while(|x| bits(*x) == now).count();
                let sign = char::from(63 + now);
                if run > 3 {
                    let _ = write!(out, "!{run}{sign}");
                } else {
                    out.extend(std::iter::repeat_n(sign, run));
                }
                x += run;
            }
            out.push('$');
        }
        out.push('-');
    }
    out.push_str("\x1b\\");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut png = std::io::Cursor::new(Vec::new());
        let picture = RgbImage::from_pixel(width, height, image::Rgb([255, 0, 0]));
        picture.write_to(&mut png, image::ImageFormat::Png).unwrap();
        png.into_inner()
    }

    #[test]
    fn pictures_shrink_and_bombs_are_refused() {
        let small = render(&png(200, 100), 20, 20, "rgb", None).unwrap();
        assert_eq!((&small["width"], &small["height"]), (&json!(20), &json!(10)));
        assert!(small["pixels"].as_str().unwrap().starts_with("ff0000ff0000"));
        // The header alone claims 100000 by 100000 pixels.
        let mut bomb = png(200, 100);
        bomb[16..24].copy_from_slice(&[0, 1, 0x86, 0xa0, 0, 1, 0x86, 0xa0]);
        assert!(render(&bomb, 20, 20, "rgb", None).is_err());
        assert!(render(b"no image", 20, 20, "rgb", None).is_err());
    }

    #[test]
    fn small_pictures_are_not_enlarged() {
        assert_eq!(render(&png(4, 4), 200, 200, "png", None).unwrap()["width"], 4);
    }

    #[test]
    fn a_png_for_cells_fills_them_and_keeps_what_is_see_through() {
        // 200 by 100 pixels fit in 48 by 24, which takes 7 by 2 cells of 7 by 14.
        let out = render(&png(200, 100), 48, 56, "png", Some((7, 14))).unwrap();
        assert_eq!((&out["width"], &out["height"]), (&json!(49), &json!(28)));
        assert_eq!((&out["cell_width"], &out["cell_height"]), (&json!(7), &json!(14)));
        let data = base64::engine::general_purpose::STANDARD;
        let cells = decode(&data.decode(out["pixels"].as_str().unwrap()).unwrap()).unwrap();
        let cells = cells.to_rgba8();
        assert_eq!(cells.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(cells.get_pixel(48, 27).0[3], 0);
    }

    #[test]
    fn sixel_covers_every_row_and_stays_printable() {
        let out = render(&png(10, 13), 100, 100, "sixel", None).unwrap();
        let out = out["pixels"].as_str().unwrap();
        assert!(out.starts_with("\x1bP0;1q\"1;1;10;13#0;2;") && out.ends_with("\x1b\\"));
        // 13 rows are three bands; the last holds one row, which is the lowest bit.
        assert_eq!(out.matches('-').count(), 3);
        assert!(out.contains("!10~") && out.contains("!10@"));
        let inner = &out[2..out.len() - 2];
        assert!(inner.bytes().all(|b| (0x20..0x7f).contains(&b)));
    }
}
