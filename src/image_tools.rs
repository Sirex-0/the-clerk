//! Local still-image tools. Re-encoding applies EXIF orientation and does not
//! copy metadata. JPEG has no alpha channel, so it is matted on white.
use std::{
    borrow::Cow,
    fs::File,
    io::{self, BufWriter, Cursor, Read, Write},
    path::Path,
};

use anyhow::{bail, ensure, Context, Result};
use image::{
    codecs::{
        bmp::{BmpDecoder, BmpEncoder},
        jpeg::{JpegDecoder, JpegEncoder},
        png::{CompressionType, FilterType as PngFilter, PngDecoder, PngEncoder},
        webp::{WebPDecoder, WebPEncoder},
    },
    imageops::{self, FilterType},
    ColorType, DynamicImage, GenericImageView, ImageDecoder, ImageFormat, Limits, Rgb, RgbImage,
};
use tempfile::NamedTempFile;

const MAX_EDGE: u32 = 16_383;
const MAX_PIXELS: u64 = 40_000_000;
const MAX_INPUT: u64 = 128 * 1024 * 1024;
const JPEG_QUALITY: u8 = 95;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Jpeg,
    Png,
    Webp,
    Bmp,
}

impl Format {
    pub fn from_name(name: &str) -> Result<Self> {
        match name
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" => Ok(Self::Jpeg),
            "png" => Ok(Self::Png),
            "webp" => Ok(Self::Webp),
            "bmp" => Ok(Self::Bmp),
            _ => bail!("Choose JPG, PNG, WebP or BMP"),
        }
    }

    fn detected(bytes: &[u8]) -> Result<Self> {
        match image::guess_format(bytes).ok() {
            Some(ImageFormat::Jpeg) => Ok(Self::Jpeg),
            Some(ImageFormat::Png) => Ok(Self::Png),
            Some(ImageFormat::WebP) => Ok(Self::Webp),
            Some(ImageFormat::Bmp) => Ok(Self::Bmp),
            _ => bail!("Expected a JPG, PNG, WebP or BMP image"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeMode {
    Fit,
    Stretch,
}

/// Upload-friendly presets using decimal KB, with strict upper bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Photo50,
    Image20,
}

impl Preset {
    pub fn from_name(name: &str) -> Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "photo50" | "photo-50" => Ok(Self::Photo50),
            "image20" | "image-20" => Ok(Self::Image20),
            _ => bail!("Choose photo50 or image20"),
        }
    }

    pub const fn format(self) -> Format {
        match self {
            Self::Photo50 => Format::Jpeg,
            Self::Image20 => Format::Webp,
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Photo50 => "jpg",
            Self::Image20 => "webp",
        }
    }

    pub const fn max_bytes(self) -> u64 {
        match self {
            Self::Photo50 => 49_999,
            Self::Image20 => 19_999,
        }
    }
}

fn destination(path: &Path) -> Result<Format> {
    ensure!(
        !path.try_exists()?,
        "Output already exists: {}",
        path.display()
    );
    Format::from_name(
        path.extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default(),
    )
    .context("The output file name must end in .jpg, .jpeg, .png, .webp or .bmp")
}

fn image_size(w: u32, h: u32) -> Result<()> {
    ensure!(
        (1..=MAX_EDGE).contains(&w)
            && (1..=MAX_EDGE).contains(&h)
            && u64::from(w) * u64::from(h) <= MAX_PIXELS,
        "Image dimensions must be 1 to {MAX_EDGE} pixels per side and at most 40 megapixels"
    );
    Ok(())
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    limits.max_alloc = Some(384 * 1024 * 1024);
    limits
}

fn read_input(path: &Path) -> Result<Vec<u8>> {
    ensure!(path.is_file(), "Choose a local image file");
    let mut file = File::open(path).with_context(|| format!("Cannot open {}", path.display()))?;
    ensure!(
        file.metadata()?.len() <= MAX_INPUT,
        "Image file exceeds 128 MiB"
    );
    let mut bytes = Vec::new();
    (&mut file).take(MAX_INPUT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_INPUT,
        "Image file exceeds 128 MiB"
    );
    Ok(bytes)
}

