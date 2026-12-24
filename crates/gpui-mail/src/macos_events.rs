use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender};

pub fn system_prefers_reduced_motion() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

pub fn show_about_panel() {
    #[cfg(target_os = "macos")]
    if let Some(main_thread) = objc2::MainThreadMarker::new() {
        objc2_app_kit::NSApplication::sharedApplication(main_thread)
            .orderFrontStandardAboutPanel(None);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemPowerEvent {
    WillSleep,
    DidWake,
    /// Low Power Mode was turned on or off.
    PowerModeChanged,
}

pub fn is_low_power_mode() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSProcessInfo::processInfo().isLowPowerModeEnabled()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[derive(Clone, Default)]
pub struct SleepWakeDispatcher {
    wake_subscribers: Arc<Mutex<Vec<Sender<()>>>>,
}

impl SleepWakeDispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe_wake(&self) -> Receiver<()> {
        let (tx, rx) = async_channel::bounded(4);
        if let Ok(mut guard) = self.wake_subscribers.lock() {
            guard.push(tx);
        }
        rx
    }

    pub fn dispatch(&self, event: SystemPowerEvent) {
        if event != SystemPowerEvent::DidWake {
            return;
        }
        let Ok(mut guard) = self.wake_subscribers.lock() else {
            return;
        };
        guard.retain(|tx| match tx.try_send(()) {
            Ok(()) => true,
            Err(async_channel::TrySendError::Full(_)) => true,
            Err(async_channel::TrySendError::Closed(_)) => false,
        });
    }
}

pub struct SleepWakeObserver {
    events_rx: Receiver<SystemPowerEvent>,
    #[cfg(target_os = "macos")]
    _native: macos_impl::NativeSleepWakeTokens,
}

impl SleepWakeObserver {
    pub fn start(channel_capacity: usize) -> Self {
        let (tx, rx) = async_channel::bounded(channel_capacity.max(8));
        #[cfg(target_os = "macos")]
        let native = macos_impl::register_workspace_sleep_wake(tx);
        #[cfg(not(target_os = "macos"))]
        let _ = tx;

        Self {
            events_rx: rx,
            #[cfg(target_os = "macos")]
            _native: native,
        }
    }

    pub fn receiver(&self) -> Receiver<SystemPowerEvent> {
        self.events_rx.clone()
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos_impl {
    use std::ptr::NonNull;

    use async_channel::Sender;
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceWillSleepNotification,
    };
    use objc2_foundation::{
        NSNotification, NSNotificationCenter, NSObjectProtocol,
        NSProcessInfoPowerStateDidChangeNotification,
    };

    use super::SystemPowerEvent;

    pub(super) struct NativeSleepWakeTokens {
        will_sleep: Retained<ProtocolObject<dyn NSObjectProtocol>>,
        did_wake: Retained<ProtocolObject<dyn NSObjectProtocol>>,
        power_mode: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    }

    impl Drop for NativeSleepWakeTokens {
        fn drop(&mut self) {
            let center = NSWorkspace::sharedWorkspace().notificationCenter();
            let sleep_obj: &AnyObject = AsRef::<AnyObject>::as_ref(&*self.will_sleep);
            let wake_obj: &AnyObject = AsRef::<AnyObject>::as_ref(&*self.did_wake);
            let mode_obj: &AnyObject = AsRef::<AnyObject>::as_ref(&*self.power_mode);
            // SAFETY: Each token was returned by `addObserverForName:object:queue:usingBlock:` on
            // the notification center it is removed from here, and remains retained until after
            // `removeObserver:` completes.
            unsafe {
                center.removeObserver(sleep_obj);
                center.removeObserver(wake_obj);
                NSNotificationCenter::defaultCenter().removeObserver(mode_obj);
            }
        }
    }

    pub(super) fn register_workspace_sleep_wake(
        tx: Sender<SystemPowerEvent>,
    ) -> NativeSleepWakeTokens {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();

        let sleep_tx = tx.clone();
        let sleep_block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            let _ = sleep_tx.try_send(SystemPowerEvent::WillSleep);
        });

        let mode_tx = tx.clone();
        let mode_block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            let _ = mode_tx.try_send(SystemPowerEvent::PowerModeChanged);
        });

        let wake_block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            let _ = tx.try_send(SystemPowerEvent::DidWake);
        });

        // SAFETY: The notification names are Apple-owned constants; the `RcBlock`s only send to a
        // channel, which any thread may do, and are copied/retained by `NSNotificationCenter` until
        // `removeObserver:` is called in `Drop`.
        let (will_sleep, did_wake, power_mode) = unsafe {
            let will_sleep = center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceWillSleepNotification),
                None,
                None,
                &sleep_block,
            );
            let did_wake = center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceDidWakeNotification),
                None,
                None,
                &wake_block,
            );
            let power_mode = NSNotificationCenter::defaultCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(NSProcessInfoPowerStateDidChangeNotification),
                    None,
                    None,
                    &mode_block,
                );
            (will_sleep, did_wake, power_mode)
        };

        NativeSleepWakeTokens {
            will_sleep,
            did_wake,
            power_mode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatcher_fans_out_wake_events_and_ignores_sleep_events() {
        let dispatcher = SleepWakeDispatcher::new();
        let rx1 = dispatcher.subscribe_wake();
        let rx2 = dispatcher.subscribe_wake();

        dispatcher.dispatch(SystemPowerEvent::WillSleep);
        assert!(rx1.try_recv().is_err());
        assert!(rx2.try_recv().is_err());

        dispatcher.dispatch(SystemPowerEvent::DidWake);
        assert_eq!(rx1.try_recv(), Ok(()));
        assert_eq!(rx2.try_recv(), Ok(()));

        drop(rx2);
        dispatcher.dispatch(SystemPowerEvent::DidWake);
        assert_eq!(rx1.try_recv(), Ok(()));
    }

    #[test]
    fn workspace_observer_registers_and_unregisters_cleanly_on_drop() {
        let observer = SleepWakeObserver::start(8);
        let rx = observer.receiver();
        assert!(rx.try_recv().is_err());
        drop(observer);
    }
}
