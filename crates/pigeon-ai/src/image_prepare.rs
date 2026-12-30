use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Cursor;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits};

use crate::error::AiError;
use crate::settings::AiProviderKind;
use crate::types::{ChatImageAttachment, ProviderToolTurnRequest};

pub const MAX_PROVIDER_IMAGE_BASE64_BYTES: usize = 4_500_000;

const MAX_PROVIDER_IMAGE_RAW_BYTES: usize = (MAX_PROVIDER_IMAGE_BASE64_BYTES / 4) * 3;
const MAX_PROVIDER_IMAGE_EDGE_PX: u32 = 2_048;
const MAX_PROVIDER_ACCEPTED_EDGE_PX: u32 = 8_000;
const MAX_DECODE_DIMENSION_PX: u32 = 16_384;
const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn provider_requires_gif_transcode(kind: AiProviderKind) -> bool {
    matches!(kind, AiProviderKind::Gemini | AiProviderKind::AgyCli)
}

fn image_needs_fast_preparation(kind: AiProviderKind, image: &ChatImageAttachment) -> bool {
    image.data_base64.len() > MAX_PROVIDER_IMAGE_BASE64_BYTES
        || (provider_requires_gif_transcode(kind) && image.media_type == "image/gif")
}

pub(crate) async fn prepare_request_images_for_provider(
    kind: AiProviderKind,
    request: &ProviderToolTurnRequest,
) -> Result<Cow<'_, ProviderToolTurnRequest>, AiError> {
    if !request.has_images() {
        return Ok(Cow::Borrowed(request));
    }

    let images = request.message_images.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_image_map_sync(kind, images))
        .await
        .map_err(|err| {
            AiError::InvalidRequest(format!("image preparation task failed: {err}"))
        })??;

    let Some(prepared) = prepared else {
        return Ok(Cow::Borrowed(request));
    };

    let mut updated = request.clone();
    updated.message_images = prepared;
    Ok(Cow::Owned(updated))
}

fn prepare_image_map_sync(
    kind: AiProviderKind,
    images: BTreeMap<usize, Vec<ChatImageAttachment>>,
) -> Result<Option<BTreeMap<usize, Vec<ChatImageAttachment>>>, AiError> {
    let mut out = BTreeMap::new();
    let mut any_changed = false;
    for (idx, list) in images {
        let mut prepared_list = Vec::with_capacity(list.len());
        for img in list {
            if image_needs_fast_preparation(kind, &img) {
                let raw_bytes = decode_image_base64(&img)?;
                prepared_list.push(prepare_single_image_from_bytes(kind, &img, &raw_bytes)?);
                any_changed = true;
            } else if let Ok(raw_bytes) = decode_image_base64(&img)
                && header_requires_preparation(&raw_bytes, &img.media_type)?
            {
                prepared_list.push(prepare_single_image_from_bytes(kind, &img, &raw_bytes)?);
                any_changed = true;
            } else {
                prepared_list.push(img);
            }
        }
        out.insert(idx, prepared_list);
    }
    Ok(any_changed.then_some(out))
}

fn decode_image_base64(image: &ChatImageAttachment) -> Result<Vec<u8>, AiError> {
    BASE64_STANDARD
        .decode(image.data_base64.as_bytes())
        .map_err(|err| AiError::InvalidRequest(format!("invalid base64 image attachment: {err}")))
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION_PX);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION_PX);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

fn build_bounded_reader<'a>(
    raw_bytes: &'a [u8],
    media_type: &str,
    limits: Limits,
) -> Result<ImageReader<Cursor<&'a [u8]>>, AiError> {
    let format = match media_type {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/gif" => Some(ImageFormat::Gif),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    };

    let mut reader = match format {
        Some(fmt) => ImageReader::with_format(Cursor::new(raw_bytes), fmt),
        None => ImageReader::new(Cursor::new(raw_bytes))
            .with_guessed_format()
            .map_err(|err| {
                AiError::InvalidRequest(format!("failed to sniff image format: {err}"))
            })?,
    };

    reader.limits(limits);
    Ok(reader)
}

fn validate_decoder_limits<D: ImageDecoder>(
    decoder: &D,
    limits: &mut Limits,
) -> Result<(u32, u32), AiError> {
    let (width, height) = decoder.dimensions();
    if width > MAX_DECODE_DIMENSION_PX || height > MAX_DECODE_DIMENSION_PX {
        return Err(AiError::InvalidRequest(format!(
            "image dimensions {width}x{height} exceed {MAX_DECODE_DIMENSION_PX}px limit"
        )));
    }
    let total_bytes = decoder.total_bytes();
    if total_bytes > MAX_DECODE_ALLOC_BYTES || limits.reserve(total_bytes).is_err() {
        return Err(AiError::InvalidRequest(
            "image exceeds 256 MiB decoded pixel memory limit".to_owned(),
        ));
    }
    Ok((width, height))
}

