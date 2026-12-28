//! Image decoding: validation on import, previews, and clipboard conversions.

use std::io::Cursor;

use eframe::egui::{Color32, ColorImage};
use image::codecs::bmp::BmpDecoder;
use image::codecs::gif::GifDecoder;
use image::codecs::png::{CompressionType, FilterType, PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::{
    AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageFormat, ImageReader, RgbaImage,
    imageops,
};

/// Previews are decoded to fit this many pixels.
const PREVIEW_MAX: (u32, u32) = (720, 260);
/// Long animations are scaled down until their frames fit in this much memory.
const ANIMATION_BUDGET: usize = 48 * 1024 * 1024;

pub fn format_of(bytes: &[u8]) -> Option<ImageFormat> {
    image::guess_format(bytes)
        .ok()
        .filter(ImageFormat::reading_enabled)
}

pub fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Gif => "GIF",
        ImageFormat::WebP => "WebP",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Tiff => "TIFF",
        ImageFormat::Ico => "ICO",
        _ => "Image",
    }
}

/// Checks that `bytes` is a readable image and returns what to store.
/// `extension` identifies formats such as TGA that have no signature.
pub fn import(bytes: Vec<u8>, extension: Option<&str>) -> Option<Vec<u8>> {
    if let Some(format) = format_of(&bytes) {
        ImageReader::with_format(Cursor::new(&bytes), format)
            .into_dimensions()
            .ok()?;
        return Some(bytes);
    }
    // Without a signature we couldn't recognise it later, so convert it.
    let format = ImageFormat::from_extension(extension?)?;
    let img = ImageReader::with_format(Cursor::new(&bytes), format)
        .decode()
        .ok()?;
    encode_png(&img)
}

/// Decodes the first frame, upright.
pub fn decode_still(bytes: &[u8]) -> Option<DynamicImage> {
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format_of(bytes)?)
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    img.apply_orientation(orientation);
    Some(img)
}

pub fn encode_png(img: &DynamicImage) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive);
    img.write_with_encoder(encoder).ok()?;
    Some(out)
}

/// Converts a `CF_DIB` clipboard bitmap to PNG.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let decoder = BmpDecoder::new_without_file_header(Cursor::new(dib)).ok()?;
    encode_png(&DynamicImage::from_decoder(decoder).ok()?)
}

/// Makes a 24-bit `CF_DIB`. Most programs ignore alpha in this format, so
/// transparent areas are blended onto white instead of turning black.
pub fn to_dib(img: &DynamicImage) -> Vec<u8> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let stride = (w as usize * 3).next_multiple_of(4);
    let size = stride * h as usize;
    let mut out = Vec::with_capacity(40 + size);
    out.extend(40u32.to_le_bytes());
    out.extend(w.to_le_bytes());
    out.extend(h.to_le_bytes()); // positive height: rows run bottom to top
    out.extend(1u16.to_le_bytes());
    out.extend(24u16.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend((size as u32).to_le_bytes());
    out.extend([0; 16]);
    for row in rgba.rows().rev() {
        for px in row {
            let [r, g, b, a] = px.0.map(u32::from);
            let blend = |c: u32| ((c * a + 255 * (255 - a) + 127) / 255) as u8;
            out.extend([blend(b), blend(g), blend(r)]);
        }
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// The composited frames of an animated GIF, WebP or PNG; `None` for stills.
fn animation(bytes: &[u8]) -> Option<Box<dyn Iterator<Item = Frame> + '_>> {
    let src = Cursor::new(bytes);
    let frames = match format_of(bytes)? {
        ImageFormat::Gif => GifDecoder::new(src).ok()?.into_frames(),
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(src).ok()?;
            decoder.has_animation().then(|| decoder.into_frames())?
        }
        ImageFormat::Png => {
            let decoder = PngDecoder::new(src).ok()?;
            decoder
                .is_apng()
                .ok()?
                .then(|| decoder.apng().ok())??
                .into_frames()
        }
        _ => return None,
    };
    // A damaged tail shouldn't hide the frames before it.
    Some(Box::new(frames.map_while(Result::ok)))
}

pub fn is_animated(bytes: &[u8]) -> bool {
    animation(bytes).is_some_and(|mut f| f.nth(1).is_some())
}

pub struct Preview {
    /// Dimensions of the original image.
    pub size: (u32, u32),
    pub frames: Vec<ColorImage>,
    /// When each frame stops showing, in seconds from the start of the loop.
    pub ends: Vec<f64>,
}

impl Preview {
    /// The frame to show at `time`, and how long until the next one.
    pub fn frame_at(&self, time: f64) -> (usize, Option<f64>) {
        if self.frames.len() < 2 {
            return (0, None);
        }
        let t = time.rem_euclid(self.ends[self.ends.len() - 1]);
        let i = self
            .ends
            .partition_point(|&end| end <= t)
            .min(self.ends.len() - 1);
        (i, Some((self.ends[i] - t).max(0.001)))
    }
}

