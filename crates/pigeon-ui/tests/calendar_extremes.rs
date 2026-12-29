//! Events at the ends of the calendar, handed to the workspace by a backend that does not check.

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gpui::TestAppContext;
use pigeon_core::ical::Tz;
use pigeon_core::model::{
    Account, AccountId, CalendarId, Collection, ContactFrecency, DirtyEvent, EventId, MessageId,
    MutationId, SenderPreference, SyncState, ThreadId, ThreadSummary,
};
use pigeon_store::MailboxFolderCounts;
use pigeon_ui::calendar::CalendarViewMode;
use pigeon_ui::{
    BackendError, CalendarEventCardVm, ComposerDraftPayload, DraftSavedReceipt, LaunchOptions,
    MailUiBackend, PigeonWorkspace, SendQueuedReceipt, ThreadDetail, ThreadListQuery, UndoReceipt,
    WorkspaceMode,
};

/// A mailbox without mail, and a calendar with the given events.
struct OnlyEvents {
    tz: Tz,
    events: Vec<CalendarEventCardVm>,
}

fn no_mail<T>() -> Result<T, BackendError> {
    Err(BackendError::NotFound("no mail here".to_string()))
}

impl MailUiBackend for OnlyEvents {
    fn display_timezone(&self) -> Tz {
        self.tz
    }
    fn list_calendar_occurrences(
        &self,
        _: DateTime<Utc>,
        _: DateTime<Utc>,
        _: bool,
    ) -> Vec<CalendarEventCardVm> {
        self.events.clone()
    }
    fn accounts(&self) -> Vec<Account> {
        Vec::new()
    }
    fn collections(&self, _: Option<AccountId>) -> Vec<Collection> {
        Vec::new()
    }
    fn folder_counts(&self) -> MailboxFolderCounts {
        MailboxFolderCounts::default()
    }
    fn list_threads(&self, _: &ThreadListQuery) -> Vec<ThreadSummary> {
        Vec::new()
    }
    fn load_thread_detail(&self, _: ThreadId) -> Option<ThreadDetail> {
        None
    }
    fn set_thread_done(&self, _: ThreadId, _: bool) -> Result<UndoReceipt, BackendError> {
        no_mail()
    }
    fn set_thread_pinned(&self, _: ThreadId, _: bool) -> Result<UndoReceipt, BackendError> {
        no_mail()
    }
    fn set_thread_starred(&self, _: ThreadId, _: bool) -> Result<UndoReceipt, BackendError> {
        no_mail()
    }
    fn set_thread_unread(&self, _: ThreadId, _: bool) -> Result<UndoReceipt, BackendError> {
        no_mail()
    }
    fn snooze_thread(&self, _: ThreadId, _: DateTime<Utc>) -> Result<UndoReceipt, BackendError> {
        no_mail()
    }
    fn set_thread_muted(&self, _: ThreadId, _: bool) -> Result<UndoReceipt, BackendError> {
        no_mail()
    }
    fn trash_thread(&self, _: ThreadId) -> Result<UndoReceipt, BackendError> {
        no_mail()
    }
    fn undo_mutation(&self, _: &UndoReceipt) -> Result<(), BackendError> {
        no_mail()
    }
    fn search_contacts(&self, _: &str, _: usize) -> Vec<ContactFrecency> {
        Vec::new()
    }
    fn save_draft(&self, _: ComposerDraftPayload) -> Result<DraftSavedReceipt, BackendError> {
        no_mail()
    }
    fn delete_draft(&self, _: AccountId, _: MessageId) -> Result<(), BackendError> {
        no_mail()
    }
    fn enqueue_send(
        &self,
        _: ComposerDraftPayload,
        _: Option<u16>,
    ) -> Result<SendQueuedReceipt, BackendError> {
        no_mail()
    }
    fn cancel_undo_send(&self, _: MutationId) -> Result<bool, BackendError> {
        no_mail()
    }
    fn flush_due_sends(&self) -> Result<usize, BackendError> {
        Ok(0)
    }
    fn has_pending_hold_sends(&self) -> bool {
        false
    }
    fn flush_all_holds_on_quit(&self) -> Result<usize, BackendError> {
        Ok(0)
    }
    fn sender_preference(&self, sender: &str) -> SenderPreference {
        SenderPreference {
            sender_email_or_domain: sender.to_string(),
            prefer_original_html: false,
            allow_remote_images: false,
            updated_at: Utc::now(),
        }
    }
    fn set_sender_preference(&self, _: SenderPreference) -> Result<(), BackendError> {
        Ok(())
    }
    fn trigger_sync(&self, _: Option<AccountId>) -> Result<(), BackendError> {
        Ok(())
    }
    fn sync_states(&self) -> HashMap<AccountId, SyncState> {
        HashMap::new()
    }
    fn subscribe_dirty(&self) -> async_channel::Receiver<DirtyEvent> {
        async_channel::bounded(1).1
    }
}

fn event(
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    is_all_day: bool,
) -> CalendarEventCardVm {
    CalendarEventCardVm {
        event_id: EventId::new_v7(),
        calendar_id: CalendarId::new_v7(),
        account_id: AccountId::new_v7(),
        ical_uid: "endless@example.com".to_string(),
        recurrence_id_utc: None,
        remote_id_or_href: String::new(),
        remote_etag: None,
        summary: "Endless".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc,
        end_utc,
        is_all_day,
        calendar_color_hex: 0x3b82f6,
        calendar_name: "Work".to_string(),
        is_writable: true,
        is_recurring: false,
        rrule_text: None,
        sequence: 0,
        organizer: None,
        self_rsvp: None,
        attendees: Vec::new(),
    }
}

#[gpui::test]
fn events_at_the_ends_of_time_are_drawn_in_every_time_zone(cx: &mut TestAppContext) {
    let (first, last) = (DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC);
    let now = Utc::now();
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    for tz in [Tz::Asia__Seoul, Tz::Pacific__Kiritimati, Tz::Etc__GMTPlus12] {
        let events = [(now, last), (first, now), (first, last), (last, first)]
            .into_iter()
            .flat_map(|(start, end)| [false, true].map(|all_day| event(start, end, all_day)))
            .collect();
        let backend = Arc::new(OnlyEvents { tz, events });
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            let options = LaunchOptions {
                initial_mode: WorkspaceMode::Calendar,
                open_my_day: true,
                ..LaunchOptions::default()
            };
            PigeonWorkspace::new(backend, options, window, cx)
        });
        cx.run_until_parked();
        for (key, view) in [
            ("1", CalendarViewMode::Day),
            ("2", CalendarViewMode::WorkWeek),
            ("3", CalendarViewMode::Week),
            ("4", CalendarViewMode::Month),
        ] {
            cx.simulate_keystrokes(key);
            cx.run_until_parked();
            workspace.read_with(cx, |ws, _| {
                assert_eq!(ws.calendar().view, view, "{tz}");
                assert!(!ws.calendar().events().is_empty(), "{tz}, {view:?}");
            });
        }
    }
}
