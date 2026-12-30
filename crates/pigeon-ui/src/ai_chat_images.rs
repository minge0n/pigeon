use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gpui::{ClipboardEntry, ClipboardItem, RenderImage, SharedString};
use image::ImageFormat;
use pigeon_ai::ChatImageAttachment;

use crate::attachment_files::filename_label;
use crate::reader_image_decode::preview_image;

pub(crate) const MAX_IMAGES: usize = 4;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// An image that goes with a question to the assistant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChatImage {
    pub filename: Option<String>,
    pub media_type: String,
    pub bytes: Arc<[u8]>,
}

/// An image in the chat, with a small copy to show.
#[derive(Debug, Clone)]
pub(crate) struct ChatImage {
    pub(crate) image: PendingChatImage,
    preview: Arc<OnceLock<Arc<RenderImage>>>,
}

impl ChatImage {
    /// An image of a saved question. It has no preview before [`Self::draw_preview`].
    pub(crate) fn saved(image: &ChatImageAttachment) -> Option<Self> {
        let bytes = match STANDARD.decode(&image.data_base64) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(error = %err, "an image of the saved AI chat was not read");
                return None;
            }
        };
        Some(Self {
            image: PendingChatImage {
                filename: image.filename.clone(),
                media_type: image.media_type.clone(),
                bytes: bytes.into(),
            },
            preview: Arc::default(),
        })
    }

    /// Takes too long for the thread that draws the window.
    pub(crate) fn draw_preview(&self) {
        match preview_image(&self.image.media_type, &self.image.bytes) {
            Ok(preview) => {
                self.preview.get_or_init(|| preview);
            }
            Err(err) => tracing::warn!(error = %err, "an image of the AI chat has no preview"),
        }
    }

    pub(crate) fn preview(&self) -> Option<&Arc<RenderImage>> {
        self.preview.get()
    }

    pub(crate) fn label(&self) -> SharedString {
        match &self.image.filename {
            Some(name) => filename_label(name).into(),
            None => "Image".into(),
        }
    }
}

/// Where an image comes from before anyone looked at it.
pub(crate) enum ImageSource {
    File(PathBuf),
    Copied(Vec<u8>),
}

/// The files and images on the clipboard.
pub(crate) fn pasted_images(item: ClipboardItem) -> Vec<ImageSource> {
    let entries = item.into_entries();
    entries
        .flat_map(|entry| match entry {
            ClipboardEntry::ExternalPaths(paths) => paths
                .paths()
                .iter()
                .cloned()
                .map(ImageSource::File)
                .collect(),
            ClipboardEntry::Image(image) => vec![ImageSource::Copied(image.bytes)],
            ClipboardEntry::String(_) => Vec::new(),
        })
        .collect()
}

/// Reads and checks an image. An error says why it cannot be used, in words for the user.
pub(crate) fn read_image(source: ImageSource) -> Result<ChatImage, String> {
    let (filename, bytes) = match source {
        ImageSource::File(path) => {
            let name = path.file_name().map(|name| name.to_string_lossy());
            let name = name.unwrap_or_default().into_owned();
            let unreadable = |_| format!("{} can't be read", filename_label(&name));
            let size = std::fs::metadata(&path).map_err(unreadable)?.len();
            if size > MAX_IMAGE_BYTES {
                return Err(too_large(&filename_label(&name)));
            }
            let bytes = std::fs::read(&path).map_err(unreadable)?;
            (Some(name), bytes)
        }
        ImageSource::Copied(bytes) => (None, bytes),
    };
    let label = match &filename {
        Some(name) => filename_label(name),
        None => "The copied image".to_string(),
    };
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(too_large(&label));
    }
    let media_type = match image::guess_format(&bytes) {
        Ok(
            format @ (ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif),
        ) => format.to_mime_type(),
        _ => {
            return Err(format!(
                "{label} can't be added. AI Chat takes PNG, JPEG, WebP, and GIF images."
            ));
        }
    };
    let preview =
        preview_image(media_type, &bytes).map_err(|_| format!("{label} can't be read"))?;
    Ok(ChatImage {
        image: PendingChatImage {
            filename,
            media_type: media_type.to_string(),
            bytes: bytes.into(),
        },
        preview: Arc::new(OnceLock::from(preview)),
    })
}

fn too_large(label: &str) -> String {
    format!("{label} is larger than 10 MB")
}
