#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "linux", all(test, unix)))]
use std::{
    process::Child,
    time::{Duration, Instant},
};

use pigeon_core::model::ThreadId;
#[cfg(target_os = "macos")]
use pigeon_ui::notifications::mail_thread_identifier;
use pigeon_ui::notifications::{DesktopNotification, NotificationSink};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationDeliveryOutcome {
    #[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
    DeliveredNative,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    SkippedUnbundled,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    DelegatedToToast,
}

#[cfg(any(target_os = "linux", test))]
fn escape_notify_send_markup(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(any(target_os = "linux", test))]
fn desktop_notification_summary_and_body(notification: &DesktopNotification) -> (String, String) {
    let title = notification.title().trim();
    let subtitle = notification.subtitle().trim();
    let summary = if subtitle.is_empty() {
        title.to_string()
    } else {
        format!("{title} — {subtitle}")
    };
    (
        escape_notify_send_markup(&summary),
        escape_notify_send_markup(notification.body()),
    )
}

/// How long `notify-send` may take. It ends at once, unless the session bus does not answer.
#[cfg(target_os = "linux")]
const NOTIFY_SEND_PATIENCE: Duration = Duration::from_secs(5);

/// The conversations whose notifications the desktop still shows, by the numbers it gave them.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
struct ShownNotifications(std::collections::HashMap<ThreadId, Vec<u32>>);

#[cfg(any(target_os = "linux", test))]
impl ShownNotifications {
    /// `printed` is what `notify-send --print-id` wrote.
    fn note(&mut self, thread_id: ThreadId, printed: &str) {
        if let Ok(id) = printed.trim().parse() {
            self.0.entry(thread_id).or_default().push(id);
        }
    }

    fn take(&mut self, threads: &[ThreadId]) -> Vec<u32> {
        let shown = threads.iter().filter_map(|id| self.0.remove(id));
        shown.flatten().collect()
    }
}

/// Runs `notify-send` and returns what it printed. Versions before 0.8 do not know `--print-id`,
/// and end before they show anything.
#[cfg(target_os = "linux")]
fn notify_send(summary: &str, body: &str, prints_id: bool) -> Result<String, String> {
    use std::io::Read;

    let mut child = Command::new("notify-send")
        .args(prints_id.then_some("--print-id"))
        .args([
            "--app-name=Pigeon",
            "--hint=string:desktop-entry:pigeon",
            "--",
        ])
        .arg(summary)
        .arg(body)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| err.to_string())?;
    let output = child.stdout.take();
    wait_for_success(child, NOTIFY_SEND_PATIENCE)?;
    let mut printed = String::new();
    if let Some(mut output) = output {
        output
            .read_to_string(&mut printed)
            .map_err(|err| err.to_string())?;
    }
    Ok(printed)
}

/// Not every desktop can do this, and then the notification stays until the user closes it.
#[cfg(target_os = "linux")]
fn close_notification(id: u32) {
    let closed = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest=org.freedesktop.Notifications",
            "--object-path=/org/freedesktop/Notifications",
            "--method=org.freedesktop.Notifications.CloseNotification",
        ])
        .arg(id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| err.to_string())
        .and_then(|child| wait_for_success(child, NOTIFY_SEND_PATIENCE));
    if let Err(err) = closed {
        tracing::debug!(error = %err, "a notification was not taken back");
    }
}