fn decode_image(bytes: &[u8], format: Format) -> Result<DynamicImage> {
    let cursor = Cursor::new(bytes);
    match format {
        Format::Jpeg => {
            check_jpeg(bytes)?;
            decode(JpegDecoder::new(cursor)?)
        }
        Format::Png => {
            let decoder = PngDecoder::with_limits(cursor, limits())?;
            ensure!(!decoder.is_apng()?, "Animated PNGs are not supported");
            decode(decoder)
        }
        Format::Webp => {
            let decoder = WebPDecoder::new(cursor)?;
            ensure!(
                !decoder.has_animation(),
                "Animated WebP images are not supported"
            );
            decode(decoder)
        }
        Format::Bmp => decode(BmpDecoder::new(cursor)?),
    }
}

fn decode(mut decoder: impl ImageDecoder) -> Result<DynamicImage> {
    let (w, h) = decoder.dimensions();
    image_size(w, h)?;
    let limits = limits();
    ensure!(
        decoder.total_bytes() <= limits.max_alloc.unwrap_or(0),
        "Decoded image exceeds the memory limit"
    );
    decoder.set_limits(limits)?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

// Reject multi-picture JPEGs and a truncated first scan. The decoder on its
// own may accept and fill missing image data. Skip length-tagged segments so
// embedded thumbnails cannot be mistaken for the end of the main JPEG.
fn check_jpeg(bytes: &[u8]) -> Result<()> {
    let mut rest = bytes
        .strip_prefix(&[0xff, 0xd8])
        .context("Invalid JPEG header")?;
    loop {
        ensure!(rest.first() == Some(&0xff), "Invalid JPEG marker");
        while rest.first() == Some(&0xff) {
            rest = &rest[1..];
        }
        let (&kind, body) = rest.split_first().context("Incomplete JPEG marker")?;
        ensure!(body.len() >= 2, "Incomplete JPEG segment");
        let len = u16::from_be_bytes([body[0], body[1]]) as usize;
        let data = body.get(2..len).context("Invalid JPEG segment length")?;
        if kind == 0xe2 {
            ensure!(
                !data.starts_with(b"MPF\0"),
                "Multi-picture JPEGs are not supported"
            );
        }
        rest = &body[len..];
        if kind == 0xda {
            ensure!(
                rest.ends_with(&[0xff, 0xd9]) || rest.windows(2).any(|b| b == [0xff, 0xd9]),
                "Incomplete JPEG raster"
            );
            return Ok(());
        }
    }
}

// Fit without integer overflow or an accidental zero-pixel dimension.
fn fit((w, h): (u32, u32), (outer_w, outer_h): (u32, u32)) -> (u32, u32) {
    let w = u64::from(w);
    let h = u64::from(h);
    let bw = u64::from(outer_w);
    let bh = u64::from(outer_h);
    if bw * h <= bh * w {
        (outer_w, ((h * bw + w / 2) / w).max(1) as u32)
    } else {
        (((w * bh + h / 2) / h).max(1) as u32, outer_h)
    }
}

fn resample(image: &DynamicImage, w: u32, h: u32) -> DynamicImage {
    if (w, h) == image.dimensions() {
        return image.clone();
    }
    let filter = FilterType::Lanczos3;
    // image uses a width × target_height floating-point scratch buffer.
    // Stretching a panorama into a tall strip must not inflate that buffer.
    let swap = u64::from(image.width()) * u64::from(h) > MAX_PIXELS;
    if !image.color().has_alpha() {
        if swap {
            return image.rotate90().resize_exact(h, w, filter).rotate270();
        }
        return image.resize_exact(w, h, filter);
    }
    // Filter premultiplied colors, then undo the premultiplication. Otherwise
    // hidden RGB in transparent pixels leaks into visible scale-down edges.
    let mut source = image.to_rgba16();
    for p in source.pixels_mut() {
        let a = u32::from(p.0[3]);
        for c in &mut p.0[..3] {
            *c = ((u32::from(*c) * a + 32_767) / 65_535) as u16;
        }
    }
    let mut sampled = if swap {
        imageops::rotate270(&imageops::resize(
            &imageops::rotate90(&source),
            h,
            w,
            filter,
        ))
    } else {
        imageops::resize(&source, w, h, filter)
    };
    for p in sampled.pixels_mut() {
        let a = u32::from(p.0[3]);
        for c in &mut p.0[..3] {
            *c = (u32::from(*c) * 65_535 + a / 2)
                .checked_div(a)
                .unwrap_or(0)
                .min(65_535) as u16;
        }
    }
    let alpha = DynamicImage::ImageRgba16(sampled);
    match image.color() {
        ColorType::La8 => DynamicImage::ImageLumaA8(alpha.into_luma_alpha8()),
        ColorType::La16 => DynamicImage::ImageLumaA16(alpha.into_luma_alpha16()),
        ColorType::Rgba8 => DynamicImage::ImageRgba8(alpha.into_rgba8()),
        _ => alpha,
    }
}

fn jpeg_ready(image: DynamicImage) -> DynamicImage {
    if image.color().has_alpha() {
        let rgba = image.into_rgba8();
        let rgb = RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            let a = u32::from(a);
            let blend = |c: u8| ((u32::from(c) * a + 255 * (255 - a) + 127) / 255) as u8;
            Rgb([blend(r), blend(g), blend(b)])
        });
        DynamicImage::ImageRgb8(rgb)
    } else if image.color().has_color() {
        DynamicImage::ImageRgb8(image.into_rgb8())
    } else {
        DynamicImage::ImageLuma8(image.into_luma8())
    }
}

