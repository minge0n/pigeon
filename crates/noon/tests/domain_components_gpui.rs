use gpui::{
    App, Context, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div, point,
    px,
};
use noon::components::{BadgeTone, Button, ButtonSize, CheckboxState, IconButton};
use noon::domain::{
    CodeBlock, Confidence, ContextMenu, CopyField, DatePickerPanel, DropdownMenu, EmptyState,
    HOUR_SCALE, ImpactCounts, ImpactNode, ImpactRowKind, ImpactSlip, ImpactTone, ImpactView,
    JevMark, JevMarkSize, MAX_VISIBLE_TOASTS, MenuAlign, MenuEntry, MenuEntryItem, OddsBadge, Page,
    PageHeader, PhotoAspect, PhotoEditor, PhotoView, PriorityPill, QuickAdd, QuickAddChipData,
    QuickAddChipKind, QuickAddJevKind, QuickAddJevOffer, QuickAddOdds, QuickAddOddsTone,
    QuickAddVariant, SelectionBar, SelectionBarButton, SelectionBarDock, SelectionBarVariant,
    SignalItem, SignalTone, Signals, TaskGroup, TaskGroupTone, TaskRow, TaskRowDate,
    TaskRowDateTone, TaskRowEstimate, TaskRowMetaItem, TaskRowMetaTone, TaskRowPerson,
    TaskRowProject, TimePickerPanel, TimeSlotStep, Timeline, TimelineImpactKind, TimelineRow,
    TimelineSpan, Toast, ToastAction, ToastStack, ToastTone, WorkspaceMark, WorkspaceMarkSize,
    shift_year_month, step_menu_index, step_scale,
};
use noon::icons::{ICON_MAX_SIZE_PX, IconName};
use noon::theme::{NoonTheme, ThemePreference};
use noon::tokens::{Layout, ProjectHue};

struct DomainGalleryView {
    group_collapsed: bool,
    task_done: bool,
    copied: bool,
    menu_open: bool,
    picker_year: i32,
    picker_month: u32,
    selected_date: Option<String>,
    selected_time: Option<String>,
    timeline_scale: f32,
    photo_view: PhotoView,
    dock_active: bool,
}

impl Default for DomainGalleryView {
    fn default() -> Self {
        Self {
            group_collapsed: false,
            task_done: false,
            copied: false,
            menu_open: false,
            picker_year: 2026,
            picker_month: 12,
            selected_date: Some("2026-12-21".to_string()),
            selected_time: Some("10:00".to_string()),
            timeline_scale: 36.0,
            photo_view: PhotoView::default(),
            dock_active: false,
        }
    }
}

