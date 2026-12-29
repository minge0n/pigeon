#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicBool;
#[cfg(any(target_os = "linux", all(test, unix)))]
use std::{
    process::Child,
    time::{Duration, Instant},
};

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
            let delivered = Command::new("notify-send")
                .args([
                    "--app-name=Pigeon",
                    "--hint=string:desktop-entry:pigeon",
                    "--",
                ])
                .arg(&summary)
                .arg(&body)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| err.to_string())
                .and_then(|child| wait_for_success(child, NOTIFY_SEND_PATIENCE));
            match delivered {
                Ok(()) => Ok(NotificationDeliveryOutcome::DeliveredNative),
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest,
        UNNotificationSound, UNUserNotificationCenter,
    };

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