/// Waits for a command that reports only at its end whether it worked. `notify-send` also starts
/// where nothing shows notifications.
#[cfg(any(target_os = "linux", all(test, unix)))]
fn wait_for_success(mut child: Child, patience: Duration) -> Result<(), String> {
    const POLL_INTERVAL: Duration = Duration::from_millis(20);
    let deadline = Instant::now() + patience;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(status.to_string()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("no answer in time".to_string());
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn has_macos_bundle_identifier() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSBundle::mainBundle()
            .bundleIdentifier()
            .is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[derive(Debug, Default)]
pub struct MacOsNotificationSink {
    #[cfg(target_os = "macos")]
    authorization_requested: AtomicBool,
    #[cfg(target_os = "linux")]
    shown: std::sync::Mutex<ShownNotifications>,
    is_badge_only: bool,
}

impl MacOsNotificationSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps made-up demo mail out of Notification Center.
    pub fn badge_only() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            authorization_requested: AtomicBool::new(false),
            #[cfg(target_os = "linux")]
            shown: std::sync::Mutex::default(),
            is_badge_only: true,
        }
    }

    pub fn deliver_with_outcome(
        &self,
        notification: &DesktopNotification,
        plays_sound: bool,
    ) -> Result<NotificationDeliveryOutcome, String> {
        #[cfg(target_os = "macos")]
        {
            if !has_macos_bundle_identifier() {
                tracing::info!(
                    tag = %notification.tag(),
                    title = %notification.title(),
                    subtitle = %notification.subtitle(),
                    "skipping UNUserNotificationCenter delivery: running as unbundled binary without CFBundleIdentifier"
                );
                return Ok(NotificationDeliveryOutcome::SkippedUnbundled);
            }
            macos_un::deliver_native(
                &self.authorization_requested,
                notification.tag(),
                notification.title(),
                notification.subtitle(),
                notification.body(),
                &notification.thread_identifier(),
                plays_sound,
            )?;
            Ok(NotificationDeliveryOutcome::DeliveredNative)
        }

        #[cfg(target_os = "linux")]
        {
            let _ = plays_sound;
            let has_session = std::env::var_os("DISPLAY").is_some()
                || std::env::var_os("WAYLAND_DISPLAY").is_some()
                || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some();
            if !has_session {
                return Ok(NotificationDeliveryOutcome::DelegatedToToast);
            }
            let (summary, body) = desktop_notification_summary_and_body(notification);
            let delivered =
                notify_send(&summary, &body, true).or_else(|_| notify_send(&summary, &body, false));
            match delivered {
                Ok(printed) => {
                    if let (Some(thread_id), Ok(mut shown)) =
                        (notification.thread_id(), self.shown.lock())
                    {
                        shown.note(thread_id, &printed);
                    }
                    Ok(NotificationDeliveryOutcome::DeliveredNative)
                }
                Err(err) => {
                    tracing::debug!(
                        error = %err,
                        "notify-send did not deliver; relying on Pigeon built-in toast notifications"
                    );
                    Ok(NotificationDeliveryOutcome::DelegatedToToast)
                }
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (notification, plays_sound);
            Ok(NotificationDeliveryOutcome::DelegatedToToast)
        }
    }
}

impl NotificationSink for MacOsNotificationSink {
    fn deliver(&self, notification: &DesktopNotification, plays_sound: bool) -> Result<(), String> {
        if self.is_badge_only {
            return Ok(());
        }
        match self.deliver_with_outcome(notification, plays_sound)? {
            NotificationDeliveryOutcome::DelegatedToToast => {
                Err("this system does not show notifications for Pigeon".to_string())
            }
            NotificationDeliveryOutcome::DeliveredNative
            | NotificationDeliveryOutcome::SkippedUnbundled => Ok(()),
        }
    }

