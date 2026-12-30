use std::io::Cursor;
use std::sync::Arc;

use gpui::{ImageFormat, RenderImage};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::error::{ImageFormatHint, LimitError, LimitErrorKind, UnsupportedError};
use image::imageops::FilterType;
use image::{
    AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageError, ImageReader, ImageResult,
    Limits, Rgba, RgbaImage,
};

const MAX_IMAGE_SIDE_PX: u32 = 8192;
/// What one image may take while it is decoded: 8192 by 8192 pixels.
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
/// The frames of an animation are all kept.
const MAX_ANIMATION_BYTES: u64 = 64 * 1024 * 1024;
const MAX_KEPT_STILL_BYTES: u64 = 16 * 1024 * 1024;
/// Enough for the reading column on a screen with two pixels per point.
const MAX_KEPT_STILL_WIDTH_PX: u32 = 2048;
const BYTES_PER_PIXEL: u64 = 4;
/// Enough for a chip on a screen with two pixels per point.
const PREVIEW_SIDE_PX: u32 = 128;

/// Decodes an image that came with a message, or from an address in one. GPUI decodes without any
/// limit, and its SVG renderer opens the files and network shares that an SVG names. So GPUI only
/// gets the pixels from here, and no SVG.
pub(crate) fn decode_image(mime_type: &str, bytes: &[u8]) -> ImageResult<Arc<RenderImage>> {
    decode_frames(mime_type, bytes).map(drawable)
}

/// Decodes a small still copy of an image with the limits of [`decode_image`].
pub(crate) fn preview_image(mime_type: &str, bytes: &[u8]) -> ImageResult<Arc<RenderImage>> {
    let frames = decode_frames(mime_type, bytes)?;
    let first = frames.into_iter().next().ok_or_else(too_large)?;
    let image = DynamicImage::from(first.into_buffer());
    let small = image
        .thumbnail(PREVIEW_SIDE_PX, PREVIEW_SIDE_PX)
        .into_rgba8();
    Ok(drawable(vec![Frame::new(small)]))
}

fn decode_frames(mime_type: &str, bytes: &[u8]) -> ImageResult<Vec<Frame>> {
    let format = match ImageFormat::from_mime_type(mime_type.trim()) {
        Some(ImageFormat::Png) => image::ImageFormat::Png,
        Some(ImageFormat::Jpeg) => image::ImageFormat::Jpeg,
        Some(ImageFormat::Webp) => image::ImageFormat::WebP,
        Some(ImageFormat::Gif) => image::ImageFormat::Gif,
        Some(ImageFormat::Bmp) => image::ImageFormat::Bmp,
        Some(ImageFormat::Tiff) => image::ImageFormat::Tiff,
        // An ICO can hold a PNG, which the decoder reads without limits.
        Some(ImageFormat::Svg | ImageFormat::Ico | ImageFormat::Pnm) | None => {
            let hint = ImageFormatHint::Name(mime_type.to_string());
            return Err(ImageError::Unsupported(UnsupportedError::from(hint)));
        }
    };
    match format {
        image::ImageFormat::Gif => animation(GifDecoder::new(Cursor::new(bytes))?),
        image::ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
            if decoder.has_animation() {
                decoder.set_background_color(Rgba([0, 0, 0, 0]))?;
                animation(decoder)
            } else {
                still(decoder)
            }
        }
        format => {
            let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
            reader.limits(limits());
            still(reader.into_decoder()?)
        }
    }
}

fn drawable(mut frames: Vec<Frame>) -> Arc<RenderImage> {
    for frame in &mut frames {
        for pixel in frame.buffer_mut().as_chunks_mut::<4>().0 {
            // GPUI draws BGRA.
            pixel.swap(0, 2);
        }
    }
    Arc::new(RenderImage::new(frames))
}

/// How much memory the pixels of an image take.
pub(crate) fn decoded_bytes(image: &RenderImage) -> u64 {
    (0..image.frame_count())
        .filter_map(|frame| image.as_bytes(frame))
        .map(|pixels| pixels.len() as u64)
        .sum()
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE_PX);
    limits.max_image_height = Some(MAX_IMAGE_SIDE_PX);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits
}

fn too_large() -> ImageError {
    ImageError::Limits(LimitError::from_kind(LimitErrorKind::InsufficientMemory))
}

