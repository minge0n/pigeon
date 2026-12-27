use std::sync::atomic::AtomicBool;

use pigeon_ui::notifications::{DesktopNotification, NotificationSink};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationDeliveryOutcome {
    DeliveredNative,
    SkippedUnbundled,
}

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
            is_badge_only: true,
            ..Self::default()
        }
    }

    pub fn deliver_with_outcome(
        &self,
        notification: &DesktopNotification,
        plays_sound: bool,
    ) -> Result<NotificationDeliveryOutcome, String> {
        if !has_macos_bundle_identifier() {
            tracing::info!(
                tag = %notification.tag(),
                title = %notification.title(),
                subtitle = %notification.subtitle(),
                "skipping UNUserNotificationCenter delivery: running as unbundled binary without CFBundleIdentifier"
            );
            return Ok(NotificationDeliveryOutcome::SkippedUnbundled);
        }

        #[cfg(target_os = "macos")]
        {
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

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (&self.authorization_requested, plays_sound);
            Ok(NotificationDeliveryOutcome::SkippedUnbundled)
        }
    }
}

impl NotificationSink for MacOsNotificationSink {
    fn deliver(&self, notification: &DesktopNotification, plays_sound: bool) -> Result<(), String> {
        if self.is_badge_only {
            return Ok(());
        }
        self.deliver_with_outcome(notification, plays_sound)
            .map(|_| ())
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

    use super::{MacOsNotificationSink, NotificationDeliveryOutcome, has_macos_bundle_identifier};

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
        assert_eq!(outcome, NotificationDeliveryOutcome::SkippedUnbundled);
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
            assert_eq!(outcome, NotificationDeliveryOutcome::SkippedUnbundled);
        }
    }
}
