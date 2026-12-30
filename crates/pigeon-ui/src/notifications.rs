use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use futures::future::{Either, select};
use gpui::{App, AppContext, AsyncApp, Context, Entity, Global, Subscription, Task, WeakEntity};
use pigeon_core::model::{DirtyEvent, EventId, Message, MessageId, ThreadId, ThreadSummary};

use crate::account_identity::person_label;
use crate::bridge::{MailUiBackend, ThreadListQuery};
use crate::event_reminders::EventReminders;
use crate::notification_toast::{retract_toasts, show_notification_toast};
use crate::preferences::{NotificationStyle, PreferenceStore, Preferences};
use crate::reminders::{
    REMINDER_HORIZON, REMINDER_LOOKBACK, Reminder, ReminderSchedule, reminder_summary,
};
use crate::windows::show_notification_target;

const MAIL_TAG: &str = "mail-thread";
const SNOOZE_TAG: &str = "snooze";
const EVENT_TAG: &str = "meeting";
/// The longest wait before the clock is read again, because a timer does not count sleep.
const CLOCK_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// How often events that came closer are added to the plan.
const REPLAN_INTERVAL: Duration = Duration::hours(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailNotificationCandidate {
    pub message_id: MessageId,
    pub thread_id: ThreadId,
    pub sender_display: String,
    pub subject: String,
    pub snippet: String,
    pub received_at: DateTime<Utc>,
    pub in_inbox: bool,
    pub is_done_archived: bool,
    pub in_trash_only: bool,
    pub is_muted: bool,
    pub is_unread: bool,
    pub is_snoozed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopNotification {
    NewActiveMail {
        tag: String,
        title: String,
        subtitle: String,
        body: String,
        thread_id: ThreadId,
        message_id: MessageId,
    },
    SnoozeEnded {
        tag: String,
        title: String,
        subtitle: String,
        body: String,
        thread_id: ThreadId,
    },
    UpcomingMeeting {
        tag: String,
        title: String,
        subtitle: String,
        body: String,
        event_id: EventId,
        start_utc: DateTime<Utc>,
        conference_url: Option<String>,
    },
}

/// Names a conversation to the system, which groups its notifications by this.
pub fn mail_thread_identifier(thread_id: ThreadId) -> String {
    format!("mail-thread:{thread_id}")
}

impl DesktopNotification {
    /// The conversation that a notification is about.
    pub fn thread_id(&self) -> Option<ThreadId> {
        match self {
            Self::NewActiveMail { thread_id, .. } | Self::SnoozeEnded { thread_id, .. } => {
                Some(*thread_id)
            }
            Self::UpcomingMeeting { .. } => None,
        }
    }

    pub fn tag(&self) -> &str {
        match self {
            Self::NewActiveMail { tag, .. }
            | Self::SnoozeEnded { tag, .. }
            | Self::UpcomingMeeting { tag, .. } => tag,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::NewActiveMail { title, .. }
            | Self::SnoozeEnded { title, .. }
            | Self::UpcomingMeeting { title, .. } => title,
        }
    }

    pub fn subtitle(&self) -> &str {
        match self {
            Self::NewActiveMail { subtitle, .. }
            | Self::SnoozeEnded { subtitle, .. }
            | Self::UpcomingMeeting { subtitle, .. } => subtitle,
        }
    }

    pub fn body(&self) -> &str {
        match self {
            Self::NewActiveMail { body, .. }
            | Self::SnoozeEnded { body, .. }
            | Self::UpcomingMeeting { body, .. } => body,
        }
    }

    pub fn thread_identifier(&self) -> String {
        match self {
            Self::NewActiveMail { thread_id, .. } | Self::SnoozeEnded { thread_id, .. } => {
                mail_thread_identifier(*thread_id)
            }
            Self::UpcomingMeeting { event_id, .. } => format!("calendar-event:{event_id}"),
        }
    }
}

fn subject_or_placeholder(subject: &str) -> String {
    if subject.trim().is_empty() {
        "(no subject)".to_string()
    } else {
        subject.to_string()
    }
}

/// What a click on a notification opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotificationTarget {
    Thread(ThreadId),
    /// One occurrence of an event, named by when it starts.
    Event {
        event_id: EventId,
        start_utc: DateTime<Utc>,
    },
}

impl NotificationTarget {
    pub(crate) fn of(notification: &DesktopNotification) -> Self {
        match notification {
            DesktopNotification::NewActiveMail { thread_id, .. }
            | DesktopNotification::SnoozeEnded { thread_id, .. } => Self::Thread(*thread_id),
            DesktopNotification::UpcomingMeeting {
                event_id,
                start_utc,
                ..
            } => Self::Event {
                event_id: *event_id,
                start_utc: *start_utc,
            },
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        let (kind, rest) = tag.split_once(':')?;
        let (id, time) = rest.split_once(':')?;
        match kind {
            MAIL_TAG | SNOOZE_TAG => id.parse().ok().map(Self::Thread),
            EVENT_TAG => Some(Self::Event {
                event_id: id.parse().ok()?,
                start_utc: DateTime::from_timestamp_millis(time.parse().ok()?)?,
            }),
            _ => None,
        }
    }
}

pub trait NotificationSink: Send + Sync + 'static {
    /// After an error the notification appears as a toast. Runs away from the main thread, and may
    /// wait for the system to answer.
    fn deliver(&self, notification: &DesktopNotification, plays_sound: bool) -> Result<(), String>;
    /// Takes back every notification about these conversations. Runs where [`Self::deliver`] does,
    /// and never while that still works.
    fn retract(&self, _threads: &[ThreadId]) {}
    /// Asks macOS for permission, so the first notification is not lost to the question itself.
    fn request_permission(&self) {}
    fn set_dock_badge(&self, _label: Option<&str>) {}
    /// Plays the sound of a notification that Notification Center does not show.
    fn play_sound(&self) {}
}

pub struct NotificationHost {
    sink: Arc<dyn NotificationSink>,
}

impl Global for NotificationHost {}

impl NotificationHost {
    pub fn configure(sink: Arc<dyn NotificationSink>, cx: &mut App) {
        cx.set_global(Self { sink });
    }

    fn sink(cx: &App) -> Option<Arc<dyn NotificationSink>> {
        cx.try_global::<Self>().map(|host| host.sink.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NotificationSettings {
    mail: bool,
    calendar: bool,
    badge: bool,
    sound: bool,
    style: NotificationStyle,
    default_lead: Option<Duration>,
    event_reminders: EventReminders,
}

impl NotificationSettings {
    fn read(cx: &App) -> Self {
        let preferences = Preferences::global(cx);
        Self {
            mail: preferences.enable_mail_notifications,
            calendar: preferences.enable_calendar_notifications,
            badge: preferences.show_dock_badge,
            sound: preferences.play_notification_sound,
            style: preferences.notification_style,
            default_lead: preferences
                .default_reminder_mins
                .map(|minutes| Duration::minutes(i64::from(minutes))),
            event_reminders: preferences.event_reminders.clone(),
        }
    }
}

/// What has to be looked at again.
#[derive(Debug, Default)]
struct Changes {
    has_mail: bool,
    has_events: bool,
    woken: Vec<ThreadId>,
    /// The conversations that the changes name.
    threads: HashSet<ThreadId>,
}

impl Changes {
    fn everything() -> Self {
        Self {
            has_mail: true,
            has_events: true,
            ..Self::default()
        }
    }

    fn add(&mut self, event: DirtyEvent) {
        match event {
            DirtyEvent::ThreadsChanged { thread_ids, .. } => {
                self.has_mail = true;
                self.threads.extend(thread_ids);
            }
            DirtyEvent::MessagesChanged { thread_id, .. } => {
                self.has_mail = true;
                self.threads.insert(thread_id);
            }
            DirtyEvent::MutationRolledBack { .. } => self.has_mail = true,
            DirtyEvent::SnoozesEnded { thread_ids, .. } => {
                self.has_mail = true;
                self.woken.extend(thread_ids);
            }
            DirtyEvent::CalendarChanged { .. } => self.has_events = true,
            DirtyEvent::CollectionsChanged { .. } => {
                self.has_mail = true;
                self.has_events = true;
            }
            DirtyEvent::SyncStatusChanged { .. } => {}
        }
    }
}

#[derive(Debug, Default)]
struct Findings {
    has_accounts: bool,
    /// The new label of the Dock badge, when it changed.
    badge: Option<Option<String>>,
    /// Conversations that need no notification any more.
    settled: Vec<ThreadId>,
    alerts: Vec<DesktopNotification>,
    reminded_at: Option<DateTime<Utc>>,
}

/// Compares the mailbox and the calendars with what it saw before. It reads the database, so it
/// runs away from the main thread.
struct Watcher {
    backend: Arc<dyn MailUiBackend>,
    coordinator: NotificationCoordinator,
    reminders: ReminderSchedule,
    planned_at: Option<DateTime<Utc>>,
    badge: Option<String>,
    /// The conversations with a notification, and whether they had unread mail then. Snoozed mail
    /// that comes back was often read before.
    announced: HashMap<ThreadId, bool>,
}

impl Watcher {
    fn look(
        &mut self,
        changes: Changes,
        settings: &NotificationSettings,
        now: DateTime<Utc>,
    ) -> Findings {
        let mut findings = Findings {
            has_accounts: !self.backend.accounts().is_empty(),
            ..Findings::default()
        };
        if changes.has_mail {
            findings.badge = self.new_badge(settings.badge);
            // Changes count as seen even while notifications are off, so turning them on stays
            // quiet.
            let threads = self.backend.list_threads(&ThreadListQuery::default());
            findings.settled = self.settled_threads(&changes, &threads);
            let alerts = self.new_mail(changes.woken, &threads, now);
            if settings.mail {
                self.note_announced(&alerts, &threads);
                findings.alerts.extend(alerts);
            }
        }

        let mut due = self.reminders.take_due(now);
        let is_plan_old = self
            .planned_at
            .is_none_or(|planned_at| now - planned_at >= REPLAN_INTERVAL);
        if changes.has_events || is_plan_old {
            self.plan_reminders(settings, now);
            due.extend(self.reminders.take_due(now));
        }
        findings.reminded_at = due.iter().map(|reminder| reminder.at).max();
        if settings.calendar && !due.is_empty() {
            let tz = self.backend.display_timezone();
            let alerts = due.iter().map(|reminder| event_alert(reminder, now, tz));
            findings.alerts.extend(alerts);
        }
        findings
    }

    fn new_badge(&mut self, is_enabled: bool) -> Option<Option<String>> {
        let badge = is_enabled
            .then(|| self.backend.unread_inbox_count())
            .filter(|unread| *unread > 0)
            .map(|unread| unread.to_string());
        (badge != self.badge).then(|| {
            self.badge = badge.clone();
            badge
        })
    }

    /// The changed conversations that were read, or left the inbox, here or on another device. An
    /// earlier launch can have announced them, so all of them count.
    fn settled_threads(&mut self, changes: &Changes, inbox: &[ThreadSummary]) -> Vec<ThreadId> {
        let inbox: HashMap<ThreadId, &ThreadSummary> =
            inbox.iter().map(|thread| (thread.id, thread)).collect();
        let known = self.announced.keys();
        let candidates: HashSet<ThreadId> = known.chain(&changes.threads).copied().collect();
        let settled: Vec<ThreadId> = candidates
            .into_iter()
            .filter(|id| !changes.woken.contains(id))
            .filter(|id| {
                let announced = self.announced.get(id).copied();
                let is_settled = |thread: &ThreadSummary| {
                    !thread.is_active() || (announced != Some(false) && thread.unread_count == 0)
                };
                match inbox.get(id) {
                    Some(thread) => is_settled(thread),
                    // A long inbox is listed only in part.
                    None => {
                        let thread = self.backend.thread_summary(*id);
                        thread.is_none_or(|thread| is_settled(&thread))
                    }
                }
            })
            .collect();
        for id in &settled {
            self.announced.remove(id);
        }
        settled
    }

    fn note_announced(&mut self, alerts: &[DesktopNotification], inbox: &[ThreadSummary]) {
        for id in alerts.iter().filter_map(DesktopNotification::thread_id) {
            let thread = self.summary_of(id, inbox);
            let has_unread = thread.is_some_and(|thread| thread.unread_count > 0);
            self.announced.insert(id, has_unread);
        }
    }

    /// `inbox` is only the newest part of a long inbox.
    fn summary_of(&self, id: ThreadId, inbox: &[ThreadSummary]) -> Option<ThreadSummary> {
        let mut inbox = inbox.iter();
        let listed = inbox.find(|thread| thread.id == id).cloned();
        listed.or_else(|| self.backend.thread_summary(id))
    }

    fn new_mail(
        &mut self,
        woken: Vec<ThreadId>,
        threads: &[ThreadSummary],
        now: DateTime<Utc>,
    ) -> Vec<DesktopNotification> {
        let back: Vec<ThreadSummary> = woken
            .into_iter()
            .filter_map(|id| self.summary_of(id, threads))
            .filter(|thread| thread.is_active() && !thread.is_muted)
            .collect();
        self.coordinator.mark_seen(&back);
        let mut alerts: Vec<DesktopNotification> = back
            .iter()
            .map(|thread| self.snooze_alert(thread, now))
            .collect();
        let arrivals = self.coordinator.evaluate_thread_snapshot(threads);
        alerts.extend(
            arrivals
                .into_iter()
                .filter_map(|alert| self.name_newest_sender(alert)),
        );
        alerts
    }

    fn newest_message(&self, thread_id: ThreadId) -> Option<Message> {
        let detail = self.backend.load_thread_detail(thread_id)?;
        detail
            .messages
            .into_iter()
            .map(|detail| detail.message)
            .max_by_key(|message| message.sent_at)
    }

    fn snooze_alert(&self, thread: &ThreadSummary, now: DateTime<Utc>) -> DesktopNotification {
        let sender = self
            .newest_message(thread.id)
            .and_then(|message| message.from.into_iter().next())
            .or_else(|| thread.participants_preview.first().cloned());
        DesktopNotification::SnoozeEnded {
            tag: format!("{SNOOZE_TAG}:{}:{}", thread.id, now.timestamp_millis()),
            title: sender.map_or_else(
                || "Snoozed mail".to_string(),
                |sender| person_label(&sender),
            ),
            subtitle: subject_or_placeholder(&thread.subject),
            body: "Back in your inbox".to_string(),
            thread_id: thread.id,
        }
    }

    /// A thread summary lists the person who started the thread first, who may be the user. Drops
    /// the alert when the newest message is already read, such as a reply sent from another device.
    fn name_newest_sender(&self, alert: DesktopNotification) -> Option<DesktopNotification> {
        let DesktopNotification::NewActiveMail {
            tag,
            title,
            subtitle,
            body,
            thread_id,
            message_id,
        } = alert
        else {
            return Some(alert);
        };
        let (title, message_id) = match self.newest_message(thread_id) {
            Some(message) if !message.is_unread => return None,
            Some(message) => (message.from.first().map_or(title, person_label), message.id),
            None => (title, message_id),
        };
        Some(DesktopNotification::NewActiveMail {
            tag,
            title,
            subtitle: subject_or_placeholder(&subtitle),
            body,
            thread_id,
            message_id,
        })
    }

    fn plan_reminders(&mut self, settings: &NotificationSettings, now: DateTime<Utc>) {
        self.planned_at = Some(now);
        let occurrences = self
            .backend
            .list_occurrence_alarms(now - REMINDER_LOOKBACK, now + REMINDER_HORIZON);
        let tz = self.backend.display_timezone();
        let occurrences = settings.event_reminders.apply(occurrences);
        self.reminders
            .plan(occurrences, settings.default_lead, tz, now);
    }

    fn next_check(&self, now: DateTime<Utc>) -> std::time::Duration {
        self.reminders
            .next_at()
            .and_then(|at| (at - now).to_std().ok())
            .map_or(CLOCK_CHECK_INTERVAL, |wait| wait.min(CLOCK_CHECK_INTERVAL))
    }
}

fn event_alert(
    reminder: &Reminder,
    now: DateTime<Utc>,
    tz: pigeon_core::ical::Tz,
) -> DesktopNotification {
    let event = &reminder.event;
    let place = event
        .conference_url
        .clone()
        .or_else(|| event.location.clone());
    DesktopNotification::UpcomingMeeting {
        tag: format!(
            "{EVENT_TAG}:{}:{}",
            event.event_id,
            event.start_utc.timestamp_millis()
        ),
        title: event.summary.clone(),
        subtitle: reminder_summary(reminder, now, tz),
        body: place.unwrap_or_else(|| event.calendar_name.clone()),
        event_id: event.event_id,
        start_utc: event.start_utc,
        conference_url: event.conference_url.clone(),
    }
}

/// Watches the backend and turns what it finds into notifications and the Dock badge. Runs from
/// launch to quit, with or without an open window.
pub struct NotificationManager {
    asked_permission: bool,
    seen_settings: NotificationSettings,
    settings_changed: async_channel::Sender<()>,
    orders: async_channel::Sender<Order>,
    /// The conversations of every [`Order::Retract`] that still waits, once for each of them.
    retracting: Vec<ThreadId>,
    _orders: Task<()>,
    _preferences: Subscription,
    _watch: Task<()>,
}

/// What the system has to do, one after the other. A notification that is still on its way could
/// not be taken back.
enum Order {
    Retract(Vec<ThreadId>),
    Deliver {
        alerts: Vec<DesktopNotification>,
        plays_sound: bool,
        has_toast: bool,
    },
}

struct RunningNotificationManager(Entity<NotificationManager>);

impl Global for RunningNotificationManager {}

impl NotificationManager {
    pub fn start(backend: Arc<dyn MailUiBackend>, cx: &mut App) {
        let manager = cx.new(|cx| Self::new(backend, cx));
        cx.set_global(RunningNotificationManager(manager));
        cx.on_system_notification_response(|response, cx| {
            let Some(target) = NotificationTarget::from_tag(&response.tag) else {
                return;
            };
            // GPUI does not apply effects queued in this callback until its next update.
            cx.spawn(async move |cx| cx.update(|cx| show_notification_target(target, cx)))
                .detach();
        });
    }

    fn new(backend: Arc<dyn MailUiBackend>, cx: &mut Context<Self>) -> Self {
        let mut coordinator = NotificationCoordinator::new(Utc::now());
        let dirty = backend.subscribe_dirty();
        coordinator.seed_bootstrap_threads(&backend.list_threads(&ThreadListQuery::default()));
        let last_reminder = Preferences::global(cx).last_reminder_at;
        let watcher = Watcher {
            backend,
            coordinator,
            reminders: ReminderSchedule::resuming_after(last_reminder),
            planned_at: None,
            badge: None,
            announced: HashMap::new(),
        };

        let (settings_changed, settings_changes) = async_channel::bounded(1);
        let (orders, incoming) = async_channel::unbounded();
        Self {
            asked_permission: false,
            seen_settings: NotificationSettings::read(cx),
            settings_changed,
            orders,
            retracting: Vec::new(),
            _orders: cx.spawn(async move |this, cx| {
                while let Ok(order) = incoming.recv().await {
                    Self::carry_out(order, &this, cx).await;
                }
            }),
            _preferences: cx.observe_global::<PreferenceStore>(Self::on_preferences_change),
            _watch: Self::watch(watcher, dirty, settings_changes, cx),
        }
    }

    fn watch(
        mut watcher: Watcher,
        dirty: async_channel::Receiver<DirtyEvent>,
        settings_changes: async_channel::Receiver<()>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut changes = Changes::everything();
            loop {
                let Ok(settings) = this.update(cx, |_, cx| NotificationSettings::read(cx)) else {
                    return;
                };
                let look = cx.background_executor().spawn(async move {
                    let findings = watcher.look(changes, &settings, Utc::now());
                    (watcher, findings, settings)
                });
                let (looked, findings, settings) = look.await;
                watcher = looked;
                let shown = this.update(cx, |this, cx| this.show(findings, &settings, cx));
                if shown.is_err() {
                    return;
                }

                let wait = watcher.next_check(Utc::now());
                let timer = cx.background_executor().timer(wait);
                let changed = Box::pin(async {
                    let settings_change = Box::pin(settings_changes.recv());
                    match select(Box::pin(dirty.recv()), settings_change).await {
                        Either::Left((event, _)) => event.ok(),
                        Either::Right(_) => None,
                    }
                });
                changes = match select(changed, Box::pin(timer)).await {
                    Either::Left((Some(event), _)) => {
                        let mut changes = Changes::default();
                        changes.add(event);
                        while let Ok(event) = dirty.try_recv() {
                            changes.add(event);
                        }
                        changes
                    }
                    Either::Left((None, _)) if dirty.is_closed() => return,
                    Either::Left((None, _)) => Changes::everything(),
                    Either::Right(_) => Changes::default(),
                };
            }
        })
    }

    /// Preferences also change on every key typed into a signature.
    fn on_preferences_change(&mut self, cx: &mut Context<Self>) {
        let settings = NotificationSettings::read(cx);
        if settings != self.seen_settings {
            self.seen_settings = settings;
            let _ = self.settings_changed.try_send(());
        }
    }

    fn show(
        &mut self,
        findings: Findings,
        settings: &NotificationSettings,
        cx: &mut Context<Self>,
    ) {
        if let Some(reminded_at) = findings.reminded_at {
            Preferences::update(cx, |preferences| {
                preferences.last_reminder_at = preferences.last_reminder_at.max(Some(reminded_at));
            });
        }
        let Some(sink) = NotificationHost::sink(cx) else {
            return;
        };
        if let Some(badge) = findings.badge {
            sink.set_dock_badge(badge.as_deref());
        }
        self.retract(findings.settled, cx);
        if !findings.has_accounts || !(settings.mail || settings.calendar) {
            return;
        }
        let style = settings.style;
        if style.uses_notification_center() && !self.asked_permission {
            self.asked_permission = true;
            sink.request_permission();
        }
        if settings.sound && !style.uses_notification_center() && !findings.alerts.is_empty() {
            sink.play_sound();
        }
        if style.shows_toast() {
            for alert in &findings.alerts {
                show_notification_toast(alert.clone(), cx);
            }
        }
        if style.uses_notification_center() {
            self.order(Order::Deliver {
                alerts: findings.alerts,
                plays_sound: settings.sound,
                has_toast: style.shows_toast(),
            });
        }
    }

    /// The user opened this conversation, so nothing has to point to it any more. It can have been
    /// read before, as snoozed mail that came back often was.
    pub(crate) fn conversation_opened(thread_id: ThreadId, cx: &mut App) {
        let running = cx.try_global::<RunningNotificationManager>();
        if let Some(manager) = running.map(|running| running.0.clone()) {
            manager.update(cx, |this, cx| this.retract(vec![thread_id], cx));
        }
    }

    fn retract(&mut self, threads: Vec<ThreadId>, cx: &mut Context<Self>) {
        if threads.is_empty() {
            return;
        }
        retract_toasts(&threads, cx);
        self.retracting.extend(&threads);
        self.order(Order::Retract(threads));
    }

    fn note_retracted(&mut self, threads: &[ThreadId]) {
        for thread_id in threads {
            if let Some(place) = self.retracting.iter().position(|it| it == thread_id) {
                self.retracting.swap_remove(place);
            }
        }
    }

    /// Whether the conversation was settled while a notification about it was on its way.
    fn is_settled(&self, alert: &DesktopNotification) -> bool {
        let thread_id = alert.thread_id();
        thread_id.is_some_and(|id| self.retracting.contains(&id))
    }

    fn order(&self, order: Order) {
        // The channel only closes together with the manager.
        let _ = self.orders.try_send(order);
    }

    async fn carry_out(order: Order, this: &WeakEntity<Self>, cx: &mut AsyncApp) {
        let Some(sink) = cx.update(|cx| NotificationHost::sink(cx)) else {
            return;
        };
        let executor = cx.background_executor().clone();
        let (alerts, plays_sound, has_toast) = match order {
            Order::Retract(threads) => {
                let retracted = executor.spawn(async move {
                    sink.retract(&threads);
                    threads
                });
                let retracted = retracted.await;
                this.update(cx, |this, _| this.note_retracted(&retracted))
                    .ok();
                return;
            }
            Order::Deliver {
                alerts,
                plays_sound,
                has_toast,
            } => (alerts, plays_sound, has_toast),
        };
        for alert in alerts {
            let sink = sink.clone();
            let (alert, delivered) = executor
                .spawn(async move {
                    let delivered = sink.deliver(&alert, plays_sound);
                    (alert, delivered)
                })
                .await;
            let Err(err) = delivered else {
                continue;
            };
            tracing::warn!(error = %err, "could not deliver a notification");
            if !has_toast {
                this.update(cx, |this, cx| {
                    if !this.is_settled(&alert) {
                        show_notification_toast(alert, cx);
                    }
                })
                .ok();
            }
        }
    }
}

/// Tells new mail from mail that was already there.
#[derive(Debug)]
pub struct NotificationCoordinator {
    startup_at: DateTime<Utc>,
    bootstrapped: bool,
    seen_message_ids: HashSet<MessageId>,
    seen_thread_versions: HashMap<ThreadId, (DateTime<Utc>, u32)>,
}

impl NotificationCoordinator {
    pub fn new(startup_at: DateTime<Utc>) -> Self {
        Self {
            startup_at,
            bootstrapped: false,
            seen_message_ids: HashSet::new(),
            seen_thread_versions: HashMap::new(),
        }
    }

    pub fn startup_at(&self) -> DateTime<Utc> {
        self.startup_at
    }

    pub fn is_bootstrapped(&self) -> bool {
        self.bootstrapped
    }

    pub fn seed_bootstrap_messages(&mut self, message_ids: &[MessageId]) -> usize {
        for id in message_ids {
            self.seen_message_ids.insert(*id);
        }
        self.bootstrapped = true;
        0
    }

    pub fn seed_bootstrap_threads(&mut self, threads: &[ThreadSummary]) -> usize {
        self.mark_seen(threads);
        self.bootstrapped = true;
        0
    }

    fn mark_seen(&mut self, threads: &[ThreadSummary]) {
        for thread in threads {
            self.seen_thread_versions
                .insert(thread.id, (thread.last_message_at, thread.message_count));
        }
    }

    pub fn evaluate_mail_arrivals(
        &mut self,
        candidates: &[MailNotificationCandidate],
    ) -> Vec<DesktopNotification> {
        if !self.bootstrapped {
            for candidate in candidates {
                self.seen_message_ids.insert(candidate.message_id);
            }
            return Vec::new();
        }

        let mut emitted = Vec::new();
        for candidate in candidates {
            if !self.seen_message_ids.insert(candidate.message_id) {
                continue;
            }
            if candidate.received_at < self.startup_at {
                continue;
            }
            if candidate.is_muted
                || !candidate.in_inbox
                || candidate.is_done_archived
                || candidate.in_trash_only
                || candidate.is_snoozed
                || !candidate.is_unread
            {
                continue;
            }

            emitted.push(DesktopNotification::NewActiveMail {
                tag: format!("mail-msg:{}", candidate.message_id),
                title: candidate.sender_display.clone(),
                subtitle: subject_or_placeholder(&candidate.subject),
                body: candidate.snippet.clone(),
                thread_id: candidate.thread_id,
                message_id: candidate.message_id,
            });
        }
        emitted
    }

    pub fn evaluate_thread_snapshot(
        &mut self,
        threads: &[ThreadSummary],
    ) -> Vec<DesktopNotification> {
        if !self.bootstrapped {
            self.seed_bootstrap_threads(threads);
            return Vec::new();
        }

        let mut emitted = Vec::new();
        for thread in threads {
            let version = (thread.last_message_at, thread.message_count);
            let is_new_activity = match self.seen_thread_versions.get(&thread.id) {
                Some(&(prev_ts, prev_count)) => {
                    thread.last_message_at > prev_ts || thread.message_count > prev_count
                }
                None => true,
            };
            self.seen_thread_versions.insert(thread.id, version);

            if !is_new_activity || thread.last_message_at < self.startup_at {
                continue;
            }
            if thread.is_muted
                || !thread.is_active()
                || thread.is_done_archived
                || thread.in_trash_only
                || thread.unread_count == 0
            {
                continue;
            }

            let sender_display = thread
                .participants_preview
                .first()
                .map(person_label)
                .unwrap_or_else(|| "New message".to_string());

            emitted.push(DesktopNotification::NewActiveMail {
                tag: format!(
                    "{MAIL_TAG}:{}:{}",
                    thread.id,
                    thread.last_message_at.timestamp_millis()
                ),
                title: sender_display,
                subtitle: subject_or_placeholder(&thread.subject),
                body: thread.snippet.clone(),
                thread_id: thread.id,
                message_id: MessageId::from_uuid(thread.id.as_uuid()),
            });
        }
        emitted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_names_the_thread_or_the_occurrence_it_was_made_for() {
        let thread_id = ThreadId::new_v7();
        let event_id = EventId::new_v7();
        let start_utc = DateTime::from_timestamp_millis(1_790_000_000_000).expect("a time");
        let cases = [
            (
                format!("mail-thread:{thread_id}:17"),
                Some(NotificationTarget::Thread(thread_id)),
            ),
            (
                format!("snooze:{thread_id}:17"),
                Some(NotificationTarget::Thread(thread_id)),
            ),
            (
                format!("meeting:{event_id}:1790000000000"),
                Some(NotificationTarget::Event {
                    event_id,
                    start_utc,
                }),
            ),
            (format!("meeting:{event_id}:soon"), None),
            ("mail-thread:not-an-id:17".to_string(), None),
            ("update:1.0.1:0".to_string(), None),
            (String::new(), None),
        ];
        for (tag, expected) in cases {
            assert_eq!(NotificationTarget::from_tag(&tag), expected, "{tag}");
        }
    }
}