/// The memory that one frame takes on the screen, which can be more than in the file.
fn frame_bytes(decoder: &impl ImageDecoder) -> u64 {
    let (width, height) = decoder.dimensions();
    u64::from(width) * u64::from(height) * BYTES_PER_PIXEL
}

fn still(mut decoder: impl ImageDecoder) -> ImageResult<Vec<Frame>> {
    decoder.set_limits(limits())?;
    if frame_bytes(&decoder).max(decoder.total_bytes()) > MAX_DECODE_BYTES {
        return Err(too_large());
    }
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(vec![Frame::new(fitted(image))])
}

/// The image in the size that is kept. A tall image is as large as a photo in bytes and not in its
/// longest side, so that the text in it stays readable.
fn fitted(image: DynamicImage) -> RgbaImage {
    let (width, height) = (image.width(), image.height());
    let bytes = u64::from(width) * u64::from(height) * BYTES_PER_PIXEL;
    let to_width = f64::from(MAX_KEPT_STILL_WIDTH_PX) / f64::from(width);
    let to_bytes = (MAX_KEPT_STILL_BYTES as f64 / bytes as f64).sqrt();
    let scale = to_width.min(to_bytes);
    if scale >= 1.0 {
        return image.into_rgba8();
    }
    let scaled = |side: u32| ((f64::from(side) * scale) as u32).max(1);
    image
        .resize_exact(scaled(width), scaled(height), FilterType::Triangle)
        .into_rgba8()
}