impl Render for DomainGalleryView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let menu_entries = vec![
            MenuEntry::label("Thread"),
            MenuEntry::item(
                MenuEntryItem::new("m-reply", "Reply")
                    .icon(IconName::Reply)
                    .shortcut("R")
                    .active(true),
            ),
            MenuEntry::item(
                MenuEntryItem::new("m-done", "Mark done")
                    .icon(IconName::CheckCircle)
                    .checked(true),
            ),
            MenuEntry::separator(),
            MenuEntry::item(
                MenuEntryItem::new("m-delete", "Move to trash")
                    .icon(IconName::Trash)
                    .danger(true),
            ),
        ];

        let submenu_entries = vec![
            MenuEntry::item(MenuEntryItem::new("sub-p1", "High").icon(IconName::Flag)),
            MenuEntry::item(MenuEntryItem::new("sub-p2", "Medium").icon(IconName::Flag)),
        ];

        let timeline_rows = vec![
            TimelineRow::new(
                "t-1",
                "Design review",
                TimelineSpan {
                    start_date: Some("2026-12-21".into()),
                    due_date: Some("2026-12-23".into()),
                    start_time: Some("09:30".into()),
                    due_time: Some("11:00".into()),
                },
            )
            .hue(ProjectHue::Blue)
            .fixed(true),
            TimelineRow::new(
                "t-2",
                "Ship release notes",
                TimelineSpan {
                    start_date: Some("2026-12-22".into()),
                    due_date: Some("2026-12-25".into()),
                    start_time: None,
                    due_time: None,
                },
            )
            .hue(ProjectHue::Green)
            .impact(TimelineImpactKind::Shifted),
        ];

        div()
            .relative()
            .size_full()
            .child(
                Page::new()
                    .wide(true)
                    .child(
                        PageHeader::new("Today")
                            .description("3 active tasks · 1 overdue")
                            .action(
                                Button::primary("hdr-new", "New task").leading_icon(IconName::Plus),
                            )
                            .action(Button::outline("hdr-filter", "Filter").size(ButtonSize::Sm))
                            .overflow(IconButton::new("hdr-more", IconName::More)),
                    )
                    .child(
                        QuickAdd::new("qa-1")
                            .variant(QuickAddVariant::Inline)
                            .active(true)
                            .has_text(true)
                            .chips(vec![
                                QuickAddChipData::new(
                                    QuickAddChipKind::Date,
                                    "Tomorrow",
                                    BadgeTone::Info,
                                ),
                                QuickAddChipData::new(
                                    QuickAddChipKind::Project,
                                    "Pigeon",
                                    BadgeTone::Outline,
                                )
                                .project_hue(ProjectHue::Blue),
                            ])
                            .default_date("Today")
                            .odds(QuickAddOdds {
                                percent: "84%".into(),
                                tone: QuickAddOddsTone::Ok,
                                harmed: 0,
                            })
                            .jev_offers(vec![QuickAddJevOffer {
                                kind: QuickAddJevKind::Priority,
                                label: "High".into(),
                                confidence: 0.88,
                                active: false,
                                project_hue: None,
                            }])
                            .help_open(true),
                    )
                    .child(Signals::new(vec![
                        SignalItem::new("Sync", "Healthy").tone(SignalTone::Ok),
                        SignalItem::new("Unread", "12").tone(SignalTone::Info),
                        SignalItem::new("Overdue", "1").tone(SignalTone::Danger),
                    ]))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(OddsBadge::new(Some(0.86)))
                            .child(PriorityPill::new(3).strong(true))
                            .child(JevMark::new().size(JevMarkSize::Md))
                            .child(Confidence::new(0.82)),
                    )
                    .child(
                        TaskGroup::new("grp-today")
                            .title("Today")
                            .count(2)
                            .tone(TaskGroupTone::Accent)
                            .collapsible(true)
                            .collapsed(self.group_collapsed)
                            .hint("Includes running timers")
                            .child(
                                TaskRow::new("row-1", "Finalize Noon domain components")
                                    .subtitle("All 13 modules with pure tokens and hairlines")
                                    .status(if self.task_done {
                                        CheckboxState::Done
                                    } else {
                                        CheckboxState::Doing
                                    })
                                    .priority(3)
                                    .selected(true)
                                    .has_notes(true)
                                    .fixed(true)
                                    .waiting_on(1)
                                    .blocking(2)
                                    .timer("25m / 1h")
                                    .postponed(1)
                                    .project(TaskRowProject::new("Noon", ProjectHue::Indigo))
                                    .assignees(vec![
                                        TaskRowPerson::new("u1", "Alice Kim").hue(ProjectHue::Teal),
                                        TaskRowPerson::new("u2", "Bob Park"),
                                    ])
                                    .date(
                                        TaskRowDate::new("Today 15:00")
                                            .tone(TaskRowDateTone::Imminent),
                                    )
                                    .meta_end(
                                        TaskRowMetaItem::new("v0.6")
                                            .icon(IconName::Flag)
                                            .tone(TaskRowMetaTone::Warn),
                                    )
                                    .on_open(|_, _, _| {}),
                            )
                            .child(
                                TaskRow::new("row-2", "Review accessibility contrast")
                                    .estimate(TaskRowEstimate::new("45m"))
                                    .date(TaskRowDate::new("Tomorrow").tone(TaskRowDateTone::Soon)),
                            ),
                    )
                    .child(
                        EmptyState::new("Inbox zero")
                            .icon(IconName::CheckCircle)
                            .body("Everything scheduled for today is complete.")
                            .action(Button::primary("empty-add", "Add task")),
                    )
                    .child(
                        CodeBlock::new("cb-copy", "cargo test --workspace")
                            .language("sh")
                            .copied(self.copied),
                    )
                    .child(
                        CopyField::new("cf-copy", "https://pigeon.local/invite/noon")
                            .copied(self.copied),
                    )
                    .child(
                        DropdownMenu::new(
                            Button::outline("dd-trigger", "Actions").size(ButtonSize::Sm),
                            menu_entries,
                        )
                        .open(self.menu_open)
                        .align(MenuAlign::Start),
                    )
                    .child(
                        ContextMenu::new(vec![MenuEntry::item(
                            MenuEntryItem::new("cm-prio", "Priority")
                                .icon(IconName::Flag)
                                .has_submenu(true),
                        )])
                        .submenu(submenu_entries)
                        .at(point(px(40.0), px(40.0))),
                    )
                    .child(
                        DatePickerPanel::new("dp-1", "2026-12-21")
                            .value(self.selected_date.clone())
                            .visible_month(self.picker_year, self.picker_month)
                            .range(Some("2026-12-21".into()), Some("2026-12-24".into()))
                            .event_dates(["2026-12-21".to_string(), "2026-12-25".to_string()]),
                    )
                    .child(
                        TimePickerPanel::new("tp-1")
                            .value(self.selected_time.clone())
                            .min_time(Some("09:00".into()))
                            .step(TimeSlotStep::Min30),
                    )
                    .child(
                        ImpactView::new(vec![
                            ImpactNode::new(
                                "imp-1",
                                "Ship v1.0",
                                ImpactRowKind::Root,
                                "+2d",
                                "12/22",
                            )
                            .number(14)
                            .to("12/24"),
                            ImpactNode::new(
                                "imp-2",
                                "Customer handoff",
                                ImpactRowKind::Conflict,
                                "1d overrun",
                                "12/24",
                            )
                            .depth(1),
                        ])
                        .headline(
                            ImpactTone::Danger,
                            "1 fixed milestone conflicts with this shift",
                        )
                        .counts(ImpactCounts {
                            delayed: 2,
                            conflicts: 1,
                            absorbed: 1,
                        })
                        .slips(vec![ImpactSlip {
                            id: "p1".into(),
                            name: "Noon Port".into(),
                            hue: ProjectHue::Blue,
                            from: "12/24".into(),
                            to: "12/26".into(),
                            shift: "+2d".into(),
                        }]),
                    )
                    .child(
                        Timeline::new("tl-1", "2026-12-21", timeline_rows)
                            .scale(self.timeline_scale)
                            .now_minutes(630)
                            .selected_id(Some("t-1".into()))
                            .action_bar(
                                SelectionBar::new(2)
                                    .variant(SelectionBarVariant::Inline)
                                    .action(SelectionBarButton::new(
                                        "sb-done",
                                        IconName::Check,
                                        "Complete",
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(WorkspaceMark::personal().size(WorkspaceMarkSize::Sm))
                            .child(WorkspaceMark::org("Pigeon").size(WorkspaceMarkSize::Md))
                            .child(
                                WorkspaceMark::org("Noon")
                                    .size(WorkspaceMarkSize::Lg)
                                    .hue(ProjectHue::Violet),
                            )
                            .child(WorkspaceMark::all().size(WorkspaceMarkSize::Xl)),
                    )
                    .child(
                        PhotoEditor::new("pe-1", "Profile photo")
                            .aspect(PhotoAspect::Circle)
                            .view(self.photo_view),
                    ),
            )
            .child(
                SelectionBarDock::new(
                    SelectionBar::new(3)
                        .action(SelectionBarButton::new(
                            "dock-done",
                            IconName::Check,
                            "Done",
                        ))
                        .action(
                            SelectionBarButton::new("dock-del", IconName::Trash, "Trash")
                                .danger(true),
                        ),
                )
                .into_deferred(),
            )
            .child(
                ToastStack::new(vec![
                    Toast::new("Moved 3 tasks to trash")
                        .tone(ToastTone::Success)
                        .action(ToastAction::new("toast-undo", "Undo"))
                        .progress(0.6)
                        .dismissible("toast-close"),
                ])
                .dock_active(self.dock_active)
                .into_deferred(),
            )
    }
}