fn encode(
    image: &DynamicImage,
    format: Format,
    quality: u8,
    mut writer: impl Write,
) -> image::ImageResult<()> {
    match format {
        Format::Jpeg => image.write_with_encoder(JpegEncoder::new_with_quality(writer, quality)),
        Format::Png => image.write_with_encoder(PngEncoder::new_with_quality(
            writer,
            CompressionType::Best,
            PngFilter::Adaptive,
        )),
        Format::Webp => image.write_with_encoder(WebPEncoder::new_lossless(writer)),
        Format::Bmp => image.write_with_encoder(BmpEncoder::new(&mut writer)),
    }
}

fn publish(
    path: &Path,
    max: Option<u64>,
    write: impl FnOnce(&mut BufWriter<&mut File>) -> Result<()>,
) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut staged = NamedTempFile::new_in(dir)
        .with_context(|| format!("Cannot create output in {}", dir.display()))?;
    {
        let mut writer = BufWriter::new(staged.as_file_mut());
        write(&mut writer)?;
        writer.flush()?;
    }
    let size = staged.as_file().metadata()?.len();
    ensure!(size > 0, "Image encoder produced no output");
    if let Some(max) = max {
        ensure!(size <= max, "Encoded image exceeded {max} bytes");
    }
    staged.as_file().sync_all()?;
    staged.persist_noclobber(path).with_context(|| {
        format!(
            "Cannot create {} without overwriting a file",
            path.display()
        )
    })?;
    Ok(())
}

/// Resize inside the requested bounds, or stretch to the exact dimensions.
/// Format is determined by the output suffix.
pub fn resize(
    input: &Path,
    output: &Path,
    width: u32,
    height: u32,
    mode: ResizeMode,
) -> Result<()> {
    let format = destination(output)?;
    ensure!(
        (1..=MAX_EDGE).contains(&width) && (1..=MAX_EDGE).contains(&height),
        "Width and height must be 1 to {MAX_EDGE} pixels"
    );
    let bytes = read_input(input)?;
    let decoded = decode_image(&bytes, Format::detected(&bytes)?)?;
    drop(bytes);
    let (w, h) = match mode {
        ResizeMode::Fit => fit(decoded.dimensions(), (width, height)),
        ResizeMode::Stretch => (width, height),
    };
    image_size(w, h)?;
    let image = if format == Format::Jpeg {
        jpeg_ready(decoded)
    } else {
        decoded
    };
    let resized = if (w, h) == image.dimensions() {
        image
    } else {
        resample(&image, w, h)
    };
    publish(output, None, |writer| {
        Ok(encode(&resized, format, JPEG_QUALITY, writer)?)
    })
}

