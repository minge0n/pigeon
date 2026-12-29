use std::collections::HashSet;

use gpui::{
    AnyElement, ClickEvent, Context, MouseButton, MouseDownEvent, SharedString, Window, div,
    prelude::*, px, relative,
};
use noon::{
    FileName, Icon, IconButton, IconName, MotionDuration, MotionExt, NoonAppExt, Radius, Spinner,
    ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::model::{AttachmentId, AttachmentMeta};

use crate::attachment_files::human_size;
use crate::bridge::{BackendError, StagedAttachmentPreview};
use crate::platform_text::host;
use crate::workspace::PigeonWorkspace;

const CHIP_HEIGHT: f32 = 34.0;
const STATE_ICON_SIZE: f32 = 14.0;

/// The attachments that are on their way from the server.
#[derive(Debug, Default)]
pub(crate) struct AttachmentDownloads(HashSet<AttachmentId>);

impl AttachmentDownloads {
    pub(crate) fn start(&mut self, files: &[AttachmentId]) {
        self.0.extend(files);
    }

    pub(crate) fn finish(&mut self, files: &[AttachmentId]) {
        self.0.retain(|id| !files.contains(id));
    }
}

/// Where the bytes of an attachment are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Availability {
    OnServer,
    Downloading,
    OnThisMac,
}

impl Availability {
    pub(crate) fn is_downloading(self) -> bool {
        self == Self::Downloading
    }

    pub(crate) fn hint(self) -> &'static str {
        match self {
            Self::OnServer => "Download and open",
            Self::Downloading => "Downloading…",
            Self::OnThisMac => host!(preview_file),
        }
    }

    /// What screen readers say after the name of the file.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::OnServer => "not downloaded",
            Self::Downloading => "downloading",
            Self::OnThisMac => concat!("on this ", host!(computer)),
        }
    }
}

/// Whether an attachment did not arrive because this Mac cannot reach the server.
fn is_offline(message: &str) -> bool {
    let lowercase = message.to_lowercase();
    [
        "isn't connected",
        "didn't answer in time",
        "did not answer in time",
        "timed out",
        "failed to lookup address",
        "dns error",
        "unreachable",
        "network is down",
        "no route to host",
        "connection refused",
        "connection lost",
        "error sending request",
        "offline",
    ]
    .iter()
    .any(|sign| lowercase.contains(sign))
}

pub(crate) const SERVER_OUT_OF_REACH: &str =
    "Couldn't reach the server. Check your connection and try again.";

pub(crate) fn is_out_of_reach(err: &BackendError) -> bool {
    matches!(err, BackendError::Failed(reason) if is_offline(reason))
}

/// What to say when none of these downloads worked.
pub(crate) fn download_failure(errors: &[&BackendError]) -> &'static str {
    let is_one = errors.len() == 1;
    let is_gone = |err: &&BackendError| matches!(err, BackendError::NotFound(_));
    if errors.iter().any(|err| is_out_of_reach(err)) {
        SERVER_OUT_OF_REACH
    } else if errors.iter().all(is_gone) {
        if is_one {
            "This attachment is no longer on the server"
        } else {
            "These attachments are no longer on the server"
        }
    } else if is_one {
        "Couldn't download the attachment. Try again."
    } else {
        "Couldn't download the attachments. Try again."
    }
}

impl PigeonWorkspace {
    pub(crate) fn availability(&self, attachment: &AttachmentMeta) -> Availability {
        if self.reader.downloads.0.contains(&attachment.id) {
            Availability::Downloading
        } else if attachment.is_downloaded() {
            Availability::OnThisMac
        } else {
            Availability::OnServer
        }
    }

