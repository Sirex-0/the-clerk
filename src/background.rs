//! An offline color key for plain backgrounds. Only a 4-connected region
//! reachable from an outer edge is removed. This is deliberately not portrait
//! segmentation or a general replacement for an image editor.

use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{BufReader, BufWriter, Write},
    path::Path,
};

use anyhow::{ensure, Context, Result};
use image::{
    codecs::png::{PngDecoder, PngEncoder},
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits,
    RgbaImage,
};
use tempfile::NamedTempFile;

pub const DEFAULT_TOLERANCE: u8 = 28;
const MAX_SIDE: u32 = 8_192;
const MAX_PIXELS: u64 = 24_000_000;
const MAX_INPUT: u64 = 96 * 1024 * 1024;
const EDGE_SAMPLES: usize = 4096;

/// Parse an RGB hex color (e.g. "#F2EFE9" or "f2efe9").
pub fn parse_hex_color(text: &str) -> Result<[u8; 3]> {
    let text = text.trim();
    let text = text.strip_prefix('#').unwrap_or(text);
    ensure!(
        text.len() == 6 && text.bytes().all(|c| c.is_ascii_hexdigit()),
        "Use six hexadecimal RGB digits, for example #F2EFE9"
    );
    let color = u32::from_str_radix(text, 16)?;
    Ok([(color >> 16) as u8, (color >> 8) as u8, color as u8])
}

fn check_dimensions(width: u32, height: u32) -> Result<()> {
    ensure!(
        (1..=MAX_SIDE).contains(&width)
            && (1..=MAX_SIDE).contains(&height)
            && u64::from(width) * u64::from(height) <= MAX_PIXELS,
        "Use an image up to 24 megapixels and 8,192 pixels on either side"
    );
    Ok(())
}

fn read_image(path: &Path) -> Result<RgbaImage> {
    let file = File::open(path).context("Could not open the source image")?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Choose a regular JPEG or PNG image");
    ensure!(metadata.len() <= MAX_INPUT, "The image file exceeds 96 MiB");

    let mut reader = ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    ensure!(
        matches!(reader.format(), Some(ImageFormat::Png | ImageFormat::Jpeg)),
        "Choose a JPEG or PNG image"
    );
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(200 * 1024 * 1024);
    if reader.format() == Some(ImageFormat::Png) {
        let decoder = PngDecoder::with_limits(reader.into_inner(), limits)
            .context("Could not read the PNG header")?;
        ensure!(
            !decoder.is_apng()?,
            "Animated PNGs are not supported. Export a still frame first"
        );
        return decode_rgba(decoder);
    }
    reader.limits(limits);
    decode_rgba(
        reader
            .into_decoder()
            .context("Could not read the JPEG header")?,
    )
}

fn decode_rgba(mut decoder: impl ImageDecoder) -> Result<RgbaImage> {
    let (w, h) = decoder.dimensions();
    check_dimensions(w, h)?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder).context("Could not decode the image")?;
    image.apply_orientation(orientation);
    Ok(image.into_rgba8())
}

/// Remove a solid/plain outer background and write a new 8-bit RGBA PNG.
/// `tolerance` is the maximum per-channel difference (0 = exact color).
/// Blank color samples an opaque border majority; if the border is already
/// mostly transparent, the image is re-saved without further removal.
/// This does not feather edges, preserve metadata, or segment people.
pub fn remove_background(
    input: &Path,
    output: &Path,
    color: Option<[u8; 3]>,
    tolerance: u8,
) -> Result<()> {
    ensure!(
        output
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("png")),
        "Give the output a .png extension so it can store transparency"
    );
    ensure!(input.is_file(), "Choose a JPEG or PNG image");
    ensure!(
        !output.try_exists()?,
        "Output already exists: {}",
        output.display()
    );

    let mut image = read_image(input)?;
    let color = match color {
        Some(color) => Some(color),
        None => sample_edges(&image, tolerance)?,
    };
    if let Some(color) = color {
        ensure!(
            remove_connected(&mut image, color, tolerance)? > 0,
            "No matching background reached an edge. Try another color or a higher tolerance"
        );
    }
    // Do not leak hidden RGB values in fully transparent pixels.
    for pixel in image.pixels_mut().filter(|p| p[3] == 0) {
        pixel.0 = [0; 4];
    }

    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let temp =
        NamedTempFile::new_in(parent).context("Could not create a PNG in the selected folder")?;
    let mut writer = BufWriter::new(temp);
    PngEncoder::new(&mut writer).write_image(
        image.as_raw(),
        image.width(),
        image.height(),
        ExtendedColorType::Rgba8,
    )?;
    writer.flush()?;
    writer
        .into_inner()?
        .persist_noclobber(output)
        .context("Could not save without overwriting an existing file")?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Perimeter {
    width: usize,
    height: usize,
}

