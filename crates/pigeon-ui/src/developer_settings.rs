use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, SharedString, Task, Window, div, prelude::*,
    px,
};
use noon::{
    Button, ButtonSize, ConfirmModal, Dot, FontTokens, IconName, ModalOverlay, NoonAppExt, Radius,
    SettingRow, TypeScale, tabular_nums,
};
use pigeon_core::model::{ProviderKind, PushTransportMode, SyncState};
use pigeon_updater::UpdateChannel;
use semver::Version;

use crate::actions::CTX_POPOVER;
use crate::attachment_files::human_size;
use crate::bridge::{AccountTransportDiagnostic, DeveloperDiagnostics, TokioBridge};
use crate::preferences::Preferences;
use crate::secondary_windows::update_readers;
use crate::settings::{SettingsTab, SettingsWindow};
use crate::windows::{restart_from_onboarding, reveal_in_finder};

const RESET_WARNING: &str = "This removes all accounts from this Mac, clears Keychain tokens, and \
                             deletes local mail, calendar caches, and settings. Nothing on your \
                             Gmail, Microsoft, or IMAP servers will be deleted.";

const CLEAR_CACHE_WARNING: &str = "Deletes downloaded mail, unsent messages, and snoozes from \
                                   this Mac, then syncs again.";

/// What the Developer tab asks before it deletes something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeveloperQuestion {
    ClearCache,
    Reset,
}

/// The maintenance job that is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    RebuildReaderCache,
    ClearCache,
    Reset,
}

#[derive(Debug, Clone)]
struct JobOutcome {
    message: SharedString,
    is_failure: bool,
}

/// What the Developer tab knows. It exists on every channel, because only the diagnostics tell
/// whether this is an alpha build.
pub(crate) struct DeveloperPanel {
    diagnostics: Option<DeveloperDiagnostics>,
    reading: Option<Task<()>>,
    running: Option<Job>,
    outcome: Option<JobOutcome>,
    question: Option<DeveloperQuestion>,
    question_focus: FocusHandle,
}

impl DeveloperPanel {
    pub(crate) fn new(cx: &mut Context<SettingsWindow>) -> Self {
        Self {
            diagnostics: None,
            reading: None,
            running: None,
            outcome: None,
            question: None,
            question_focus: cx.focus_handle(),
        }
    }
}

fn provider_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::MicrosoftGraph => "Microsoft Graph",
        ProviderKind::ImapSmtpCalDav => "IMAP + CalDAV",
        _ => "Google",
    }
}