    /// Gets the file of an attachment, from the server when it is not on this Mac, and hands it to
    /// `then`. Asking again while it is on its way does nothing.
    pub(crate) fn fetch_attachment(
        &mut self,
        attachment_id: AttachmentId,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, StagedAttachmentPreview, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if !self.reader.downloads.0.insert(attachment_id) {
            return;
        }
        cx.notify();
        let backend = self.backend.clone();
        let fetch = cx
            .background_executor()
            .spawn(async move { backend.stage_attachment_for_preview(attachment_id) });
        cx.spawn_in(window, async move |this, cx| {
            let fetched = fetch.await;
            this.update_in(cx, |this, window, cx| {
                this.reader.downloads.0.remove(&attachment_id);
                this.refresh_detail(cx);
                match fetched {
                    Ok(staged) => then(this, staged, window, cx),
                    Err(err) => this.report_missing_attachment(&err, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn report_missing_attachment(&mut self, err: &BackendError, cx: &mut Context<Self>) {
        tracing::warn!(error = %err, "could not download an attachment");
        let message = download_failure(&[err]);
        self.push_toast(message, ToastTone::Error, false, cx);
    }

    pub(crate) fn render_availability(
        &self,
        attachment_id: AttachmentId,
        availability: Availability,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let mark = match availability {
            Availability::Downloading => Spinner::new().size(STATE_ICON_SIZE).into_any_element(),
            Availability::OnServer => Icon::new(IconName::Paperclip)
                .size(STATE_ICON_SIZE)
                .color(colors.text_2)
                .into_any_element(),
            Availability::OnThisMac => Icon::new(IconName::CheckCircle)
                .size(STATE_ICON_SIZE)
                .color(colors.ok.text)
                .into_any_element(),
        };
        div()
            .debug_selector(move || {
                let state = availability.label().to_lowercase().replace(' ', "-");
                format!("attachment-{state}")
            })
            .flex_shrink_0()
            .size(px(STATE_ICON_SIZE))
            .child(mark)
            .fade_in(
                SharedString::from(format!("attachment-{attachment_id}-{availability:?}")),
                MotionDuration::FAST,
            )
            .into_any_element()
    }

    pub(crate) fn render_attachment_chip(
        &self,
        attachment: &AttachmentMeta,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let attachment_id = attachment.id;
        let availability = self.availability(attachment);
        let is_downloading = availability.is_downloading();
        let (saved, menu_target) = (attachment.clone(), attachment.clone());
        let detail = if is_downloading {
            "Downloading…".to_string()
        } else {
            human_size(attachment.byte_size)
        };
        let label = format!("{}, {}", attachment.filename, availability.label());
        let tooltip = format!("{}\n{}", attachment.filename, availability.hint());
        div()
            .id(SharedString::from(format!("attachment-{attachment_id}")))
            .debug_selector(|| "attachment-chip".to_string())
            .role(gpui::Role::Button)
            .aria_label(label)
            .flex()
            .items_center()
            .gap(px(8.0))
            .max_w_full()
            .min_w_0()
            .h(px(CHIP_HEIGHT))
            .pl(px(10.0))
            .pr(px(4.0))
            .rounded(px(Radius::SM))
            .border_1()
            .border_color(colors.border)
            .line_height(relative(1.2))
            .tooltip(move |_, cx| {
                let keys = (availability == Availability::OnThisMac).then(|| "space".into());
                noon::tooltip_view(tooltip.clone(), keys, cx)
            })
            .when(!is_downloading, |el| {
                el.cursor_pointer()
                    .hover(|style| {
                        style
                            .bg(colors.surface_2)
                            .border_color(colors.border_strong)
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.preview_attachment(attachment_id, window, cx)
                    }))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_attachment_menu(menu_target.clone(), event.position, window, cx)
                }),
            )
            .child(self.render_availability(attachment_id, availability, cx))
            .child(
                div()
                    .min_w_0()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_1)
                    .child(FileName::new(attachment.filename.clone())),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .font_features(tabular_nums())
                    .child(detail),
            )
            .child(
                IconButton::new(
                    SharedString::from(format!("save-attachment-{attachment_id}")),
                    IconName::Download,
                )
                .size(26.0)
                .icon_size(14.0)
                .disabled(is_downloading)
                .tooltip("Save as…")
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.save_attachment(&saved, window, cx)
                })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui::TestAppContext;

    use super::*;
    use crate::LaunchOptions;
    use crate::bridge::InMemoryDemoBackend;

    #[gpui::test]
    fn asking_twice_for_an_attachment_on_its_way_fetches_it_once(cx: &mut TestAppContext) {
        cx.update(|cx| crate::register_ui(cx).expect("register Pigeon UI"));
        let backend = Arc::new(InMemoryDemoBackend::seeded());
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            PigeonWorkspace::new(backend, LaunchOptions::default(), window, cx)
        });
        cx.run_until_parked();
        let arrivals = Rc::new(Cell::new(0));
        let counted = arrivals.clone();
        let id = workspace.update_in(cx, |workspace, window, cx| {
            let detail = workspace.mail.detail.as_ref().expect("open mail");
            let attachment = detail.attachments[0].clone();
            assert_eq!(workspace.availability(&attachment), Availability::OnServer);
            for _ in 0..2 {
                let counted = counted.clone();
                workspace.fetch_attachment(attachment.id, window, cx, move |_, _, _, _| {
                    counted.set(counted.get() + 1)
                });
            }
            assert_eq!(
                workspace.availability(&attachment),
                Availability::Downloading
            );
            attachment.id
        });
        cx.run_until_parked();
        assert_eq!(arrivals.get(), 1);
        workspace.read_with(cx, |workspace, _| {
            let detail = workspace.mail.detail.as_ref().expect("open mail");
            let mut attachments = detail.attachments.iter();
            let attachment = attachments.find(|it| it.id == id).expect("still there");
            assert_eq!(workspace.availability(attachment), Availability::OnThisMac);
        });
    }

    #[test]
    fn network_failures_read_as_offline_and_server_answers_do_not() {
        assert!(is_offline("This account isn't connected"));
        assert!(is_offline("The server didn't answer in time"));
        assert!(is_offline(
            "IMAP connection failed: failed to lookup address information"
        ));
        assert!(!is_offline(
            "The attachment was removed by an administrator"
        ));
    }

    #[test]
    fn a_failed_download_names_its_reason_for_one_file_or_several() {
        let gone = &BackendError::NotFound("no such part".to_string());
        let refused = &BackendError::Failed("NO server error".to_string());
        let offline = &BackendError::Failed("connection refused".to_string());
        for (errors, message) in [
            (&[gone][..], "This attachment is no longer on the server"),
            (
                &[gone, gone],
                "These attachments are no longer on the server",
            ),
            (&[refused], "Couldn't download the attachment. Try again."),
            (
                &[gone, refused],
                "Couldn't download the attachments. Try again.",
            ),
            (&[gone, refused, offline], SERVER_OUT_OF_REACH),
        ] {
            assert_eq!(download_failure(errors), message, "{errors:?}");
        }
    }
}