impl Perimeter {
    fn len(self) -> usize {
        if self.width == 1 || self.height == 1 {
            self.width * self.height
        } else {
            2 * (self.width + self.height) - 4
        }
    }

    // Unique, clockwise pixel offsets along the four edges.
    fn index(self, i: usize) -> usize {
        let Self {
            width: w,
            height: h,
        } = self;
        if w == 1 || h == 1 || i < w {
            return i;
        }
        let i = i - w;
        if i < h - 1 {
            return (i + 1) * w + w - 1;
        }
        let i = i - (h - 1);
        if i < w - 1 {
            return (h - 1) * w + w - 2 - i;
        }
        (h - 2 - (i - (w - 1))) * w
    }
}

fn close(a: &[u8], b: [u8; 3], tolerance: u8) -> bool {
    a[0].abs_diff(b[0]) <= tolerance
        && a[1].abs_diff(b[1]) <= tolerance
        && a[2].abs_diff(b[2]) <= tolerance
}

fn sample_edges(image: &RgbaImage, tolerance: u8) -> Result<Option<[u8; 3]>> {
    let edge = Perimeter {
        width: image.width() as usize,
        height: image.height() as usize,
    };
    let samples = edge.len().min(EDGE_SAMPLES);
    let mut visible = Vec::with_capacity(samples);
    let mut transparent = 0;
    let mut candidates = BTreeMap::<[u8; 3], usize>::new();
    for n in 0..samples {
        let offset = 4 * edge.index(n * edge.len() / samples);
        let pix = &image.as_raw()[offset..offset + 4];
        if pix[3] == 0 {
            transparent += 1;
        } else if pix[3] >= 224 {
            let color = [pix[0], pix[1], pix[2]];
            visible.push(color);
            *candidates.entry(color).or_default() += 1;
        }
    }
    if transparent * 5 >= samples * 4 {
        return Ok(None);
    }

    // Count color neighborhoods, not just exact matches: JPEG compression
    // can give the same background many slightly different RGB values.
    // Candidates are actual sampled colors, even at zero tolerance.
    let best = candidates
        .into_iter()
        .map(|(color, population)| {
            let support = visible
                .iter()
                .filter(|pixel| close(&pixel[..], color, tolerance))
                .count();
            (support, population, color)
        })
        .max_by_key(|(support, population, _)| (*support, *population));
    if let Some((support, _, color)) = best {
        if support * 5 >= visible.len() * 3 && support * 3 >= samples {
            return Ok(Some(color));
        }
    }
    anyhow::bail!(
        "No clear background color at the edges. Enter a sampled RGB color or adjust tolerance"
    )
}

struct Flood<'a> {
    rgba: &'a mut [u8],
    queue: VecDeque<u32>,
    visited: Vec<u64>,
    color: [u8; 3],
    tolerance: u8,
    removed: u64,
}

impl Flood<'_> {
    fn visit(&mut self, i: usize) -> Result<()> {
        let word = &mut self.visited[i / 64];
        let bit = 1u64 << (i % 64);
        if *word & bit != 0 {
            return Ok(());
        }
        *word |= bit;
        let pixel = &mut self.rgba[i * 4..][..4];
        if pixel[3] == 0 || close(pixel, self.color, self.tolerance) {
            if self.queue.len() == self.queue.capacity() {
                self.queue
                    .try_reserve(1)
                    .context("Not enough memory for this image")?;
            }
            self.queue.push_back(i as u32);
            if pixel[3] != 0 {
                pixel.fill(0);
                self.removed += 1;
            }
        }
        Ok(())
    }
}