pub fn preview(bytes: &[u8]) -> Option<Preview> {
    let mut size = (0, 0);
    let mut target = (0, 0);
    let mut frames: Vec<RgbaImage> = Vec::new();
    let mut ends = Vec::new();
    let mut end = 0.0;
    for frame in animation(bytes).into_iter().flatten() {
        let (num, den) = frame.delay().numer_denom_ms();
        let ms = f64::from(num) / f64::from(den.max(1));
        // Like browsers, treat near-zero delays as "unspecified".
        end += if ms <= 10.0 { 0.1 } else { ms / 1000.0 };
        ends.push(end);
        let img = frame.into_buffer();
        if frames.is_empty() {
            size = img.dimensions();
            target = fit(size);
        }
        frames.push(shrink(img, target));
        while frames.iter().map(|f| f.len()).sum::<usize>() > ANIMATION_BUDGET
            && target.0.min(target.1) > 16
        {
            target = (target.0 / 2, target.1 / 2);
            frames = frames.into_iter().map(|f| shrink(f, target)).collect();
        }
    }
    if frames.is_empty() {
        let img = decode_still(bytes)?;
        size = (img.width(), img.height());
        frames.push(shrink(img.into_rgba8(), fit(size)));
        ends.push(1.0);
    }
    let frames = frames.iter().map(to_color_image).collect();
    Some(Preview { size, frames, ends })
}

fn fit((w, h): (u32, u32)) -> (u32, u32) {
    let scale = (f64::from(PREVIEW_MAX.0) / f64::from(w))
        .min(f64::from(PREVIEW_MAX.1) / f64::from(h))
        .min(1.0);
    let side = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
    (side(w), side(h))
}

fn shrink(img: RgbaImage, (w, h): (u32, u32)) -> RgbaImage {
    if img.dimensions() == (w, h) {
        img
    } else {
        imageops::thumbnail(&img, w, h)
    }
}

fn to_color_image(img: &RgbaImage) -> ColorImage {
    let pixels = img
        .pixels()
        .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
        .collect();
    ColorImage::new([img.width() as usize, img.height() as usize], pixels)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use image::{Delay, Rgba, codecs::gif::GifEncoder};

    pub fn gif(frames: u8) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = GifEncoder::new(&mut out);
        for i in 0..frames {
            let img = RgbaImage::from_pixel(1000, 500, Rgba([i * 60, 90, 200, 255]));
            enc.encode_frame(Frame::from_parts(
                img,
                0,
                0,
                Delay::from_numer_denom_ms(200, 1),
            ))
            .unwrap();
        }
        drop(enc);
        out
    }

    #[test]
    fn every_supported_format_imports_and_previews() {
        let img =
            DynamicImage::ImageRgb8(image::RgbImage::from_pixel(40, 30, image::Rgb([9, 8, 7])));
        for ext in [
            "png", "jpg", "gif", "bmp", "webp", "tiff", "ico", "tga", "qoi", "ppm",
        ] {
            let format = ImageFormat::from_extension(ext).unwrap();
            let mut buf = Cursor::new(Vec::new());
            let src = if ext == "ico" {
                img.to_rgba8().into()
            } else {
                img.clone()
            };
            src.write_to(&mut buf, format).unwrap();
            let stored = import(buf.into_inner(), Some(ext)).unwrap_or_else(|| panic!("{ext}"));
            let p = preview(&stored).unwrap_or_else(|| panic!("{ext}"));
            assert_eq!((p.size, p.frames.len()), ((40, 30), 1), "{ext}");
        }
        assert!(import(b"just some text".to_vec(), Some("txt")).is_none());
        assert!(import(b"\x89PNG\r\n\x1a\nbroken".to_vec(), None).is_none());
    }

    #[test]
    fn gif_animates() {
        let bytes = gif(3);
        assert!(is_animated(&bytes) && !is_animated(&gif(1)));
        let p = preview(&bytes).unwrap();
        assert_eq!(
            (p.size, p.frames[0].resolution()),
            ((1000, 500), [520, 260])
        );
        let shown: Vec<_> = [0.0, 0.25, 0.45, 0.65].map(|t| p.frame_at(t).0).into();
        assert_eq!(shown, [0, 1, 2, 0]);
    }

    #[test]
    fn dib_round_trip_blends_alpha_onto_white() {
        let mut img = RgbaImage::from_pixel(3, 2, Rgba([10, 20, 30, 255]));
        img.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
        let png = dib_to_png(&to_dib(&img.into())).unwrap();
        let back = decode_still(&png).unwrap().to_rgba8();
        assert_eq!(back.get_pixel(0, 0).0, [255; 4]);
        assert_eq!(back.get_pixel(2, 1).0, [10, 20, 30, 255]);
    }
}
