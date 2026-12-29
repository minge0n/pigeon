use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use futures::lock::Mutex;
use gpui::{Context, RenderImage};
use noon::ToastTone;
use pigeon_core::email_ast::ImageSource;
use pigeon_core::mime::normalize_content_id;
use pigeon_core::model::{AttachmentMeta, EmailAddress, MessageId, SenderPreference};

use crate::bridge::{MessageDetail, TokioBridge};
use crate::preferences::Preferences;
use crate::reader_body::BodyImage;
use crate::reader_image_decode::{decode_image, decoded_bytes};
use crate::workspace::PigeonWorkspace;

/// The pixels of all images of one conversation. Many small files can each decode to a large image.
const MAX_CONVERSATION_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ImageKey {
    Remote(String),
    Inline(MessageId, String),
}

#[derive(Debug, Clone)]
enum ImageState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

/// Images of the open conversation. Remote ones load only after the user allowed them, for one
/// message, for its sender, or for all mail.
#[derive(Debug, Default)]
pub struct ReaderImages {
    states: HashMap<ImageKey, ImageState>,
    allowed_once: HashSet<MessageId>,
    allowed_by_sender: HashSet<MessageId>,
    allows_all: bool,
    /// Held while an image is decoded. A large one takes far more memory then than it keeps, and a
    /// message can bring many.
    decoding: Arc<Mutex<()>>,
}

impl ReaderImages {
    pub(crate) fn allows_remote(&self, message_id: MessageId) -> bool {
        self.allows_all
            || self.allowed_once.contains(&message_id)
            || self.allowed_by_sender.contains(&message_id)
    }

    pub(crate) fn loaded_count(&self) -> usize {
        self.loaded().count()
    }

    pub(crate) fn resolve(&self, message_id: MessageId, source: &ImageSource) -> BodyImage {
        let key = match source {
            ImageSource::BlockedRemote { .. } if !self.allows_remote(message_id) => {
                return BodyImage::Blocked;
            }
            ImageSource::BlockedRemote { url } => ImageKey::Remote(url.clone()),
            ImageSource::Cid { content_id, .. } => {
                ImageKey::Inline(message_id, content_id.to_ascii_lowercase())
            }
        };
        match self.states.get(&key) {
            Some(ImageState::Loading) => BodyImage::Loading,
            Some(ImageState::Ready(image)) => BodyImage::Ready(image.clone()),
            Some(ImageState::Failed) | None => BodyImage::Unavailable,
        }
    }

    /// Whether the text of its message leaves out a picture that belongs there. It can then only be
    /// seen as a file.
    pub(crate) fn is_left_out(&self, attachment: &AttachmentMeta) -> bool {
        if !attachment.is_inline || attachment.is_calendar_invite {
            return false;
        }
        let message_id = attachment.message_id;
        let state = attachment
            .content_id
            .as_deref()
            .and_then(normalize_content_id)
            .map(|id| ImageKey::Inline(message_id, id.to_ascii_lowercase()))
            .and_then(|key| self.states.get(&key));
        match state {
            Some(state) => matches!(state, ImageState::Failed),
            // The text can spell the id in a way that matches no file. Its picture is then missing.
            None => self.states.iter().any(|(key, state)| {
                matches!(key, ImageKey::Inline(id, _) if *id == message_id)
                    && matches!(state, ImageState::Failed)
            }),
        }
    }

    /// Starts over for another conversation, and frees the decoded images of this one.
    pub(crate) fn clear(&mut self, cx: &mut gpui::App) {
        for state in std::mem::take(&mut self.states).into_values() {
            if let ImageState::Ready(image) = state {
                cx.drop_image(image, None);
            }
        }
        self.allowed_once.clear();
        self.allowed_by_sender.clear();
    }

    fn loaded(&self) -> impl Iterator<Item = &Arc<RenderImage>> {
        self.states.values().filter_map(|state| match state {
            ImageState::Ready(image) => Some(image),
            ImageState::Loading | ImageState::Failed => None,
        })
    }

    /// Keeps the outcome for an image, unless the conversation it belongs to was left.
    fn finish(&mut self, key: ImageKey, image: Option<Arc<RenderImage>>) {
        if !self.states.contains_key(&key) {
            return;
        }
        let used: u64 = self.loaded().map(|image| decoded_bytes(image)).sum();
        let fits =
            |image: &Arc<RenderImage>| used + decoded_bytes(image) <= MAX_CONVERSATION_IMAGE_BYTES;
        let state = match image.filter(fits) {
            Some(image) => ImageState::Ready(image),
            None => ImageState::Failed,
        };
        self.states.insert(key, state);
    }
}

async fn decode(
    decoding: Arc<Mutex<()>>,
    mime_type: &str,
    bytes: &[u8],
) -> Option<Arc<RenderImage>> {
    let _turn = decoding.lock().await;
    decode_image(mime_type, bytes)
        .inspect_err(|err| tracing::debug!(error = %err, "an image was not decoded"))
        .ok()
}