/// Every frame is as large as the whole image, however little of it changes.
fn animation<'a>(mut decoder: impl ImageDecoder + AnimationDecoder<'a>) -> ImageResult<Vec<Frame>> {
    decoder.set_limits(limits())?;
    // An image with one frame is not an animation, and may be larger.
    let max_frames = (MAX_ANIMATION_BYTES / frame_bytes(&decoder).max(1)).max(1);
    let mut frames = Vec::new();
    for frame in decoder.into_frames() {
        match frame {
            Ok(_) if frames.len() as u64 >= max_frames => return Err(too_large()),
            Ok(frame) => frames.push(frame),
            // The decoder can repeat an error forever. What came before a cut is still shown.
            Err(err) if frames.is_empty() => return Err(err),
            Err(_) => break,
        }
    }
    if frames.is_empty() {
        return Err(ImageError::Decoding(image::error::DecodingError::new(
            ImageFormatHint::Unknown,
            "the image has no frames",
        )));
    }
    if frames.len() == 1 {
        let still = frames.remove(0).into_buffer();
        return Ok(vec![Frame::new(fitted(still.into()))]);
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GIF of the given size, in which every frame changes one pixel.
    fn gif(width: u16, height: u16, frames: usize) -> Vec<u8> {
        let mut file = b"GIF89a".to_vec();
        file.extend(width.to_le_bytes());
        file.extend(height.to_le_bytes());
        file.extend([0x80, 0, 0, 0xFF, 0, 0, 0, 0, 0xFF]);
        for _ in 0..frames {
            file.extend([0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0]);
            file.extend([2, 2, 0x44, 1, 0]);
        }
        file.push(0x3B);
        file
    }

    fn encoded(size: (u32, u32), format: image::ImageFormat) -> Vec<u8> {
        let mut file = Cursor::new(Vec::new());
        let pixels = image::RgbImage::from_pixel(size.0, size.1, image::Rgb([10, 20, 30]));
        DynamicImage::from(pixels)
            .write_to(&mut file, format)
            .expect("encode");
        file.into_inner()
    }

    #[test]
    fn images_keep_their_size_their_colors_and_their_frames() {
        for (mime_type, format) in [
            ("image/png", image::ImageFormat::Png),
            (" image/webp ", image::ImageFormat::WebP),
            ("image/tif", image::ImageFormat::Tiff),
        ] {
            let image = decode_image(mime_type, &encoded((3, 2), format)).expect(mime_type);
            assert_eq!(decoded_bytes(&image), 3 * 2 * 4, "{mime_type}");
            let pixels = image.as_bytes(0).expect("a frame");
            assert_eq!(pixels[..4], [30, 20, 10, 255], "{mime_type} is BGRA");
        }
        let animated = decode_image("image/gif", &gif(2, 2, 3)).expect("a GIF");
        assert_eq!(animated.frame_count(), 3);
    }

    #[test]
    fn a_gif_that_was_cut_off_shows_what_there_is() {
        let mut file = gif(2, 2, 2);
        file.truncate(file.len() - 8);
        let image = decode_image("image/gif", &file).expect("the first frame");
        assert_eq!(image.frame_count(), 1);
    }

    #[test]
    fn an_svg_is_refused_whatever_it_is_called() {
        let directory = tempfile::tempdir().expect("tempdir");
        let secret = directory.path().join("secret.png");
        std::fs::write(&secret, encoded((1, 1), image::ImageFormat::Png)).expect("write");
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><image href="file://{}" width="1" height="1"/></svg>"#,
            secret.display()
        );
        for mime_type in ["image/svg+xml", "image/png", "image/gif", "text/xml", ""] {
            assert!(
                decode_image(mime_type, svg.as_bytes()).is_err(),
                "{mime_type}"
            );
        }
    }

    #[test]
    fn small_files_that_decode_to_huge_images_are_refused() {
        let is_too_large = |mime_type: &str, file: &[u8]| {
            matches!(decode_image(mime_type, file), Err(ImageError::Limits(_)))
        };
        assert!(is_too_large("image/gif", &gif(16_000, 16_000, 1)));
        assert!(is_too_large("image/gif", &gif(8192, 8192, 1)));

        let whole_budget = gif(2048, 2048, 4);
        let image = decode_image("image/gif", &whole_budget).expect("just fits");
        assert_eq!(decoded_bytes(&image), MAX_ANIMATION_BYTES);
        assert!(is_too_large("image/gif", &gif(2048, 2048, 5)));

        assert!(is_too_large("image/gif", &gif(4500, 4500, 2)));
        for size in [(8193, 1), (1, 8193)] {
            let file = encoded(size, image::ImageFormat::Png);
            assert!(is_too_large("image/png", &file), "{size:?}");
        }
        assert!(
            is_too_large("image/png", &png_of_16_bits_per_channel(8192, 8192)),
            "512 MiB in the decoder"
        );
    }

    /// The start of a PNG, up to its pixels.
    fn png_of_16_bits_per_channel(width: u32, height: u32) -> Vec<u8> {
        let mut header = b"IHDR".to_vec();
        header.extend(width.to_be_bytes());
        header.extend(height.to_be_bytes());
        header.extend([16, 6, 0, 0, 0]);
        let checksum = !header.iter().fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xEDB8_8320 * (crc & 1))
            })
        });
        let mut file = b"\x89PNG\r\n\x1a\n\0\0\0\x0D".to_vec();
        file.extend(header);
        file.extend(checksum.to_be_bytes());
        file.extend(b"\0\0\x10\0IDAT");
        file
    }

    #[test]
    fn a_large_still_image_is_made_smaller_and_keeps_its_shape() {
        use image::ImageFormat::{Bmp, Jpeg, Png};
        let size_of = |mime_type: &str, file: &[u8]| {
            let image = decode_image(mime_type, file).expect(mime_type);
            assert_eq!(image.frame_count(), 1);
            assert!(decoded_bytes(&image) <= 16 * 1024 * 1024);
            let pixel = &image.as_bytes(0).expect("a frame")[..4];
            assert!(pixel[0].abs_diff(30) < 3 && pixel[2].abs_diff(10) < 3);
            let size = image.size(0);
            (size.width.0, size.height.0)
        };
        for (what, size, format, shown) in [
            ("24 megapixels", (5712, 4284), Jpeg, (2048, 1536)),
            ("the same, upright", (4284, 5712), Jpeg, (1773, 2364)),
            ("a newsletter in one image", (600, 6000), Png, (600, 6000)),
            ("a longer newsletter", (860, 8000), Png, (671, 6246)),
            ("a thin line", (8192, 1), Bmp, (2048, 1)),
        ] {
            let mime_type = format.to_mime_type();
            assert_eq!(size_of(mime_type, &encoded(size, format)), shown, "{what}");
        }
        let one_frame = decode_image("image/gif", &gif(4500, 4500, 1)).expect("a still GIF");
        assert_eq!(one_frame.size(0).width.0, 2048);
    }
}