/// Convert a still image to the named output format, at its oriented dimensions.
pub fn convert(input: &Path, output: &Path, format: Format) -> Result<()> {
    ensure!(
        destination(output)? == format,
        "Output file extension must match the selected image format"
    );
    let bytes = read_input(input)?;
    let image = decode_image(&bytes, Format::detected(&bytes)?)?;
    drop(bytes);
    let image = if format == Format::Jpeg {
        jpeg_ready(image)
    } else {
        image
    };
    publish(output, None, |writer| {
        Ok(encode(&image, format, JPEG_QUALITY, writer)?)
    })
}

struct SizeLimited {
    bytes: Vec<u8>,
    cap: u64,
    over: bool,
}

impl Write for SizeLimited {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.cap.saturating_sub(self.bytes.len() as u64) {
            self.over = true;
            return Err(io::Error::other("image byte cap exceeded"));
        }
        self.bytes
            .try_reserve(buf.len())
            .map_err(io::Error::other)?;
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn attempt(image: &DynamicImage, format: Format, quality: u8, cap: u64) -> Result<Option<Vec<u8>>> {
    let mut out = SizeLimited {
        bytes: Vec::new(),
        cap,
        over: false,
    };
    let result = encode(image, format, quality, &mut out);
    if out.over {
        return Ok(None);
    }
    result?;
    Ok(Some(out.bytes))
}

fn encode_under_cap(
    image: &DynamicImage,
    format: Format,
    cap: u64,
    min_quality: u8,
) -> Result<Option<Vec<u8>>> {
    let highest = attempt(image, format, JPEG_QUALITY, cap)?;
    if highest.is_some() || format != Format::Jpeg {
        return Ok(highest);
    }
    let Some(mut best) = attempt(image, format, min_quality, cap)? else {
        return Ok(None);
    };
    // Encoded length is generally increasing in quality, not mathematically
    // monotone. The actual bytes are checked at every trial and when published.
    let (mut low, mut high) = (min_quality + 1, JPEG_QUALITY - 1);
    while low <= high {
        let quality = (low + high) / 2;
        if let Some(bytes) = attempt(image, format, quality, cap)? {
            best = bytes;
            low = quality + 1;
        } else {
            high = quality - 1;
        }
    }
    Ok(Some(best))
}

/// Save a file at or below the exact byte cap, or save no output at all.
/// If the format is unchanged and the input already fits, copy it byte-for-byte.
/// If allowed, try successively smaller, aspect-preserving dimensions.
pub fn compress(input: &Path, output: &Path, max_bytes: u64, allow_resize: bool) -> Result<()> {
    let format = destination(output)?;
    compress_as(input, output, format, max_bytes, allow_resize, 1)
}

/// Produce a JPEG strictly under 50 KB, or a lossless-WebP image strictly
/// under 20 KB. If necessary, downsample while preserving aspect ratio;
/// never upscale. An already compliant image is copied byte-for-byte.
pub fn compress_preset(input: &Path, output: &Path, preset: Preset) -> Result<()> {
    let format = destination(output)?;
    ensure!(
        format == preset.format(),
        "Choose a .{} output for this preset",
        preset.extension()
    );
    // Prefer a smaller usable photo over full-size image with severe
    // compression artifacts. Explicit custom compression can still go to 1.
    let min_quality = if preset == Preset::Photo50 { 55 } else { 1 };
    compress_as(input, output, format, preset.max_bytes(), true, min_quality)
}

fn compress_as(
    input: &Path,
    output: &Path,
    format: Format,
    max_bytes: u64,
    allow_resize: bool,
    min_quality: u8,
) -> Result<()> {
    ensure!(
        max_bytes > 0,
        "The file size limit must be greater than zero"
    );
    let source = read_input(input)?;
    let source_format = Format::detected(&source)?;
    let image = decode_image(&source, source_format)?;
    if source_format == format && source.len() as u64 <= max_bytes {
        drop(image);
        return publish(output, Some(max_bytes), |writer| {
            Ok(writer.write_all(&source)?)
        });
    }
    drop(source);
    let image = if format == Format::Jpeg {
        jpeg_ready(image)
    } else {
        image
    };
    let (w, h) = image.dimensions();
    let mut longest = w.max(h);
    loop {
        let sample = if longest == w.max(h) {
            Cow::Borrowed(&image)
        } else {
            let (w, h) = fit((w, h), (longest, longest));
            Cow::Owned(resample(&image, w, h))
        };
        if let Some(bytes) = encode_under_cap(&sample, format, max_bytes, min_quality)? {
            return publish(output, Some(max_bytes), |writer| {
                Ok(writer.write_all(&bytes)?)
            });
        }
        if !allow_resize {
            bail!("Cannot fit under {max_bytes} bytes at the original dimensions. Allow resizing or choose another format");
        }
        if longest == 1 {
            bail!("Cannot fit this format under {max_bytes} bytes, even at 1 × 1 pixel");
        }
        longest = (longest * 3 / 4).max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
    use std::fs;

    fn sample(path: &Path) -> Result<()> {
        let picture = DynamicImage::ImageRgba8(RgbaImage::from_fn(80, 48, |x, y| {
            if x < 40 {
                Rgba([255, 0, 200, 0])
            } else {
                Rgba([20, 180, 35 + y as u8, 255])
            }
        }));
        picture.save(path)?;
        Ok(())
    }

    #[test]
    fn fit_and_stretch_apply_exif_and_validate_dimensions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("rotated.JPEG");
        let mut bytes = Vec::new();
        let mut jpeg = JpegEncoder::new(&mut bytes);
        jpeg.set_exif_metadata(
            b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec(),
        )?;
        jpeg.encode(&[121; 96 * 36], 96, 36, ExtendedColorType::L8)?;
        fs::write(&src, &bytes)?;
        let fit = dir.path().join("Fit.PNG");
        resize(&src, &fit, 60, 60, ResizeMode::Fit)?;
        assert_eq!(image::image_dimensions(&fit)?, (23, 60));
        let stretched = dir.path().join("stretched.png");
        resize(&src, &stretched, 71, 40, ResizeMode::Stretch)?;
        assert_eq!(image::image_dimensions(&stretched)?, (71, 40));
        let invalid = dir.path().join("invalid.png");
        for (w, h) in [(0, 10), (MAX_EDGE + 1, 1), (8000, 8000)] {
            assert!(resize(&src, &invalid, w, h, ResizeMode::Stretch).is_err());
            assert!(!invalid.exists());
        }
        assert!(resize(&src, &fit, 40, 40, ResizeMode::Fit).is_err());
        assert_eq!(image::image_dimensions(&fit)?, (23, 60));
        assert_eq!(fs::read(&src)?, bytes);
        Ok(())
    }

    #[test]
    fn alpha_aware_resize_and_four_file_formats() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("alpha.png");
        sample(&src)?;
        for (name, format) in [
            ("alpha-lossless.png", Format::Png),
            ("alpha-lossless.webp", Format::Webp),
            ("alpha-lossless.bmp", Format::Bmp),
            ("white-matte.jpg", Format::Jpeg),
        ] {
            let file = dir.path().join(name);
            convert(&src, &file, format)?;
            let bytes = fs::read(&file)?;
            assert_eq!(Format::detected(&bytes)?, format);
            let decoded = decode_image(&bytes, format)?.into_rgba8();
            assert_eq!(decoded.dimensions(), (80, 48));
            if format == Format::Jpeg {
                assert_eq!(decoded.get_pixel(5, 5).0, [255; 4]);
                assert!(decoded.get_pixel(65, 25).0[1] > 160);
            } else {
                assert_eq!(*decoded.get_pixel(5, 5), Rgba([255, 0, 200, 0]));
                assert_eq!(*decoded.get_pixel(65, 25), Rgba([20, 180, 60, 255]));
            }
        }
        let scaled = dir.path().join("scaled.png");
        resize(&src, &scaled, 1, 1, ResizeMode::Fit)?;
        let pixel = image::open(&scaled)?.into_rgba8().get_pixel(0, 0).0;
        assert!(
            pixel[0] < 25 && pixel[1] > 170 && (120..=135).contains(&pixel[3]),
            "{pixel:?}"
        );

        let wrong = dir.path().join("wrong.bmp");
        assert!(convert(&src, &wrong, Format::Png).is_err());
        assert!(!wrong.exists());
        Ok(())
    }