fn remove_connected(image: &mut RgbaImage, color: [u8; 3], tolerance: u8) -> Result<u64> {
    let (w, h) = image.dimensions();
    check_dimensions(w, h)?;
    let (width, height) = (w as usize, h as usize);
    let edge = Perimeter { width, height };
    let n = width * height;
    let mut visited = Vec::new();
    let words = n.div_ceil(64);
    visited
        .try_reserve_exact(words)
        .context("Not enough memory for this image")?;
    visited.resize(words, 0);
    let mut flood = Flood {
        rgba: image.as_mut(),
        queue: VecDeque::new(),
        visited,
        color,
        tolerance,
        removed: 0,
    };
    for i in 0..edge.len() {
        flood.visit(edge.index(i))?;
    }
    // Four-way rather than diagonal connectivity: a one-pixel diagonal
    // opening through a thin foreground border is not an outside path.
    while let Some(i) = flood.queue.pop_front() {
        let i = i as usize;
        let x = i % width;
        if x > 0 {
            flood.visit(i - 1)?;
        }
        if x + 1 < width {
            flood.visit(i + 1)?;
        }
        if i >= width {
            flood.visit(i - width)?;
        }
        if i + width < n {
            flood.visit(i + width)?;
        }
    }
    Ok(flood.removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, Rgba};
    use std::{collections::BTreeSet, fs};

    #[test]
    fn leaves_enclosed_matching_colors_and_partial_alpha_intact() {
        let beige = Rgba([246, 240, 230, 255]);
        let navy = Rgba([26, 44, 72, 139]);
        let mut img = RgbaImage::from_pixel(9, 9, beige);
        for y in 2..7 {
            for x in 2..7 {
                img.put_pixel(x, y, navy);
            }
        }
        img.put_pixel(4, 4, beige);
        let original = img.clone();
        assert_eq!(
            sample_edges(&img, DEFAULT_TOLERANCE).unwrap(),
            Some([246, 240, 230])
        );
        assert_eq!(remove_connected(&mut img, [246, 240, 230], 0).unwrap(), 56);
        for (x, y, pixel) in img.enumerate_pixels() {
            if (2..7).contains(&x) && (2..7).contains(&y) {
                assert_eq!(pixel, original.get_pixel(x, y));
            } else {
                assert_eq!(pixel.0, [0; 4]);
            }
        }
    }

    #[test]
    fn breaks_no_diagonal_connection_and_handles_single_row() {
        let white = Rgba([255; 4]);
        let black = Rgba([0, 0, 0, 255]);
        let mut img = RgbaImage::from_pixel(3, 3, black);
        img.put_pixel(0, 0, white);
        img.put_pixel(1, 1, white);
        assert_eq!(remove_connected(&mut img, [255; 3], 0).unwrap(), 1);
        assert_eq!(img.get_pixel(1, 1), &white);
        let mut img = RgbaImage::from_pixel(5, 1, white);
        img.put_pixel(2, 0, black);
        assert_eq!(remove_connected(&mut img, [255; 3], 0).unwrap(), 4);
        assert_eq!(img.get_pixel(2, 0), &black);
    }

    #[test]
    fn automatic_estimation_counts_close_colors_and_rejects_ambiguous_edges() {
        let a = Rgba([239, 242, 249, 255]);
        let b = Rgba([242, 245, 251, 255]);
        let mut img = RgbaImage::from_fn(8, 8, |x, y| if (x + y) % 4 == 0 { a } else { b });
        assert_eq!(sample_edges(&img, 0).unwrap(), Some([242, 245, 251]));
        assert_eq!(sample_edges(&img, 3).unwrap(), Some([242, 245, 251]));
        assert_eq!(remove_connected(&mut img, [242, 245, 251], 3).unwrap(), 64);

        let checkerboard = RgbaImage::from_fn(4, 4, |x, y| {
            if (x + y) % 2 == 0 {
                Rgba([255; 4])
            } else {
                Rgba([0, 0, 0, 255])
            }
        });
        assert!(sample_edges(&checkerboard, DEFAULT_TOLERANCE).is_err());
    }

    #[test]
    fn already_transparent_edges_and_transparent_paths_are_safe() {
        let empty = Rgba([123, 154, 181, 0]);
        let beige = Rgba([240, 225, 200, 255]);
        let navy = Rgba([12, 18, 44, 110]);
        let mut img = RgbaImage::from_fn(7, 7, |x, y| {
            if x == 0 || y == 0 || x == 6 || y == 6 {
                empty
            } else if x == 3 && y == 3 {
                navy
            } else {
                beige
            }
        });
        assert_eq!(sample_edges(&img, DEFAULT_TOLERANCE).unwrap(), None);
        assert_eq!(remove_connected(&mut img, [240, 225, 200], 0).unwrap(), 24);
        assert_eq!(img.get_pixel(3, 3), &navy);
        assert_eq!(img.get_pixel(0, 0)[3], 0);
    }

    #[test]
    fn validates_color_and_memory_bounds_before_decoding() {
        assert_eq!(parse_hex_color(" #2c99FA ").unwrap(), [44, 153, 250]);
        for bad in ["", "#fef", "*FF00AA", "fffffff", "#12é33", "#f ef00"] {
            assert!(parse_hex_color(bad).is_err(), "{bad}");
        }
        assert!(check_dimensions(6_000, 4_000).is_ok());
        assert!(check_dimensions(8_192, 8_192).is_err());
        assert!(check_dimensions(0, 22).is_err());
        assert!(check_dimensions(8_193, 1).is_err());
        assert!(check_dimensions(u32::MAX, u32::MAX).is_err());

        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("oversized.jpg");
        File::create(&input)
            .unwrap()
            .set_len(MAX_INPUT + 1)
            .unwrap();
        let output = tmp.path().join("result.png");
        let error = remove_background(&input, &output, None, 10).unwrap_err();
        assert!(error.to_string().contains("96 MiB"));
        assert!(!output.exists());
    }

    #[test]
    fn traverses_each_edge_pixel_once() {
        for (width, height) in [(1, 1), (1, 5), (8, 1), (5, 2), (8, 5)] {
            let border = Perimeter { width, height };
            let indices: BTreeSet<_> = (0..border.len()).map(|n| border.index(n)).collect();
            let expected: BTreeSet<_> = (0..width * height)
                .filter(|i| {
                    let (x, y) = (i % width, i / width);
                    x == 0 || y == 0 || x + 1 == width || y + 1 == height
                })
                .collect();
            assert_eq!(indices, expected);
            assert_eq!(indices.len(), border.len());
        }
    }

    #[test]
    fn converts_real_png_and_jpeg_without_clobbering() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("start.png");
        let output = tmp.path().join("result.PNG");
        let subject = Rgba([238, 30, 144, 131]);
        let mut img = RgbaImage::from_pixel(7, 7, Rgba([230, 220, 231, 255]));
        img.put_pixel(3, 3, subject);
        img.put_pixel(0, 0, Rgba([100, 110, 120, 0]));
        img.save(&input).unwrap();
        assert!(remove_background(&input, &output, Some([0; 3]), 0).is_err());
        assert!(!output.exists());
        let jpg_output = tmp.path().join("wrong-format.jpg");
        assert!(remove_background(&input, &jpg_output, None, 0).is_err());
        assert!(!jpg_output.exists());
        remove_background(&input, &output, None, 0).unwrap();
        let rgba = image::open(&output).unwrap().into_rgba8();
        assert_eq!(rgba.get_pixel(3, 3), &subject);
        assert_eq!(rgba.get_pixel(0, 0).0, [0; 4]);
        assert_eq!(rgba.get_pixel(6, 6).0, [0; 4]);

        fs::write(&output, "must keep").unwrap();
        assert!(remove_background(&input, &output, None, 0).is_err());
        assert_eq!(fs::read(&output).unwrap(), b"must keep");

        let jpeg = tmp.path().join("picture.jpg");
        let png = tmp.path().join("picture.png");
        RgbImage::from_fn(50, 50, |x, y| {
            if (12..37).contains(&x) && (12..37).contains(&y) {
                Rgb([0, 30, 80])
            } else {
                Rgb([240, 240, 220])
            }
        })
        .save(&jpeg)
        .unwrap();
        remove_background(&jpeg, &png, None, DEFAULT_TOLERANCE).unwrap();
        let rgba = image::open(&png).unwrap().into_rgba8();
        assert_eq!(rgba.get_pixel(0, 0)[3], 0);
        assert_eq!(rgba.get_pixel(26, 26)[3], 255);
    }
    #[test]
    fn does_not_silently_flatten_an_animated_png() {
        // Two generated 2 × 2 frames, green then red.
        const APNG: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x72, 0xb6, 0x0d, 0x24, 0x00, 0x00, 0x00, 0x08, 0x61, 0x63, 0x54, 0x4c, 0x00,
            0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0xf3, 0x8d, 0x93, 0x70, 0x00, 0x00, 0x00,
            0x1a, 0x66, 0x63, 0x54, 0x4c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
            0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x14, 0x00, 0x00, 0xfe, 0xec, 0x52, 0x7a, 0x00, 0x00, 0x00, 0x14, 0x49, 0x44, 0x41,
            0x54, 0x78, 0x9c, 0x63, 0x64, 0xf8, 0xcf, 0xf0, 0x9f, 0x81, 0x81, 0x81, 0x81, 0x89,
            0x01, 0x0a, 0x00, 0x1e, 0x18, 0x02, 0x02, 0xef, 0xd0, 0x8d, 0xe6, 0x00, 0x00, 0x00,
            0x1a, 0x66, 0x63, 0x54, 0x4c, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00,
            0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x14, 0x00, 0x00, 0x65, 0x9f, 0xb8, 0xae, 0x00, 0x00, 0x00, 0x18, 0x66, 0x64, 0x41,
            0x54, 0x00, 0x00, 0x00, 0x02, 0x78, 0x9c, 0x63, 0xfc, 0xcf, 0xc0, 0xf0, 0x9f, 0x81,
            0x81, 0x81, 0x81, 0x89, 0x01, 0x0a, 0x00, 0x1f, 0x17, 0x02, 0x02, 0x92, 0x2e, 0x3e,
            0xa8, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("animated.png");
        let dest = tmp.path().join("unchanged.png");
        fs::write(&source, APNG).unwrap();
        let error = remove_background(&source, &dest, None, DEFAULT_TOLERANCE).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Animated PNGs are not supported"),
            "{error}"
        );
        assert!(!dest.exists());
    }
}