#[test]
fn page_header_caps_primary_actions_and_empty_state_clamps_icon_size() {
    let header = PageHeader::new("Inbox")
        .action(Button::primary("a1", "One"))
        .action(Button::outline("a2", "Two"))
        .action(Button::ghost("a3", "Three"))
        .action(Button::ghost("a4", "Four"));
    assert_eq!(header.primary_action_count(), 3);

    assert_eq!(Page::new().max_width_px(), Layout::PAGE_MAX_W);
    assert_eq!(
        Page::new().wide(true).max_width_px(),
        Layout::PAGE_WIDE_MAX_W
    );

    let empty = EmptyState::new("Nothing here").icon_size(64.0);
    assert_eq!(empty.resolved_icon_size_px(), ICON_MAX_SIZE_PX);
}

#[test]
fn toast_stack_caps_visible_toasts_at_four() {
    let toasts = (0..6)
        .map(|i| Toast::new(format!("Notice {i}")))
        .collect::<Vec<_>>();
    let stack = ToastStack::new(toasts);
    assert_eq!(stack.visible_count(), MAX_VISIBLE_TOASTS);
}

#[test]
fn menu_keyboard_step_skips_separators_labels_and_disabled_items() {
    let entries = vec![
        MenuEntry::label("Section"),
        MenuEntry::item(MenuEntryItem::new("a", "First")),
        MenuEntry::separator(),
        MenuEntry::item(MenuEntryItem::new("b", "Disabled").disabled(true)),
        MenuEntry::item(MenuEntryItem::new("c", "Last")),
    ];
    assert_eq!(step_menu_index(&entries, None, 1), Some(1));
    assert_eq!(step_menu_index(&entries, Some(1), 1), Some(4));
    assert_eq!(step_menu_index(&entries, Some(4), 1), Some(1));
    assert_eq!(step_menu_index(&entries, None, -1), Some(4));
    assert_eq!(step_menu_index(&entries, Some(4), -1), Some(1));
}

#[gpui::test]
fn all_13_domain_components_render_and_transition_state_in_light_and_dark(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        NoonTheme::init(cx);
    });

    let (window, visual_cx) = cx.add_window_view(|_window, _cx| DomainGalleryView::default());
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        cx.set_global(NoonTheme::with_preference(ThemePreference::Dark));
    });

    window.update(visual_cx, |view, cx| {
        view.group_collapsed = true;
        view.task_done = true;
        view.copied = true;
        view.menu_open = true;
        let (next_y, next_m) = shift_year_month(view.picker_year, view.picker_month, 1);
        view.picker_year = next_y;
        view.picker_month = next_m;
        view.selected_date = Some("2027-01-05".to_string());
        view.selected_time = Some("14:30".to_string());
        view.timeline_scale = step_scale(HOUR_SCALE, 1);
        view.photo_view.zoom = 2.25;
        view.dock_active = true;
        cx.notify();
    });

    visual_cx.run_until_parked();

    let state = window.read_with(visual_cx, |view, _| {
        (
            view.group_collapsed,
            view.picker_year,
            view.picker_month,
            view.timeline_scale,
        )
    });
    assert_eq!(state, (true, 2027, 1, 360.0));
}