    #[test]
    fn never_exceeds_the_ceiling_and_can_reduce_resolution() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("noise.png");
        let mut rand = 10u32;
        let mut random_byte = || {
            rand = rand.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (rand >> 24) as u8
        };
        let picture = DynamicImage::ImageRgb8(RgbImage::from_fn(320, 180, |_, _| {
            Rgb([random_byte(), random_byte(), random_byte()])
        }));
        picture.save(&src)?;
        let src_bytes = fs::read(&src)?;
        let copy = dir.path().join("copy.png");
        compress(&src, &copy, src_bytes.len() as u64, false)?;
        assert_eq!(fs::read(&copy)?, src_bytes);

        let best = attempt(&picture, Format::Jpeg, 95, 1_000_000)?.unwrap();
        let worst = attempt(&picture, Format::Jpeg, 1, 1_000_000)?.unwrap();
        let cap = ((best.len() + worst.len()) / 2) as u64;
        let jpg = dir.path().join("small.jpg");
        compress(&src, &jpg, cap, false)?;
        assert!(fs::metadata(&jpg)?.len() <= cap);
        assert_eq!(image::image_dimensions(&jpg)?, (320, 180));

        let png = dir.path().join("smaller.png");
        assert!(compress(&src, &png, 3_000, false).is_err());
        assert!(!png.exists());
        compress(&src, &png, 3_000, true)?;
        assert!(fs::metadata(&png)?.len() <= 3_000);
        let (w, h) = image::image_dimensions(&png)?;
        assert!(w < 320 && h < 180);
        assert!((i64::from(w) * 180 - i64::from(h) * 320).abs() <= 160);

