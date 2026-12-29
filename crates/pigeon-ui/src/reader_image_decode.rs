use std::io::Cursor;
use std::sync::Arc;

use gpui::{ImageFormat, RenderImage};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::error::{ImageFormatHint, LimitError, LimitErrorKind, UnsupportedError};
use image::{
    AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageError, ImageReader, ImageResult,
    Limits, Rgba,
};

const MAX_IMAGE_SIDE_PX: u32 = 8192;
const MAX_DECODED_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
const BYTES_PER_PIXEL: u64 = 4;

/// Decodes an image that came with a message, or from an address in one. GPUI decodes without any
/// limit, and its SVG renderer opens the files and network shares that an SVG names. So GPUI only
/// gets the pixels from here, and no SVG.
pub(crate) fn decode_image(mime_type: &str, bytes: &[u8]) -> ImageResult<Arc<RenderImage>> {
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
    let mut frames = match format {
        image::ImageFormat::Gif => animation(GifDecoder::new(Cursor::new(bytes))?)?,
        image::ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
            if decoder.has_animation() {
                decoder.set_background_color(Rgba([0, 0, 0, 0]))?;
                animation(decoder)?
            } else {
                still(decoder)?
            }
        }
        format => {
            let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
            reader.limits(limits());
            still(reader.into_decoder()?)?
        }
    };
    for frame in &mut frames {
        for pixel in frame.buffer_mut().as_chunks_mut::<4>().0 {
            // GPUI draws BGRA.
            pixel.swap(0, 2);
        }
    }
    Ok(Arc::new(RenderImage::new(frames)))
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
    limits.max_alloc = Some(MAX_DECODED_IMAGE_BYTES);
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
    if frame_bytes(&decoder).max(decoder.total_bytes()) > MAX_DECODED_IMAGE_BYTES {
        return Err(too_large());
    }
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(vec![Frame::new(image.into_rgba8())])
}

/// Every frame is as large as the whole image, however little of it changes.
fn animation<'a>(mut decoder: impl ImageDecoder + AnimationDecoder<'a>) -> ImageResult<Vec<Frame>> {
    decoder.set_limits(limits())?;
    let max_frames = MAX_DECODED_IMAGE_BYTES / frame_bytes(&decoder).max(1);
    if max_frames == 0 {
        return Err(too_large());
    }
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
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use image::RgbaImage;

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
        let pixels = RgbaImage::from_pixel(size.0, size.1, Rgba([10, 20, 30, 255]));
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
        assert_eq!(decoded_bytes(&image), MAX_DECODED_IMAGE_BYTES);
        assert!(is_too_large("image/gif", &gif(2048, 2048, 5)));

        let gray = image::GrayImage::new(4097, 4096);
        let mut file = Cursor::new(Vec::new());
        gray.write_to(&mut file, image::ImageFormat::Png)
            .expect("encode");
        assert!(
            is_too_large("image/png", file.get_ref()),
            "one byte for each pixel in the file, and four on the screen"
        );
    }
}