fn header_requires_preparation(raw_bytes: &[u8], media_type: &str) -> Result<bool, AiError> {
    let mut limits = decode_limits();
    let Ok(reader) = build_bounded_reader(raw_bytes, media_type, limits.clone()) else {
        return Ok(false);
    };
    let mut decoder = match reader.into_decoder() {
        Ok(decoder) => decoder,
        Err(image::ImageError::Limits(err)) => {
            return Err(AiError::InvalidRequest(format!(
                "image exceeds decode safety limit: {err}"
            )));
        }
        Err(_) => return Ok(false),
    };
    let (width, height) = validate_decoder_limits(&decoder, &mut limits)?;
    if width > MAX_PROVIDER_ACCEPTED_EDGE_PX || height > MAX_PROVIDER_ACCEPTED_EDGE_PX {
        return Ok(true);
    }
    Ok(matches!(
        decoder.orientation(),
        Ok(orientation) if orientation != Orientation::NoTransforms
    ))
}

fn prepare_single_image_from_bytes(
    kind: AiProviderKind,
    image: &ChatImageAttachment,
    raw_bytes: &[u8],
) -> Result<ChatImageAttachment, AiError> {
    let decoded = decode_bounded_image(raw_bytes, &image.media_type)?;
    let (width, height) = (decoded.width(), decoded.height());
    let mut current = if width > MAX_PROVIDER_IMAGE_EDGE_PX || height > MAX_PROVIDER_IMAGE_EDGE_PX {
        decoded.resize(
            MAX_PROVIDER_IMAGE_EDGE_PX,
            MAX_PROVIDER_IMAGE_EDGE_PX,
            FilterType::Triangle,
        )
    } else {
        decoded
    };

    let prefer_png = (provider_requires_gif_transcode(kind) && image.media_type == "image/gif")
        || image.media_type == "image/png"
        || current.color().has_alpha();

    if prefer_png
        && let Ok(png_bytes) = encode_png(&current)
        && png_bytes.len() <= MAX_PROVIDER_IMAGE_RAW_BYTES
    {
        return Ok(ChatImageAttachment {
            filename: image.filename.clone(),
            media_type: "image/png".to_owned(),
            data_base64: BASE64_STANDARD.encode(&png_bytes),
        });
    }

    for quality in [85u8, 75, 60] {
        if let Ok(jpeg_bytes) = encode_jpeg(&current, quality)
            && jpeg_bytes.len() <= MAX_PROVIDER_IMAGE_RAW_BYTES
        {
            return Ok(ChatImageAttachment {
                filename: image.filename.clone(),
                media_type: "image/jpeg".to_owned(),
                data_base64: BASE64_STANDARD.encode(&jpeg_bytes),
            });
        }
    }

    for edge in [1_536u32, 1_024, 768, 512] {
        if current.width() > edge || current.height() > edge {
            current = current.resize(edge, edge, FilterType::Triangle);
        }
        for quality in [75u8, 60] {
            if let Ok(jpeg_bytes) = encode_jpeg(&current, quality)
                && jpeg_bytes.len() <= MAX_PROVIDER_IMAGE_RAW_BYTES
            {
                return Ok(ChatImageAttachment {
                    filename: image.filename.clone(),
                    media_type: "image/jpeg".to_owned(),
                    data_base64: BASE64_STANDARD.encode(&jpeg_bytes),
                });
            }
        }
    }

    Err(AiError::InvalidRequest(
        "image attachment could not be compressed within the provider size limit".to_owned(),
    ))
}

fn decode_bounded_image(raw_bytes: &[u8], media_type: &str) -> Result<DynamicImage, AiError> {
    let mut limits = decode_limits();
    let reader = build_bounded_reader(raw_bytes, media_type, limits.clone())?;
    let mut decoder = reader.into_decoder().map_err(|err| {
        AiError::InvalidRequest(format!("failed to decode image attachment: {err}"))
    })?;
    validate_decoder_limits(&decoder, &mut limits)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut decoded = DynamicImage::from_decoder(decoder).map_err(|err| {
        AiError::InvalidRequest(format!("failed to decode image attachment: {err}"))
    })?;
    decoded.apply_orientation(orientation);
    Ok(decoded)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, AiError> {
    let mut out = Vec::new();
    let rgba = image.to_rgba8();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|err| AiError::InvalidRequest(format!("failed to encode PNG image: {err}")))?;
    Ok(out)
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, AiError> {
    let mut out = Vec::new();
    let rgb = image.to_rgb8();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|err| AiError::InvalidRequest(format!("failed to encode JPEG image: {err}")))?;
    Ok(out)
}