        let impossible = dir.path().join("impossible.bmp");
        assert!(compress(&src, &impossible, 1, true).is_err());
        assert!(!impossible.exists());
        let existing = fs::read(&jpg)?;
        assert!(compress(&src, &jpg, 10, true).is_err());
        assert_eq!(fs::read(&jpg)?, existing);
        assert_eq!(fs::read(&src)?, src_bytes);
        Ok(())
    }

    #[test]
    fn photo_preset_reencodes_a_jpeg_at_the_exact_threshold() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("threshold.jpg");
        let out = dir.path().join("upload.jpeg");
        let im = DynamicImage::ImageRgb8(RgbImage::from_pixel(40, 65, Rgb([36, 125, 181])));
        let original = attempt(&im, Format::Jpeg, 95, 1_000_000)?.unwrap();
        let padding = 50_000 - original.len();
        let mut threshold = Vec::with_capacity(50_000);
        threshold.extend_from_slice(&original[..2]);
        threshold.extend_from_slice(&[0xff, 0xef]);
        // A valid, length-delimited APP15 marker, not an invalid file
        // disguised as an image or a change to the source raster.
        threshold.extend_from_slice(&((padding - 2) as u16).to_be_bytes());
        threshold.resize(threshold.len() + padding - 4, 0);
        threshold.extend_from_slice(&original[2..]);
        assert_eq!(threshold.len(), 50_000);
        fs::write(&src, &threshold)?;
        assert_eq!(Preset::Photo50.max_bytes(), 49_999);
        compress_preset(&src, &out, Preset::from_name("photo-50")?)?;
        assert!(fs::metadata(&out)?.len() < 50_000);
        assert_eq!(image::image_dimensions(&out)?, (40, 65));
        assert_eq!(fs::read(&src)?, threshold);
        assert!(compress_preset(&src, &out, Preset::Photo50).is_err());
        Ok(())
    }

    #[test]
    fn image_preset_preserves_alpha_and_reduces_dimensions_for_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("layered.png");
        let out = dir.path().join("upload.webp");
        let mut state = 55_u32;
        let mut noise = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let image = RgbaImage::from_fn(272, 192, |x, y| {
            if x < 40 || y < 30 {
                Rgba([0; 4])
            } else {
                Rgba([noise(), noise(), noise(), 155])
            }
        });
        image.save(&src)?;
        let preset = Preset::from_name(" IMAGE20 ")?;
        assert_eq!(preset.max_bytes(), 19_999);
        assert_eq!(preset.extension(), "webp");
        let wrong = dir.path().join("wrong.png");
        assert!(compress_preset(&src, &wrong, preset).is_err());
        assert!(!wrong.exists());
        compress_preset(&src, &out, preset)?;
        assert!(fs::metadata(&out)?.len() < 20_000);
        let output = image::open(&out)?.into_rgba8();
        let (w, h) = output.dimensions();
        assert!(w < 272 && h < 192);
        assert!((i64::from(w) * 192 - i64::from(h) * 272).abs() <= 136);
        assert_eq!(output.get_pixel(0, 0).0[3], 0);
        assert_eq!(output.get_pixel(w / 2, h / 2).0[3], 155);
        Ok(())
    }

    #[test]
    fn refuses_animation_truncation_and_oversized_input() -> Result<()> {
        fn unhex(s: &str) -> Vec<u8> {
            let (pairs, remaining) = s.as_bytes().as_chunks::<2>();
            assert!(remaining.is_empty());
            pairs
                .iter()
                .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap())
                .collect()
        }
        let apng = unhex(concat!(
            "89504e470d0a1a0a0000000d494844520000000200000002080600000072b60d24",
            "000000086163544c0000000200000000f38d93700000001a6663544c0000000000",
            "0000020000000200000000000000000001000a0000e854dc000000001449444154",
            "789c637c26c43a9b8181818189010a001961019c5e6a00380000001a6663544c00",
            "000001000000020000000200000000000000000001000a0000732736d400000018",
            "6664415400000002789c630c103ff19f8181818189010a0020a00232998441ab000",
            "0000049454e44ae426082",
        ));
        let webp = unhex(concat!(
            "524946468800000057454250565038580a00000012000000010000010000414e49",
            "4d06000000000000000000414e4d462a0000000000000000000100000100006400",
            "00025650384c110000002f014000100750899ab7a09b8188e87f0000414e4d462a",
            "000000000000000000010000010000640000005650384c110000002f0140000007",
            "d08b4215b9ff8188e87f0000",
        ));
        assert!(decode_image(&apng, Format::Png)
            .unwrap_err()
            .to_string()
            .contains("Animated PNG"));
        assert!(decode_image(&webp, Format::Webp)
            .unwrap_err()
            .to_string()
            .contains("Animated WebP"));

        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg).encode(&[128; 8 * 9], 8, 9, ExtendedColorType::L8)?;
        jpeg.truncate(jpeg.len() - 2);
        assert!(decode_image(&jpeg, Format::Jpeg).is_err());

        let dir = tempfile::tempdir()?;
        let src = dir.path().join("oversized.png");
        let out = dir.path().join("resized.png");
        DynamicImage::new_luma8(MAX_EDGE + 1, 1).save(&src)?;
        assert!(resize(&src, &out, 16, 16, ResizeMode::Fit).is_err());
        assert!(!out.exists());
        Ok(())
    }
}
