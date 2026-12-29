use std::path::{Path, PathBuf};

use gpui::{Context, PathPromptOptions, SharedString, Window};
use noon::ToastTone;
use pigeon_core::model::{AttachmentId, AttachmentMeta, MessageId};

use crate::attachment_files::{downloads_directory, filename_label, safe_filename, unused_path};
use crate::bridge::{BackendError, MailUiBackend, QuickLookHost};
use crate::reader::{newest_message_id, previewable_attachments};
use crate::workspace::PigeonWorkspace;

fn copy_attachment(
    backend: &dyn MailUiBackend,
    attachment_id: AttachmentId,
    destination: &Path,
) -> Result<(), String> {
    let staged = backend
        .stage_attachment_for_preview(attachment_id)
        .map_err(describe)?;
    std::fs::copy(&staged.local_path, destination)
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn describe(err: BackendError) -> String {
    match err {
        BackendError::NotFound(message) | BackendError::Failed(message) => message,
    }
}

fn saved_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| filename_label(&name.to_string_lossy()),
    )
}

impl PigeonWorkspace {
    pub(crate) fn preview_attachment(
        &mut self,
        attachment_id: AttachmentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fetch_attachment(attachment_id, window, cx, |this, staged, _, cx| {
            if let Err(reason) = QuickLookHost::present_files(&[staged], 0, cx) {
                tracing::warn!(%reason, "Quick Look could not open an attachment");
                this.push_toast(
                    "Couldn't open the attachment. Try again.",
                    ToastTone::Error,
                    false,
                    cx,
                );
            }
        });
    }

    pub(crate) fn quick_look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self
            .mail
            .detail
            .as_ref()
            .and_then(|detail| previewable_attachments(detail).next())
            .map(|attachment| attachment.id);
        match first {
            Some(attachment_id) => self.preview_attachment(attachment_id, window, cx),
            None => self.push_toast(
                "No attachments in this conversation",
                ToastTone::Default,
                false,
                cx,
            ),
        }
    }

    pub(crate) fn save_attachment(
        &mut self,
        attachment: &AttachmentMeta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let attachment_id = attachment.id;
        let backend = self.backend.clone();
        let suggested = safe_filename(&attachment.filename, "attachment");
        self.save_as(
            &suggested,
            move |destination| copy_attachment(backend.as_ref(), attachment_id, destination),
            window,
            cx,
        );
    }

    /// Asks for one folder and saves every file into it. One that fails does not stop the others.
    pub(crate) fn save_attachments(
        &mut self,
        files: Vec<AttachmentMeta>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let folder = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Save Here".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(folders))) = folder.await else {
                return;
            };
            let Some(folder) = folders.into_iter().next() else {
                return;
            };
            let ids: Vec<AttachmentId> = files.iter().map(|file| file.id).collect();
            let Ok(backend) = this.update(cx, |this, cx| {
                this.reader.downloads.start(&ids);
                cx.notify();
                this.backend.clone()
            }) else {
                return;
            };
            let count = files.len();
            let saving = cx.background_executor().spawn(async move {
                let save = |file: &AttachmentMeta| {
                    let name = safe_filename(&file.filename, "attachment");
                    copy_attachment(backend.as_ref(), file.id, &unused_path(&folder, &name))
                };
                let results = files.iter().map(save);
                results.filter_map(Result::err).collect::<Vec<String>>()
            });
            let problems = saving.await;
            this.update(cx, |this, cx| {
                this.reader.downloads.finish(&ids);
                this.refresh_detail(cx);
                this.report_saved_files(count, problems, cx);
            })
            .ok();
        })
        .detach();
    }

    fn report_saved_files(
        &mut self,
        count: usize,
        mut problems: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let saved = count - problems.len();
        match problems.pop() {
            None => self.report_save(Ok(format!("Saved {count} attachments")), cx),
            Some(problem) if saved == 0 => self.report_save(Err(problem), cx),
            Some(problem) => {
                tracing::warn!(error = %problem, saved, count, "some files were not saved");
                self.push_toast(
                    format!(
                        "Saved {saved} of {count} attachments. Try saving the rest one by one."
                    ),
                    ToastTone::Error,
                    false,
                    cx,
                );
            }
        }
    }

    pub(crate) fn export_message(
        &mut self,
        message_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subject = self
            .mail
            .detail
            .as_ref()
            .and_then(|detail| {
                let mut messages = detail.messages.iter();
                messages.find(|message| message.message.id == message_id)
            })
            .map(|message| message.message.subject.clone())
            .unwrap_or_default();
        let suggested = format!("{}.eml", safe_filename(&subject, "Message"));
        let backend = self.backend.clone();
        self.save_as(
            &suggested,
            move |destination| {
                let raw = backend.load_raw_message(message_id).map_err(describe)?;
                std::fs::write(destination, raw).map_err(|err| err.to_string())
            },
            window,
            cx,
        );
    }

    pub(crate) fn export_focused_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let newest = self.mail.detail.as_ref().and_then(newest_message_id);
        if let Some(message_id) = self.reader.focused_message.or(newest) {
            self.export_message(message_id, window, cx);
        }
    }

    /// Opens the macOS save panel, and runs `write` off the main thread for the chosen path.
    fn save_as(
        &mut self,
        suggested_name: &str,
        write: impl FnOnce(&Path) -> Result<(), String> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selection = cx.prompt_for_new_path(&downloads_directory(), Some(suggested_name));
        cx.spawn_in(window, async move |this, cx| {
            let destination: PathBuf = match selection.await {
                Ok(Ok(Some(destination))) => destination,
                Ok(Err(err)) => {
                    let failure = Err(err.to_string());
                    this.update(cx, |this, cx| this.report_save(failure, cx))
                        .ok();
                    return;
                }
                _ => return,
            };
            let name = saved_name(&destination);
            let saved = cx
                .background_executor()
                .spawn(async move { write(&destination) })
                .await
                .map(|()| format!("Saved \"{name}\""));
            this.update(cx, |this, cx| {
                this.refresh_detail(cx);
                this.report_save(saved, cx);
            })
            .ok();
        })
        .detach();
    }

    fn report_save(&mut self, saved: Result<String, String>, cx: &mut Context<Self>) {
        let (message, tone): (SharedString, _) = match saved {
            Ok(message) => (message.into(), ToastTone::Success),
            Err(err) => {
                tracing::warn!(error = %err, "a file was not saved");
                (
                    "Couldn't save the file. Try again, or choose another folder.".into(),
                    ToastTone::Error,
                )
            }
        };
        self.push_toast(message, tone, false, cx);
    }
}
