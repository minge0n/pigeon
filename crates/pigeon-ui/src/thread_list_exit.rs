use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use gpui::{AnyElement, Context, div, prelude::*, px};
use noon::utils::motion::lerp;
use noon::{CubicBezier, NoonAppExt};
use pigeon_core::model::{ThreadId, ThreadSummary};

use crate::bridge::MessageSummary;
use crate::thread_list_messages::{ListRow, ListRows};
use crate::workspace::PigeonWorkspace;

const SLIDE: Duration = Duration::from_millis(130);
const COLLAPSE: Duration = Duration::from_millis(160);
/// Lets the row be seen moving off before the ones below close up.
const COLLAPSE_DELAY: Duration = Duration::from_millis(40);
const SLIDE_DISTANCE_PX: f32 = 160.0;
/// More rows than this next to each other fill the list, and the rest would not be seen.
const MAX_ROWS_PER_GAP: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitSide {
    Left,
    Right,
}

#[derive(Debug)]
struct LeavingRow {
    thread: ThreadSummary,
    /// Its messages that were open in the list leave with it.
    messages: Vec<MessageSummary>,
    side: ExitSide,
    started_at: Instant,
}

impl LeavingRow {
    /// How much of the slide is over, from 0.0 to 1.0. The row fades evenly, so that the quick
    /// start of the slide can be seen.
    fn progress(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started_at);
        (elapsed.as_secs_f32() / SLIDE.as_secs_f32()).min(1.0)
    }

    fn full_height(&self) -> f32 {
        1.0 + self.messages.len() as f32
    }

    /// How much of its height is left, in rows of the list.
    fn height(&self, now: Instant) -> f32 {
        let elapsed = now
            .saturating_duration_since(self.started_at)
            .saturating_sub(COLLAPSE_DELAY);
        let closed = CubicBezier::EASE.sample(elapsed.as_secs_f32() / COLLAPSE.as_secs_f32());
        self.full_height() * (1.0 - closed)
    }

    fn is_gone(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) >= COLLAPSE_DELAY + COLLAPSE
    }
}

/// The list before a command, with the messages that were open in it.
pub(crate) struct ListBefore {
    ids: Vec<ThreadId>,
    expanded: HashMap<ThreadId, Vec<MessageSummary>>,
}

/// Rows that a command took out of the list. The list is already without them. They are only
/// painted in the gaps that close behind them, so nothing waits for the motion to end.
#[derive(Debug, Default)]
pub(crate) struct RowExits {
    /// From top to bottom, by the row that takes their place. `None` is the end of the list.
    gaps: HashMap<Option<ThreadId>, Vec<LeavingRow>>,
}

impl RowExits {
    pub(crate) fn clear(&mut self) {
        self.gaps.clear();
    }

    /// `before` is the list with the rows of `leaving` still in it.
    fn begin(
        &mut self,
        mut before: ListBefore,
        mut leaving: HashMap<ThreadId, ThreadSummary>,
        side: ExitSide,
        now: Instant,
    ) {
        let mut open_gap = Vec::new();
        for id in &before.ids {
            if let Some(thread) = leaving.remove(id) {
                // Rows that this one had just replaced are still above it.
                open_gap.extend(self.gaps.remove(&Some(*id)).unwrap_or_default());
                open_gap.push(LeavingRow {
                    thread,
                    messages: before.expanded.remove(id).unwrap_or_default(),
                    side,
                    started_at: now,
                });
            } else if !open_gap.is_empty() {
                self.add_above(Some(*id), std::mem::take(&mut open_gap));
            }
        }
        if !open_gap.is_empty() {
            self.add_above(None, open_gap);
        }
    }

    fn add_above(&mut self, replaced_by: Option<ThreadId>, mut rows: Vec<LeavingRow>) {
        let gap = self.gaps.entry(replaced_by).or_default();
        rows.append(gap);
        rows.truncate(MAX_ROWS_PER_GAP);
        *gap = rows;
    }

    fn drop_finished(&mut self, now: Instant) {
        self.gaps.retain(|_, rows| {
            rows.retain(|row| !row.is_gone(now));
            !rows.is_empty()
        });
    }
}

/// How far below its place each row of the visible range still is, in rows.
#[derive(Debug, Default)]
pub(crate) struct RowOffsets(Vec<(usize, f32)>);