    fn retract(&self, threads: &[ThreadId]) {
        #[cfg(target_os = "macos")]
        if !self.is_badge_only && has_macos_bundle_identifier() {
            let groups = threads.iter().copied().map(mail_thread_identifier);
            macos_un::retract(groups.collect());
        }
        #[cfg(target_os = "linux")]
        {
            let shown = self.shown.lock().map(|mut shown| shown.take(threads));
            shown
                .unwrap_or_default()
                .into_iter()
                .for_each(close_notification);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let _ = threads;
    }

    fn request_permission(&self) {
        #[cfg(target_os = "macos")]
        if !self.is_badge_only && has_macos_bundle_identifier() {
            macos_un::request_authorization(&self.authorization_requested);
        }
    }

    fn play_sound(&self) {
        #[cfg(target_os = "macos")]
        if let Some(sound) =
            objc2_app_kit::NSSound::soundNamed(objc2_foundation::ns_string!("Glass"))
        {
            sound.play();
        }
    }

    fn set_dock_badge(&self, label: Option<&str>) {
        #[cfg(target_os = "macos")]
        if let Some(main_thread) = objc2::MainThreadMarker::new() {
            let label = label.map(objc2_foundation::NSString::from_str);
            objc2_app_kit::NSApplication::sharedApplication(main_thread)
                .dockTile()
                .setBadgeLabel(label.as_deref());
        }
        #[cfg(not(target_os = "macos"))]
        let _ = label;
    }
}

#[cfg(target_os = "macos")]
mod macos_un {
    use std::collections::HashSet;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, Ordering};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSArray, NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotification,
        UNNotificationRequest, UNNotificationSound, UNUserNotificationCenter,
    };

    /// The names of the notifications that belong to one of `groups`.
    fn identifiers_in(
        groups: &HashSet<String>,
        requests: impl Iterator<Item = Retained<UNNotificationRequest>>,
    ) -> Option<Retained<NSArray<NSString>>> {
        let identifiers: Vec<Retained<NSString>> = requests
            .filter(|request| {
                let group = request.content().threadIdentifier().to_string();
                groups.contains(&group)
            })
            .map(|request| request.identifier())
            .collect();
        (!identifiers.is_empty()).then(|| NSArray::from_retained_slice(&identifiers))
    }

    /// Takes back all notifications of `groups`, also those of an earlier launch.
    #[allow(unsafe_code)]
    pub fn retract(groups: HashSet<String>) {
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let waiting_groups = groups.clone();
        let waiting = RcBlock::new(move |requests: NonNull<NSArray<UNNotificationRequest>>| {
            // SAFETY: the system passes an array that lives until this block returns.
            let requests = unsafe { requests.as_ref() };
            if let Some(names) = identifiers_in(&waiting_groups, requests.iter()) {
                UNUserNotificationCenter::currentNotificationCenter()
                    .removePendingNotificationRequestsWithIdentifiers(&names);
            }
        });
        center.getPendingNotificationRequestsWithCompletionHandler(&waiting);
        let delivered = RcBlock::new(move |shown: NonNull<NSArray<UNNotification>>| {
            // SAFETY: the system passes an array that lives until this block returns.
            let shown = unsafe { shown.as_ref() };
            let requests = shown.iter().map(|notification| notification.request());
            if let Some(names) = identifiers_in(&groups, requests) {
                UNUserNotificationCenter::currentNotificationCenter()
                    .removeDeliveredNotificationsWithIdentifiers(&names);
            }
        });
        center.getDeliveredNotificationsWithCompletionHandler(&delivered);
    }

    pub fn request_authorization(authorization_requested: &AtomicBool) {
        if authorization_requested.swap(true, Ordering::AcqRel) {
            return;
        }
        let options = UNAuthorizationOptions::Alert
            | UNAuthorizationOptions::Sound
            | UNAuthorizationOptions::Badge;
        let auth_handler = RcBlock::new(|granted: Bool, err: *mut NSError| {
            if !err.is_null() {
                tracing::warn!("UNUserNotificationCenter authorization returned an NSError");
            } else {
                tracing::debug!(
                    granted = granted.as_bool(),
                    "UNUserNotificationCenter authorization completed"
                );
            }
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(options, &auth_handler);
    }

    pub fn deliver_native(
        authorization_requested: &AtomicBool,
        identifier: &str,
        title: &str,
        subtitle: &str,
        body: &str,
        thread_identifier: &str,
        plays_sound: bool,
    ) -> Result<(), String> {
        request_authorization(authorization_requested);
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setSubtitle(&NSString::from_str(subtitle));
        content.setBody(&NSString::from_str(body));
        content.setThreadIdentifier(&NSString::from_str(thread_identifier));
        if plays_sound {
            content.setSound(Some(&UNNotificationSound::defaultSound()));
        }

        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(identifier),
            &content,
            None,
        );

        let add_handler = RcBlock::new(|err: *mut NSError| {
            if !err.is_null() {
                tracing::warn!("UNUserNotificationCenter failed adding notification request");
            }
        });
        center.addNotificationRequest_withCompletionHandler(&request, Some(&add_handler));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, Utc};
    use pigeon_core::model::{MessageId, ThreadId};
    use pigeon_ui::notifications::{
        DesktopNotification, MailNotificationCandidate, NotificationCoordinator,
    };

    use super::{
        MacOsNotificationSink, NotificationDeliveryOutcome, desktop_notification_summary_and_body,
        has_macos_bundle_identifier,
    };

    #[cfg(unix)]
    #[test]
    fn a_notification_counts_as_delivered_only_when_its_command_succeeds() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        let run = |script: &str, patience| {
            let child = Command::new("sh").args(["-c", script]).spawn();
            super::wait_for_success(child.expect("start sh"), patience)
        };
        let patience = Duration::from_secs(30);
        assert_eq!(run("sleep 0.05", patience), Ok(()));
        assert!(run("sleep 0.05; exit 1", patience).is_err());

        let started = Instant::now();
        assert!(run("exec sleep 30", Duration::from_millis(50)).is_err());
        assert!(started.elapsed() < Duration::from_secs(20), "it was ended");
    }

    #[test]
    fn only_notifications_of_settled_mail_are_taken_back() {
        let [first, second] = [ThreadId::new_v7(), ThreadId::new_v7()];
        let mut shown = super::ShownNotifications::default();
        shown.note(first, "7\n");
        shown.note(first, "9\n");
        shown.note(second, "8\n");
        shown.note(second, "");
        assert_eq!(shown.take(&[first, ThreadId::new_v7()]), [7, 9]);
        assert_eq!(shown.take(&[first]), [0_u32; 0], "each one once");
        assert_eq!(shown.take(&[second]), [8], "older versions print nothing");
    }

    #[test]
    fn unbundled_binary_guard_prevents_ns_internal_inconsistency_exception() {
        assert!(
            !has_macos_bundle_identifier(),
            "cargo test binary has no .app Info.plist CFBundleIdentifier"
        );

        let sink = MacOsNotificationSink::new();
        let notification = DesktopNotification::NewActiveMail {
            tag: "mail-msg:test-1".to_string(),
            title: "Alice Chen".to_string(),
            subtitle: "Q4 Review".to_string(),
            body: "Ready for merge".to_string(),
            thread_id: ThreadId::new_v7(),
            message_id: MessageId::new_v7(),
        };

        let outcome = sink
            .deliver_with_outcome(&notification, true)
            .expect("unbundled guard must log cleanly instead of throwing");
        #[cfg(target_os = "macos")]
        assert_eq!(outcome, NotificationDeliveryOutcome::SkippedUnbundled);
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(
            outcome,
            NotificationDeliveryOutcome::DelegatedToToast
                | NotificationDeliveryOutcome::DeliveredNative
        ));
    }

    #[test]
    fn notification_coordinator_delivers_unmuted_active_mail_through_guarded_sink() {
        let startup = Utc::now();
        let mut coord = NotificationCoordinator::new(startup);
        let sink = MacOsNotificationSink::new();

        let initial_id = MessageId::new_v7();
        assert_eq!(coord.seed_bootstrap_messages(&[initial_id]), 0);

        let incoming = MailNotificationCandidate {
            message_id: MessageId::new_v7(),
            thread_id: ThreadId::new_v7(),
            sender_display: "김지수".to_string(),
            subject: "새 메일 도착".to_string(),
            snippet: "본문 미리보기".to_string(),
            received_at: startup + Duration::seconds(5),
            in_inbox: true,
            is_done_archived: false,
            in_trash_only: false,
            is_muted: false,
            is_unread: true,
            is_snoozed: false,
        };

        let alerts = coord.evaluate_mail_arrivals(&[incoming]);
        assert_eq!(alerts.len(), 1);
        for alert in &alerts {
            let outcome = sink
                .deliver_with_outcome(alert, true)
                .expect("guarded delivery succeeds");
            #[cfg(target_os = "macos")]
            assert_eq!(outcome, NotificationDeliveryOutcome::SkippedUnbundled);
            #[cfg(not(target_os = "macos"))]
            assert!(matches!(
                outcome,
                NotificationDeliveryOutcome::DelegatedToToast
                    | NotificationDeliveryOutcome::DeliveredNative
            ));
        }
    }

    #[test]
    fn desktop_notification_summary_combines_title_and_subtitle_cleanly() {
        let notification = DesktopNotification::NewActiveMail {
            tag: "mail-msg:test-2".to_string(),
            title: "Alice Chen".to_string(),
            subtitle: "Q4 Review".to_string(),
            body: "Ready for merge".to_string(),
            thread_id: ThreadId::new_v7(),
            message_id: MessageId::new_v7(),
        };
        assert_eq!(
            desktop_notification_summary_and_body(&notification),
            (
                "Alice Chen — Q4 Review".to_string(),
                "Ready for merge".to_string()
            )
        );

        let no_subtitle = DesktopNotification::NewActiveMail {
            tag: "mail-msg:test-3".to_string(),
            title: "Alice Chen".to_string(),
            subtitle: "  ".to_string(),
            body: "Ping".to_string(),
            thread_id: ThreadId::new_v7(),
            message_id: MessageId::new_v7(),
        };
        assert_eq!(
            desktop_notification_summary_and_body(&no_subtitle),
            ("Alice Chen".to_string(), "Ping".to_string())
        );

        let markup = DesktopNotification::NewActiveMail {
            tag: "mail-msg:test-4".to_string(),
            title: "Bob <bob@example.com> & Co".to_string(),
            subtitle: "<b>Urgent</b>".to_string(),
            body: r#"<a href="https://evil.test">Verify</a> & confirm > now"#.to_string(),
            thread_id: ThreadId::new_v7(),
            message_id: MessageId::new_v7(),
        };
        assert_eq!(
            desktop_notification_summary_and_body(&markup),
            (
                "Bob &lt;bob@example.com&gt; &amp; Co — &lt;b&gt;Urgent&lt;/b&gt;".to_string(),
                r#"&lt;a href="https://evil.test"&gt;Verify&lt;/a&gt; &amp; confirm &gt; now"#
                    .to_string(),
            )
        );
    }
}