pub(crate) fn sender_of(message: &MessageDetail) -> Option<&EmailAddress> {
    message.message.from.first()
}

impl PigeonWorkspace {
    /// Loads whatever images the open conversation may show and does not have yet.
    pub(crate) fn load_reader_images(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        let mut remote = Vec::new();
        let mut inline = Vec::new();
        self.reader.images.allowed_by_sender.clear();
        self.reader.images.allows_all = Preferences::global(cx).always_load_remote_images;
        for message in &detail.messages {
            let id = message.message.id;
            let is_allowed = sender_of(message).is_some_and(|sender| {
                let preference = self.backend.sender_preference(&sender.email);
                preference.allow_remote_images
            });
            if is_allowed {
                self.reader.images.allowed_by_sender.insert(id);
            }
            if self.reader.images.allows_remote(id) {
                remote.extend(message.ast.remote_image_urls.iter().cloned());
            }
            if !message.ast.cid_references.is_empty() {
                inline.push((id, message.ast.cid_references.clone()));
            }
        }
        for url in remote {
            self.load_remote_image(url, cx);
        }
        for (message_id, references) in inline {
            self.load_inline_images(message_id, references, cx);
        }
    }

    fn load_remote_image(&mut self, url: String, cx: &mut Context<Self>) {
        let key = ImageKey::Remote(url.clone());
        if self.reader.images.states.contains_key(&key) {
            return;
        }
        let Some(proxy) = self.backend.image_proxy() else {
            self.reader.images.states.insert(key, ImageState::Failed);
            return;
        };
        self.reader
            .images
            .states
            .insert(key.clone(), ImageState::Loading);
        let turns = self.reader.images.decoding.clone();
        let fetch = TokioBridge::spawn(cx, async move { proxy.fetch(&url).await });
        cx.spawn(async move |this, cx| {
            let image = match fetch.await {
                Ok(Ok(image)) => {
                    let decoding = cx.background_executor().spawn(async move {
                        decode(turns, &image.content_type, &image.bytes).await
                    });
                    decoding.await
                }
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "remote image did not load");
                    None
                }
                Err(err) => {
                    tracing::warn!(error = %err, "remote image task did not run");
                    None
                }
            };
            this.update(cx, |this, cx| {
                this.reader.images.finish(key, image);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_inline_images(
        &mut self,
        message_id: MessageId,
        references: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let missing: Vec<ImageKey> = references
            .into_iter()
            .map(|reference| ImageKey::Inline(message_id, reference.to_ascii_lowercase()))
            .filter(|key| !self.reader.images.states.contains_key(key))
            .collect();
        if missing.is_empty() {
            return;
        }
        for key in &missing {
            self.reader
                .images
                .states
                .insert(key.clone(), ImageState::Loading);
        }
        let backend = self.backend.clone();
        let turns = self.reader.images.decoding.clone();
        cx.spawn(async move |this, cx| {
            let mut resources = cx
                .background_executor()
                .spawn(async move { backend.load_message_cid_resources(message_id) })
                .await;
            for key in missing {
                let ImageKey::Inline(_, reference) = &key else {
                    continue;
                };
                let resource = resources.remove(reference);
                let turns = turns.clone();
                let decoding = cx.background_executor().spawn(async move {
                    let resource = resource?;
                    decode(turns, &resource.mime_type, &resource.bytes).await
                });
                let image = decoding.await;
                let shown = this.update(cx, |this, cx| {
                    this.reader.images.finish(key, image);
                    cx.notify();
                });
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    pub fn allow_images_once(&mut self, message_ids: &[MessageId], cx: &mut Context<Self>) {
        self.reader.images.allowed_once.extend(message_ids);
        self.load_reader_images(cx);
        cx.notify();
    }

    pub fn set_sender_images_allowed(
        &mut self,
        sender: &str,
        is_allowed: bool,
        cx: &mut Context<Self>,
    ) {
        let preference = SenderPreference {
            sender_email_or_domain: sender.trim().to_ascii_lowercase(),
            allow_remote_images: is_allowed,
            updated_at: Utc::now(),
            ..self.backend.sender_preference(sender)
        };
        match self.backend.set_sender_preference(preference) {
            Ok(()) => {
                let message = if is_allowed {
                    format!("Images from {sender} always load")
                } else {
                    self.reader.images.allowed_once.clear();
                    format!("Images from {sender} are blocked")
                };
                self.push_toast(message, ToastTone::Default, false, cx);
            }
            Err(_) => self.push_toast(
                "Couldn't update this sender. Try again.",
                ToastTone::Error,
                false,
                cx,
            ),
        }
        self.load_reader_images(cx);
        cx.notify();
    }
}