fn counted(count: usize) -> String {
    let digits = count.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

impl SettingsWindow {
    /// Only alpha testers see the Developer tab.
    pub fn shows_developer_tab(&self, cx: &App) -> bool {
        let chosen = Preferences::global(cx).update_channel;
        let Some(diagnostics) = &self.developer.diagnostics else {
            return chosen == Some(UpdateChannel::Alpha);
        };
        let channel = chosen.or_else(|| {
            let version = Version::parse(&diagnostics.app_version).ok()?;
            Some(UpdateChannel::default_for(&version))
        });
        diagnostics.is_alpha_build || channel == Some(UpdateChannel::Alpha)
    }

    pub fn developer_outcome(&self) -> Option<SharedString> {
        let outcome = self.developer.outcome.as_ref()?;
        Some(outcome.message.clone())
    }

    pub fn is_confirming_reset(&self) -> bool {
        self.developer.question == Some(DeveloperQuestion::Reset)
    }

    /// Reads the numbers away from the main thread, because they walk the files of the mailbox.
    pub(crate) fn refresh_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let read = cx
            .background_executor()
            .spawn(async move { backend.developer_diagnostics() });
        self.developer.reading = Some(cx.spawn_in(window, async move |this, cx| {
            let diagnostics = read.await;
            this.update_in(cx, |this, window, cx| {
                this.developer.diagnostics = Some(diagnostics);
                this.developer.reading = None;
                this.leave_hidden_tab(window, cx);
                cx.notify();
            })
            .ok();
        }));
    }

    /// Goes to General when the update channel or the build no longer shows the open tab.
    pub(crate) fn leave_hidden_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_known = self.developer.diagnostics.is_some();
        if self.tab() == SettingsTab::Developer && is_known && !self.shows_developer_tab(cx) {
            self.select_tab(SettingsTab::General, window, cx);
        }
    }

    fn start_job(&mut self, job: Job, cx: &mut Context<Self>) -> bool {
        if self.developer.running.is_some() {
            return false;
        }
        self.developer.running = Some(job);
        self.developer.outcome = None;
        cx.notify();
        true
    }

    fn finish_job(
        &mut self,
        outcome: Result<String, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.developer.running = None;
        self.developer.outcome = Some(match outcome {
            Ok(message) => JobOutcome {
                message: message.into(),
                is_failure: false,
            },
            Err(message) => JobOutcome {
                message: message.into(),
                is_failure: true,
            },
        });
        self.refresh_diagnostics(window, cx);
        cx.notify();
    }

    fn rebuild_reader_cache(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.start_job(Job::RebuildReaderCache, cx) {
            return;
        }
        let backend = self.backend.clone();
        let rebuild = cx
            .background_executor()
            .spawn(async move { backend.rebuild_email_ast_cache() });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = rebuild
                .await
                .map(|count| format!("Rebuilt {} cached messages", counted(count)))
                .map_err(|err| format!("Couldn't rebuild the cache: {err}"));
            this.update_in(cx, |this, window, cx| {
                update_readers(|reader, cx| reader.refresh_detail(cx), cx);
                this.finish_job(outcome, window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn clear_cache(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_developer_question(window, cx);
        if !self.start_job(Job::ClearCache, cx) {
            return;
        }
        let clear = TokioBridge::spawn(cx, self.backend.clear_local_sync_cache());
        cx.spawn_in(window, async move |this, cx| {
            let outcome = match clear.await {
                Ok(Ok(())) => Ok("Cleared the local cache. Pigeon is syncing again.".to_string()),
                Ok(Err(err)) => Err(err.message().to_string()),
                Err(err) => {
                    tracing::warn!(error = %err, "clearing the local cache did not finish");
                    Err("Couldn't clear the cache. Try again.".to_string())
                }
            };
            this.update_in(cx, |this, window, cx| {
                update_readers(|reader, cx| reader.reload_snapshot(cx), cx);
                this.finish_job(outcome, window, cx);
            })
            .ok();
        })
        .detach();
    }

    fn ask_developer(
        &mut self,
        question: DeveloperQuestion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.developer.running.is_none() {
            self.developer.question = Some(question);
            self.developer.question_focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Returns whether the question was open.
    pub(crate) fn cancel_developer_question(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let was_asking = self.developer.question.take().is_some();
        if was_asking {
            self.root_focus.focus(window, cx);
            cx.notify();
        }
        was_asking
    }

    /// Erases everything on this Mac. The main window can close Settings before the end, because
    /// it notices that the accounts are gone, so the rest does not depend on this window.
    fn reset_app_data(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_developer_question(window, cx);
        if !self.start_job(Job::Reset, cx) {
            return;
        }
        let backend = self.backend.clone();
        let reset = TokioBridge::spawn(cx, backend.reset_all_local_data());
        let settings = window.window_handle();
        cx.spawn(async move |this, cx| {
            let failure = match reset.await {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(err) => Some(err.to_string()),
            };
            let Some(failure) = failure else {
                cx.update(|cx| {
                    Preferences::reset(cx);
                    restart_from_onboarding(backend, cx);
                });
                return;
            };
            settings
                .update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| {
                        let outcome = Err(format!("Couldn't reset Pigeon: {failure}"));
                        this.finish_job(outcome, window, cx)
                    })
                    .ok();
                })
                .ok();
        })
        .detach();
    }

    fn render_push_mode(&self, account: &AccountTransportDiagnostic, cx: &App) -> gpui::Div {
        let colors = cx.noon().colors;
        let (selector, dot, label, color) = match account.push_mode {
            PushTransportMode::ImapIdleActive => ("push-idle", Dot::ok(), "Push", colors.ok.text),
            PushTransportMode::ImapIdleConnecting => (
                "push-connecting",
                Dot::warn(),
                "Connecting…",
                colors.warn.text,
            ),
            PushTransportMode::PollingFallback => {
                ("push-polling", Dot::muted(), "Polling", colors.text_2)
            }
        };
        div()
            .debug_selector(move || selector.to_string())
            .flex_shrink_0()
            .h(px(24.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(px(Radius::FULL))
            .border_1()
            .border_color(colors.border)
            .text_size(px(TypeScale::XS))
            .text_color(color)
            .child(dot.size(6.0))
            .child(label)
    }

    fn render_transport(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let transports = self
            .developer
            .diagnostics
            .as_ref()
            .map(|diagnostics| diagnostics.accounts.as_slice())
            .unwrap_or_default();
        let mut rows: Vec<AnyElement> = transports
            .iter()
            .enumerate()
            .map(|(index, transport)| {
                let mut accounts = self.accounts.iter();
                let email = accounts
                    .find(|account| account.id == transport.account_id)
                    .map_or("Unknown account".to_string(), |it| it.primary_email.clone());
                let state = match &transport.sync_state {
                    SyncState::Idle => "up to date",
                    SyncState::Syncing { .. } => "syncing",
                    SyncState::AuthRequired { .. } => "sign-in required",
                    SyncState::Error { .. } => "sync error",
                    SyncState::Backoff { .. } => "retrying soon",
                };
                let detail = match transport.push_mode {
                    PushTransportMode::ImapIdleActive => "New mail arrives at once",
                    PushTransportMode::ImapIdleConnecting => "Checking until push connects",
                    PushTransportMode::PollingFallback => "Checks on a timer",
                };
                SettingRow::new(email)
                    .description(format!(
                        "{} · {detail} · {state}",
                        provider_name(transport.provider)
                    ))
                    .control(self.render_push_mode(transport, cx))
                    .hairline_top(index > 0)
                    .into_any_element()
            })
            .collect();
        if rows.is_empty() {
            rows.push(
                div()
                    .py(px(14.0))
                    .text_color(colors.text_2)
                    .child(if self.developer.diagnostics.is_some() {
                        "No account is connected"
                    } else {
                        "Reading…"
                    })
                    .into_any_element(),
            );
        }
        self.render_card(rows, cx)
    }

    fn render_storage_numbers(
        &self,
        diagnostics: &DeveloperDiagnostics,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let numbers = [
            (
                "Database",
                "developer-database-size",
                human_size(diagnostics.sqlite_bytes),
            ),
            (
                "Message files and attachments",
                "developer-blobs-size",
                human_size(diagnostics.blobs_bytes),
            ),
            (
                "Messages downloaded",
                "developer-hydrated",
                format!(
                    "{} of {}",
                    counted(diagnostics.hydrated_messages),
                    counted(diagnostics.total_messages)
                ),
            ),
            (
                "Headers only",
                "developer-header-only",
                counted(diagnostics.header_only_messages),
            ),
            (
                "Changes waiting to upload",
                "developer-outbox",
                counted(diagnostics.pending_outbox_mutations),
            ),
            (
                "Version",
                "developer-version",
                diagnostics.app_version.clone(),
            ),
        ];
        let rows = numbers
            .into_iter()
            .enumerate()
            .map(|(index, (label, selector, value))| {
                let value = div()
                    .debug_selector(move || selector.to_string())
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .font_features(tabular_nums())
                    .child(value);
                SettingRow::new(label)
                    .control(value)
                    .hairline_top(index > 0)
                    .into_any_element()
            })
            .collect();
        self.render_card(rows, cx)
    }

    fn job_button(
        &self,
        id: &'static str,
        label: &'static str,
        job: Job,
        run: fn(&mut Self, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let running = self.developer.running;
        div().debug_selector(move || id.to_string()).child(
            Button::outline(id, label)
                .size(ButtonSize::Sm)
                .loading(running == Some(job))
                .disabled(running.is_some_and(|other| other != job))
                .tab_stop(true)
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, window, cx| run(this, window, cx)),
                ),
        )
    }

    fn render_maintenance(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let data_dir = self
            .developer
            .diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.data_dir.clone());
        let has_folder = data_dir.is_some();
        let open_folder = div()
            .debug_selector(|| "developer-open-folder".to_string())
            .child(
                Button::outline("developer-open-folder", "Show in Finder")
                    .size(ButtonSize::Sm)
                    .disabled(!has_folder)
                    .tab_stop(true)
                    .on_click(move |_, _, cx| {
                        if let Some(folder) = &data_dir {
                            reveal_in_finder(folder, cx);
                        }
                    }),
            );
        let rebuild = self.job_button(
            "developer-rebuild",
            "Rebuild",
            Job::RebuildReaderCache,
            Self::rebuild_reader_cache,
            cx,
        );
        let clear = self.job_button(
            "developer-clear-cache",
            "Clear…",
            Job::ClearCache,
            |this, window, cx| this.ask_developer(DeveloperQuestion::ClearCache, window, cx),
            cx,
        );
        let rows = vec![
            SettingRow::new("Data folder")
                .control(open_folder)
                .into_any_element(),
            SettingRow::new("Rebuild message cache")
                .control(rebuild)
                .hairline_top(true)
                .into_any_element(),
            SettingRow::new("Clear local cache")
                .description("Keeps your accounts and settings, then syncs everything again.")
                .control(clear)
                .hairline_top(true)
                .into_any_element(),
        ];
        let outcome = self.developer.outcome.clone().map(|outcome| {
            div()
                .debug_selector(|| "developer-outcome".to_string())
                .pt(px(8.0))
                .text_size(px(TypeScale::XS))
                .text_color(if outcome.is_failure {
                    colors.danger.text
                } else {
                    colors.ok.text
                })
                .child(outcome.message)
        });
        div().child(self.render_card(rows, cx)).children(outcome)
    }

    fn render_danger_zone(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let is_resetting = self.developer.running == Some(Job::Reset);
        let reset = div()
            .debug_selector(|| "developer-reset".to_string())
            .child(
                Button::danger("developer-reset", "Reset App Data…")
                    .size(ButtonSize::Sm)
                    .loading(is_resetting)
                    .tab_stop(true)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.ask_developer(DeveloperQuestion::Reset, window, cx)
                    })),
            );
        div()
            .px(px(16.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.danger.border)
            .child(SettingRow::new("Accounts, local mail, and settings").control(reset))
    }

    pub(crate) fn render_developer(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let refresh = div()
            .debug_selector(|| "developer-refresh".to_string())
            .child(
                Button::ghost("developer-refresh", "Refresh")
                    .size(ButtonSize::Xs)
                    .leading_icon(IconName::RefreshCw)
                    .loading(self.developer.reading.is_some())
                    .tab_stop(true)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.refresh_diagnostics(window, cx)
                    })),
            );
        let transport = div()
            .flex()
            .flex_col()
            .child(self.render_transport(cx))
            .child(div().pt(px(6.0)).flex().justify_end().child(refresh));
        let storage = self
            .developer
            .diagnostics
            .as_ref()
            .map(|diagnostics| self.render_storage_numbers(diagnostics, cx));
        let maintenance = self.render_maintenance(cx);
        let danger = self.render_danger_zone(cx);
        let folder = self
            .developer
            .diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.data_dir.as_ref())
            .map(|folder| {
                let shown = cx.try_global::<crate::env_file::PigeonEnv>().map_or_else(
                    || folder.display().to_string(),
                    |env| env.display_path(folder),
                );
                div()
                    .truncate()
                    .font_family(FontTokens::MONO_FAMILY)
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(shown)
            });
        div()
            .debug_selector(|| "developer-tab".to_string())
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_section("Sync status", transport, cx))
            .children(
                storage.map(|storage| self.render_section("Storage", storage, cx).children(folder)),
            )
            .child(self.render_section("Maintenance", maintenance, cx))
            .child(self.render_section("Reset", danger, cx))
            .into_any_element()
    }

    pub(crate) fn render_developer_question(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let question = self.developer.question?;
        let (title, consequence, action) = match question {
            DeveloperQuestion::ClearCache => (
                "Clear Local Cache?",
                CLEAR_CACHE_WARNING,
                "Clear Local Cache",
            ),
            DeveloperQuestion::Reset => ("Reset App Data?", RESET_WARNING, "Reset App Data"),
        };
        let selector = match question {
            DeveloperQuestion::ClearCache => "clear-cache-question",
            DeveloperQuestion::Reset => "reset-question",
        };
        let modal = div()
            .debug_selector(move || selector.to_string())
            .key_context(CTX_POPOVER)
            .track_focus(&self.developer.question_focus)
            .w_full()
            .flex()
            .justify_center()
            .child(
                ConfirmModal::new(title, consequence, action)
                    .destructive(true)
                    .on_confirm(cx.listener(
                        move |this, _: &ClickEvent, window, cx| match question {
                            DeveloperQuestion::ClearCache => this.clear_cache(window, cx),
                            DeveloperQuestion::Reset => this.reset_app_data(window, cx),
                        },
                    ))
                    .on_cancel(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.cancel_developer_question(window, cx);
                    })),
            );
        Some(
            ModalOverlay::new("developer-question-overlay")
                .on_dismiss(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.cancel_developer_question(window, cx);
                }))
                .child(modal)
                .into_deferred()
                .into_any_element(),
        )
    }
}