impl RowOffsets {
    fn above(&self, index: usize) -> f32 {
        self.0
            .iter()
            .filter(|(gap_index, _)| *gap_index <= index)
            .map(|(_, height)| height)
            .sum()
    }
}

impl PigeonWorkspace {
    pub(crate) fn list_before_command(&self) -> ListBefore {
        ListBefore {
            ids: self.selectable_ids(),
            expanded: self.mail.expanded.clone(),
        }
    }

    /// Animates the rows of `changed` that were in the list `before` a command and are not now.
    pub(crate) fn begin_row_exit(
        &mut self,
        before: ListBefore,
        changed: Vec<ThreadSummary>,
        side: ExitSide,
        cx: &mut Context<Self>,
    ) {
        if noon::prefers_reduced_motion(cx) || self.mail.threads.is_empty() {
            return;
        }
        let mut leaving: HashMap<ThreadId, ThreadSummary> = changed
            .into_iter()
            .map(|thread| (thread.id, thread))
            .collect();
        for listed in &self.mail.threads {
            leaving.remove(&listed.id);
        }
        let now = cx.background_executor().now();
        self.mail.exits.begin(before, leaving, side, now);
    }

    /// The gaps that are still open in the visible rows. `None` when every row is in its place.
    pub(crate) fn advance_row_exits(
        &mut self,
        rows: &ListRows,
        visible: &Range<usize>,
        cx: &Context<Self>,
    ) -> Option<RowOffsets> {
        let now = cx.background_executor().now();
        let exits = &mut self.mail.exits;
        exits.drop_finished(now);
        if exits.gaps.is_empty() {
            return None;
        }
        // A gap above the visible rows closes out of sight, and must not move them.
        let gaps = visible
            .clone()
            .filter_map(|row| {
                let ListRow::Thread(index) = rows.at(row)? else {
                    return None;
                };
                let leaving = exits.gaps.get(&Some(self.mail.threads[index].id))?;
                Some((row, leaving.iter().map(|it| it.height(now)).sum()))
            })
            .collect();
        Some(RowOffsets(gaps))
    }

    /// Puts a row where it is on its way to its place, with the rows it replaces right above it.
    pub(crate) fn place_moving_row(
        &self,
        row: usize,
        rows: &ListRows,
        element: AnyElement,
        offsets: &RowOffsets,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let height = self.density.row_height();
        let is_last = row + 1 == rows.len();
        let above = match rows.at(row) {
            Some(ListRow::Thread(index)) => {
                self.render_leaving_rows(Some(self.mail.threads[index].id), cx)
            }
            _ => Vec::new(),
        };
        let below = is_last.then(|| self.render_leaving_rows(None, cx));
        let gap = || div().absolute().left_0().right_0().flex().flex_col();
        div()
            .relative()
            .w_full()
            .h(px(height))
            .top(px(offsets.above(row) * height))
            .child(element)
            .child(gap().bottom(px(height)).children(above))
            .children(below.map(|below| gap().top(px(height)).children(below)))
            .into_any_element()
    }

    fn render_leaving_rows(
        &self,
        replaced_by: Option<ThreadId>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(rows) = self.mail.exits.gaps.get(&replaced_by) else {
            return Vec::new();
        };
        let colors = cx.noon().colors;
        let now = cx.background_executor().now();
        let height = self.density.row_height();
        rows.iter()
            .map(|row| {
                let progress = row.progress(now);
                let slide = CubicBezier::EASE_OUT.sample(progress);
                let direction = match row.side {
                    ExitSide::Right => 1.0,
                    ExitSide::Left => -1.0,
                };
                let thread_id = row.thread.id;
                let last = row.messages.len().saturating_sub(1);
                let messages = row.messages.iter().enumerate().map(|(place, message)| {
                    let content =
                        self.render_message_row_content(message, place == last, false, cx);
                    div().h(px(height)).child(content)
                });
                div()
                    .debug_selector(move || format!("leaving-row-{thread_id}"))
                    .relative()
                    .flex_shrink_0()
                    .h(px(row.height(now) * height))
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(px(lerp(0.0, SLIDE_DISTANCE_PX, slide) * direction))
                            .w_full()
                            .h(px(row.full_height() * height))
                            .opacity(1.0 - progress)
                            .bg(colors.surface_2)
                            .child(div().h(px(height)).child(self.render_row_content(
                                &row.thread,
                                false,
                                false,
                                cx,
                            )))
                            .children(messages),
                    )
                    .into_any_element()
            })
            .collect()
    }
}
