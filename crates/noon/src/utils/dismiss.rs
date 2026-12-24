use std::time::{Duration, Instant};

use gpui::{App, Global};

const DISMISS_WINDOW: Duration = Duration::from_millis(16);

#[derive(Debug, Default)]
pub struct DismissTracker {
    last_dismissed_at: Option<Instant>,
}

impl Global for DismissTracker {}

impl DismissTracker {
    pub fn mark_dismiss_press(cx: &mut App) {
        cx.set_global(Self {
            last_dismissed_at: Some(Instant::now()),
        });
    }

    pub fn closed_something(cx: &App) -> bool {
        cx.try_global::<Self>()
            .and_then(|tracker| tracker.last_dismissed_at)
            .is_some_and(|at| at.elapsed() <= DISMISS_WINDOW)
    }
}
