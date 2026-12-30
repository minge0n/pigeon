use gpui::{App, Context, IntoElement, Window};

use crate::pane_divider::{PaneDivider, PaneEdge};
use crate::preferences::Preferences;
use crate::workspace::PigeonWorkspace;

/// The narrowest list that has room for its filter and its buttons.
pub(crate) const LIST_MIN_WIDTH_PX: f32 = 300.0;
const LIST_MAX_WIDTH_PX: f32 = 680.0;
/// Leaves the reader enough room for its toolbar when the window or its panels are tight.
pub(crate) const READER_MIN_WIDTH_PX: f32 = 360.0;

const DIVIDER: PaneDivider = PaneDivider {
    id: "thread-list-divider",
    label: "Conversation list width",
    edge: PaneEdge::Right,
    resize: |workspace| &mut workspace.mail.resize,
    width: PigeonWorkspace::list_width,
    save: PigeonWorkspace::save_list_width,
};

/// The last change of the width that was not a drag. Each one plays its own transition.
#[derive(Debug, Default)]
pub(crate) struct ListWidthChange {
    pub(crate) generation: u64,
    from: Option<f32>,
}

impl ListWidthChange {
    pub(crate) fn start(&mut self, from: f32) {
        self.generation += 1;
        self.from = Some(from);
    }

    pub(crate) fn starting_width(&self, width: f32) -> f32 {
        self.from.unwrap_or(width)
    }
}

fn fitted(width: f32, content_width: f32) -> f32 {
    width
        .min(LIST_MAX_WIDTH_PX)
        .min(content_width - READER_MIN_WIDTH_PX)
        .max(LIST_MIN_WIDTH_PX)
}

impl PigeonWorkspace {
    pub(crate) fn list_width(&self, window: &Window, cx: &App) -> f32 {
        let width = match &self.mail.resize {
            Some(resize) => resize.width,
            None => {
                let chosen = Preferences::global(cx).thread_list_width;
                chosen.unwrap_or_else(|| self.density.list_width())
            }
        };
        fitted(width, self.content_width(window, cx))
    }

    fn save_list_width(&mut self, width: Option<f32>, window: &mut Window, cx: &mut Context<Self>) {
        if width.is_none() {
            self.mail.width_change.start(self.list_width(window, cx));
        }
        Preferences::update(cx, |preferences| preferences.thread_list_width = width);
    }

    pub(crate) fn render_list_divider(
        &self,
        list_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        DIVIDER.render(list_width, self.mail.resize.is_some(), cx)
    }
}
