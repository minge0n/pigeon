#![forbid(unsafe_code)]

use gpui::{
    App, AppContext, Bounds, Context, Hsla, IntoElement, ParentElement, Render, Styled,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, point, px, size,
};
use gpui_platform::application;
use noon::assets::NoonAssetSource;
use noon::components::{
    Alert, AlertTone, Avatar, AvatarSize, AvatarStack, Badge, BadgeTone, Button, ButtonSize, Card,
    CardAction, CardContent, CardDescription, CardFooter, CardHeader, CardTitle, Checkbox,
    CheckboxState, Chip, ComboboxList, ComboboxOption, ConfirmModal, Dot, EmptyBlock, Field,
    Heading, HelpText, IconButton, InputBox, Kbd, KbdGroup, Label, ListRow, MenuHint, MenuItem,
    MenuLabel, MenuSeparator, Modal, ModalSurface, Pill, PopoverSurface, ProgressBar, ProgressSize,
    ProgressTone, Radio, RadioGroup, ScrollContainer, SearchField, SectionHeader, Segment,
    SegmentedControl, SegmentedSize, Separator, SettingRow, Skeleton, Spinner, Stat, Switch, Tab,
    TabList, TabPanel, Table, TableCell, TableHead, TableRow, TableWrap, Tabs, Tag, TextLink,
    TextareaChrome, Toolbar, Tooltip, Truncate, filter_combobox_options,
};
use noon::domain::{
    CodeBlock, Confidence, ContextMenu, CopyField, DEFAULT_SCALE, DatePickerPanel, DropdownMenu,
    EmptyState, ImpactCounts, ImpactNode, ImpactRowKind, ImpactSlip, ImpactTone, ImpactView,
    JevMark, JevMarkSize, MenuAlign, MenuEntry, MenuEntryItem, OddsBadge, PHOTO_MAX_ZOOM, Page,
    PageHeader, PhotoAspect, PhotoEditor, PhotoView, PriorityPill, QuickAdd, QuickAddChipData,
    QuickAddChipKind, QuickAddJevKind, QuickAddJevOffer, QuickAddOdds, QuickAddOddsTone,
    QuickAddVariant, SelectionBar, SelectionBarButton, SelectionBarVariant, SignalItem, SignalTone,
    Signals, TaskGroup, TaskGroupTone, TaskRow, TaskRowDate, TaskRowDateTone, TaskRowEstimate,
    TaskRowMetaItem, TaskRowMetaTone, TaskRowPerson, TaskRowProject, TimePickerPanel, TimeSlotStep,
    Timeline, TimelineImpactKind, TimelineRow, TimelineSpan, Toast, ToastAction, ToastStack,
    ToastTone, WorkspaceMark, WorkspaceMarkSize, shift_year_month, step_scale,
};
use noon::icons::{Icon, IconName, Logo, PigeonMark};
use noon::theme::{NoonAppExt, NoonTheme, ThemePreference, ThemeScheme};
use noon::tokens::{
    FontWeight, ProjectHue, Radius, TypeScale, composite_over, srgb_contrast_ratio, tabular_nums,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorybookSection {
    Tokens,
    Icons,
    Primitives,
    Domain,
}

struct StorybookView {
    section: StorybookSection,
    group_collapsed: bool,
    task_done: bool,
    code_copied: bool,
    quick_add_help: bool,
    dropdown_open: bool,
    show_toast: bool,
    picker_year: i32,
    picker_month: u32,
    selected_date: Option<String>,
    selected_time: Option<String>,
    timeline_scale: f32,
    timeline_selected: Option<String>,
    photo_view: PhotoView,
}

impl Default for StorybookView {
    fn default() -> Self {
        Self {
            section: StorybookSection::Tokens,
            group_collapsed: false,
            task_done: false,
            code_copied: false,
            quick_add_help: false,
            dropdown_open: true,
            show_toast: false,
            picker_year: 2026,
            picker_month: 12,
            selected_date: Some("2026-12-21".to_string()),
            selected_time: Some("10:00".to_string()),
            timeline_scale: DEFAULT_SCALE,
            timeline_selected: Some("tl-1".to_string()),
            photo_view: PhotoView::default(),
        }
    }
}

impl StorybookView {
    fn contrast_badge(fg: Hsla, bg: Hsla) -> Badge {
        let ratio = srgb_contrast_ratio(fg, bg);
        let grade = if ratio >= 7.0 {
            "AAA"
        } else if ratio >= 4.5 {
            "AA"
        } else {
            "Low"
        };
        let tone = if ratio >= 4.5 {
            BadgeTone::Ok
        } else {
            BadgeTone::Danger
        };
        Badge::new(format!("{ratio:.1}:1 {grade}")).tone(tone)
    }

    fn render_tokens_section(&self, cx: &App) -> impl IntoElement {
        let colors = cx.noon().colors;

        let text_pairs = [
            ("text_1 on bg", colors.text_1, colors.bg),
            ("text_2 on bg", colors.text_2, colors.bg),
            ("text_3 on bg", colors.text_3, colors.bg),
            ("accent_fg on accent", colors.accent_fg, colors.accent),
            (
                "danger_solid_fg on danger_solid",
                colors.danger_solid_fg,
                colors.danger_solid,
            ),
        ];

        let mut ink_grid = div().flex().flex_wrap().gap(px(10.0));
        for (name, fg, bg) in text_pairs {
            ink_grid = ink_grid.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .w(px(356.0))
                    .p(px(12.0))
                    .rounded(px(Radius::MD))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.surface)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(
                                div()
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(Radius::SM))
                                    .border_1()
                                    .border_color(colors.border)
                                    .bg(bg)
                                    .text_size(px(TypeScale::XS))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .flex_shrink_0()
                                    .child("Aa"),
                            )
                            .child(
                                div()
                                    .text_size(px(TypeScale::SM))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(colors.text_1)
                                    .truncate()
                                    .child(name),
                            ),
                    )
                    .child(Self::contrast_badge(fg, bg)),
            );
        }

        let semantics = [
            ("info", colors.info),
            ("ok", colors.ok),
            ("warn", colors.warn),
            ("danger", colors.danger),
        ];
        let mut sem_grid = div().flex().flex_wrap().gap(px(10.0));
        for (name, palette) in semantics {
            let effective_bg = composite_over(palette.soft, colors.bg);
            sem_grid = sem_grid.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .w(px(260.0))
                    .p(px(12.0))
                    .rounded(px(Radius::MD))
                    .border_1()
                    .border_color(palette.border)
                    .bg(palette.soft)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .size(px(10.0))
                                    .rounded(px(Radius::FULL))
                                    .bg(palette.base),
                            )
                            .child(
                                div()
                                    .text_size(px(TypeScale::SM))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text)
                                    .child(name),
                            ),
                    )
                    .child(Self::contrast_badge(palette.text, effective_bg)),
            );
        }

        let mut hue_grid = div().flex().flex_wrap().gap(px(10.0));
        for hue in ProjectHue::ALL {
            let pair = colors.project(hue);
            let effective_bg = composite_over(pair.bg, colors.bg);
            hue_grid = hue_grid.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .w(px(216.0))
                    .p(px(10.0))
                    .rounded(px(Radius::MD))
                    .border_1()
                    .border_color(colors.border)
                    .bg(pair.bg)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(Dot::project(hue))
                            .child(
                                div()
                                    .text_size(px(TypeScale::SM))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pair.fg)
                                    .child(hue.name()),
                            ),
                    )
                    .child(Self::contrast_badge(pair.fg, effective_bg)),
            );
        }

        let mut type_col = div().flex().flex_col().gap(px(6.0));
        for size_px in TypeScale::ALL {
            let mut row = div()
                .flex()
                .items_baseline()
                .gap(px(12.0))
                .child(
                    div()
                        .w(px(48.0))
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(format!("{}px", size_px as u32)),
                )
                .child(
                    div()
                        .text_size(px(size_px))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.text_1)
                        .child("Noon pure surfaces and hairlines"),
                );
            row.style().text.font_features = Some(tabular_nums());
            type_col = type_col.child(row);
        }

        div()
            .flex()
            .flex_col()
            .gap(px(20.0))
            .child(SectionHeader::new("Core ink and accent contrast"))
            .child(ink_grid)
            .child(SectionHeader::new("Semantic palettes"))
            .child(sem_grid)
            .child(SectionHeader::new("Project identity hues (10)"))
            .child(hue_grid)
            .child(SectionHeader::new("Integer type scale"))
            .child(Card::new().child(CardContent::new().child(type_col)))
    }

    fn render_icons_section(&self, cx: &App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut grid = div().flex().flex_wrap().gap(px(8.0));

        grid = grid
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .w(px(108.0))
                    .h(px(72.0))
                    .rounded(px(Radius::MD))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.surface)
                    .child(Logo::new().size(20.0))
                    .child(
                        div()
                            .text_size(px(TypeScale::XS2))
                            .text_color(colors.text_3)
                            .child("Logo"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .w(px(108.0))
                    .h(px(72.0))
                    .rounded(px(Radius::MD))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.surface)
                    .child(PigeonMark::new().size(20.0))
                    .child(
                        div()
                            .text_size(px(TypeScale::XS2))
                            .text_color(colors.text_3)
                            .child("PigeonMark"),
                    ),
            );

        for name in IconName::ALL {
            grid = grid.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .w(px(108.0))
                    .h(px(72.0))
                    .rounded(px(Radius::MD))
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.surface)
                    .child(Icon::new(name).size(18.0).color(colors.text_1))
                    .child(
                        div()
                            .max_w(px(96.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(TypeScale::XS2))
                            .text_color(colors.text_3)
                            .child(format!("{name:?}")),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(SectionHeader::new("Stroke icons (112) and brand marks"))
            .child(grid)
    }

    fn render_primitives_section(&self) -> impl IntoElement {
        let options = vec![
            ComboboxOption::new("launch", "Product launch").hint("Q1"),
            ComboboxOption::new("review", "Design review").keywords("design"),
            ComboboxOption::new("inbox", "Pigeon Inbox"),
        ];
        let filtered = filter_combobox_options(&options, "des");

        div()
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(Heading::page("Base primitives (28)"))
            .child(Heading::section("Buttons, badges, indicators"))
            .child(
                Toolbar::new()
                    .primary(
                        Button::primary("sb-p", "Primary")
                            .leading_icon(IconName::Check)
                            .kbd("⌘↵"),
                    )
                    .primary(Button::outline("sb-o", "Outline").size(ButtonSize::Sm))
                    .primary(Button::danger("sb-d", "Delete").size(ButtonSize::Sm))
                    .overflow(IconButton::new("sb-more", IconName::More).tooltip("More")),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(TextLink::new("sb-link", "Read spec"))
                    .child(Badge::new("Synced").tone(BadgeTone::Ok))
                    .child(Tag::project("Pigeon", ProjectHue::Blue))
                    .child(Pill::count(14))
                    .child(Chip::new("label:inbox").removable("sb-chip-rm"))
                    .child(
                        Chip::file(
                            "sb-file",
                            "2026년_하반기_정산보고서_최종본_검토완료_배포용_v3.pdf",
                            "2.4 MB",
                        )
                        .removable("sb-file-rm"),
                    )
                    .child(Dot::info())
                    .child(Dot::project(ProjectHue::Violet))
                    .child(
                        Avatar::new("Alice Kim")
                            .size(AvatarSize::Md)
                            .hue(ProjectHue::Teal),
                    )
                    .child(
                        AvatarStack::new(vec![Avatar::new("A"), Avatar::new("B")])
                            .overflow_count(4),
                    )
                    .child(
                        Checkbox::new("sb-chk")
                            .state(CheckboxState::Done)
                            .priority(2),
                    )
                    .child(Switch::new("sb-sw").checked(true))
                    .child(KbdGroup::new(vec![Kbd::new("⌘"), Kbd::new("K")]))
                    .child(Spinner::new())
                    .child(Skeleton::new().w(96.0).h(14.0))
                    .child(Tooltip::new("Archive").kbd("E")),
            )
            .child(Separator::horizontal())
            .child(
                ProgressBar::new(0.72)
                    .size(ProgressSize::Md)
                    .tone(ProgressTone::Ok),
            )
            .child(Tabs::new(
                TabList::new("sb-tabs")
                    .tab(Tab::new("sb-t1", "General").active(true))
                    .tab(Tab::new("sb-t2", "Shortcuts")),
                TabPanel::new().child("Tab panel body content"),
            ))
            .child(
                Card::new()
                    .interactive(true)
                    .child(
                        CardHeader::new()
                            .title(CardTitle::new("Weekly planning"))
                            .description(CardDescription::new("Room 4B · 10:00"))
                            .action(
                                CardAction::new().child(Badge::new("Free").tone(BadgeTone::Ok)),
                            ),
                    )
                    .child(
                        CardContent::new()
                            .child(Truncate::new("Hairlined card without resting shadow")),
                    )
                    .child(CardFooter::new().child(Button::ghost("sb-join", "Join"))),
            )
            .child(
                Alert::new(AlertTone::Warn)
                    .title("Calendar conflict")
                    .description("Overlaps with Noon review."),
            )
            .child(
                Field::new()
                    .label(Label::new("Account email"))
                    .control(
                        InputBox::new()
                            .leading_icon(IconName::Mail)
                            .child("alice@example.com"),
                    )
                    .help(HelpText::new("Credentials stay in macOS Keychain.")),
            )
            .child(SearchField::new().child("Search mail and tasks"))
            .child(TextareaChrome::new().min_height(64.0).child("Notes area"))
            .child(
                ListRow::new("sb-lrow")
                    .selected(true)
                    .leading(Dot::info())
                    .child("Alice Kim — Noon port review")
                    .trailing(Kbd::new("↵")),
            )
            .child(
                RadioGroup::new()
                    .option(Radio::new("sb-r1", "Single event").checked(true))
                    .option(Radio::new("sb-r2", "All events").description("Updates series")),
            )
            .child(
                SettingRow::new("Follow system appearance")
                    .description("Sync with macOS Light and Dark mode")
                    .control(Switch::new("sb-sw2").checked(true)),
            )
            .child(Stat::new("Unread", "12").meta("Inbox"))
            .child(
                TableWrap::new().child(
                    Table::new()
                        .header(
                            TableRow::new()
                                .child(TableHead::new("Mailbox"))
                                .child(TableHead::new("Count")),
                        )
                        .row(
                            TableRow::new()
                                .child(TableCell::new("Inbox"))
                                .child(TableCell::new("12")),
                        ),
                ),
            )
            .child(
                EmptyBlock::new("No drafts")
                    .icon(IconName::FileText)
                    .description("New messages appear here."),
            )
            .child(
                PopoverSurface::new()
                    .child(MenuLabel::new("Quick actions"))
                    .child(
                        MenuItem::new("sb-mi", "Reply")
                            .icon(IconName::Reply)
                            .hint(MenuHint::new("R")),
                    )
                    .child(MenuSeparator::new())
                    .child(ComboboxList::new("sb-cb", filtered, &["review"])),
            )
            .child(
                ModalSurface::new().child(
                    Modal::new("Confirm action")
                        .description("Standard floating modal surface")
                        .body("Resting cards use hairlines; modals use layered shadows.")
                        .footer(Button::primary("sb-mok", "Continue")),
                ),
            )
            .child(
                ConfirmModal::new("Delete this draft?", "You can't undo this.", "Delete Draft")
                    .destructive(true),
            )
    }

    fn render_domain_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on_toggle_group = cx.listener(|view, _, _, cx| {
            view.group_collapsed = !view.group_collapsed;
            cx.notify();
        });
        let on_toggle_task = cx.listener(|view, _, _, cx| {
            view.task_done = !view.task_done;
            cx.notify();
        });
        let on_toggle_copy = cx.listener(|view, _, _, cx| {
            view.code_copied = !view.code_copied;
            cx.notify();
        });
        let on_toggle_help = cx.listener(|view, _, _, cx| {
            view.quick_add_help = !view.quick_add_help;
            cx.notify();
        });
        let on_toggle_dropdown = cx.listener(|view, _, _, cx| {
            view.dropdown_open = !view.dropdown_open;
            cx.notify();
        });
        let on_toggle_toast = cx.listener(|view, _, _, cx| {
            view.show_toast = !view.show_toast;
            cx.notify();
        });
        let on_prev_month = cx.listener(|view, _, _, cx| {
            let (y, m) = shift_year_month(view.picker_year, view.picker_month, -1);
            view.picker_year = y;
            view.picker_month = m;
            cx.notify();
        });
        let on_next_month = cx.listener(|view, _, _, cx| {
            let (y, m) = shift_year_month(view.picker_year, view.picker_month, 1);
            view.picker_year = y;
            view.picker_month = m;
            cx.notify();
        });
        let on_pick_date = cx.listener(|view, date: &str, _, cx| {
            view.selected_date = Some(date.to_string());
            cx.notify();
        });
        let on_clear_date = cx.listener(|view, _, _, cx| {
            view.selected_date = None;
            cx.notify();
        });
        let on_pick_time = cx.listener(|view, time: &str, _, cx| {
            view.selected_time = Some(time.to_string());
            cx.notify();
        });
        let on_zoom_in = cx.listener(|view, _, _, cx| {
            view.timeline_scale = step_scale(view.timeline_scale, 1);
            cx.notify();
        });
        let on_zoom_out = cx.listener(|view, _, _, cx| {
            view.timeline_scale = step_scale(view.timeline_scale, -1);
            cx.notify();
        });
        let on_tl_select = cx.listener(|view, id: &str, _, cx| {
            view.timeline_selected = Some(id.to_string());
            cx.notify();
        });
        let on_photo_zin = cx.listener(|view, _, _, cx| {
            view.photo_view.zoom = (view.photo_view.zoom * 1.25).min(PHOTO_MAX_ZOOM);
            cx.notify();
        });
        let on_photo_zout = cx.listener(|view, _, _, cx| {
            view.photo_view.zoom = (view.photo_view.zoom / 1.25).max(1.0);
            cx.notify();
        });

        let menu_entries = vec![
            MenuEntry::label("Thread actions"),
            MenuEntry::item(
                MenuEntryItem::new("dm-reply", "Reply")
                    .icon(IconName::Reply)
                    .shortcut("R")
                    .active(true),
            ),
            MenuEntry::item(
                MenuEntryItem::new("dm-done", "Mark done")
                    .icon(IconName::CheckCircle)
                    .checked(true),
            ),
            MenuEntry::separator(),
            MenuEntry::item(
                MenuEntryItem::new("dm-trash", "Move to trash")
                    .icon(IconName::Trash)
                    .danger(true),
            ),
        ];

        let timeline_rows = vec![
            TimelineRow::new(
                "tl-1",
                "Port 13 domain components",
                TimelineSpan {
                    start_date: Some("2026-12-20".into()),
                    due_date: Some("2026-12-23".into()),
                    start_time: Some("09:00".into()),
                    due_time: Some("17:00".into()),
                },
            )
            .hue(ProjectHue::Blue)
            .fixed(true),
            TimelineRow::new(
                "tl-2",
                "Run house-rules audit",
                TimelineSpan {
                    start_date: Some("2026-12-22".into()),
                    due_date: Some("2026-12-25".into()),
                    start_time: None,
                    due_time: None,
                },
            )
            .hue(ProjectHue::Green)
            .impact(TimelineImpactKind::Shifted),
            TimelineRow::new(
                "tl-3",
                "Final QA signoff",
                TimelineSpan {
                    start_date: Some("2026-12-25".into()),
                    due_date: Some("2026-12-26".into()),
                    start_time: None,
                    due_time: None,
                },
            )
            .hue(ProjectHue::Orange)
            .impact(TimelineImpactKind::Conflict),
        ];

        div()
            .flex()
            .flex_col()
            .gap(px(20.0))
            .child(
                PageHeader::new("Domain components (13)")
                    .description("Interactive Noon domain views with pure bases and hairlines")
                    .action(
                        Button::primary("dom-toast-btn", "Toggle toast")
                            .leading_icon(IconName::Bell)
                            .on_click(on_toggle_toast),
                    )
                    .overflow(IconButton::new("dom-more", IconName::More)),
            )
            .child(
                QuickAdd::new("dom-qa")
                    .variant(QuickAddVariant::Inline)
                    .active(true)
                    .chips(vec![
                        QuickAddChipData::new(QuickAddChipKind::Date, "Tomorrow", BadgeTone::Info),
                        QuickAddChipData::new(
                            QuickAddChipKind::Project,
                            "Noon",
                            BadgeTone::Outline,
                        )
                        .project_hue(ProjectHue::Indigo),
                    ])
                    .default_date("Today")
                    .odds(QuickAddOdds {
                        percent: "86%".into(),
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
                    .help_open(self.quick_add_help)
                    .on_help_toggle(on_toggle_help),
            )
            .child(Signals::new(vec![
                SignalItem::new("Sync", "Connected").tone(SignalTone::Ok),
                SignalItem::new("Queue", "4").tone(SignalTone::Info),
                SignalItem::new("Slips", "1").tone(SignalTone::Warn),
            ]))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(OddsBadge::new(Some(0.84)))
                    .child(PriorityPill::new(3).strong(true))
                    .child(JevMark::new().size(JevMarkSize::Md))
                    .child(Confidence::new(0.85)),
            )
            .child(
                TaskGroup::new("dom-grp")
                    .title("Today")
                    .count(2)
                    .tone(TaskGroupTone::Accent)
                    .collapsible(true)
                    .collapsed(self.group_collapsed)
                    .on_toggle(on_toggle_group)
                    .child(
                        TaskRow::new("dom-tr1", "Review Noon Storybook parity")
                            .subtitle("Click the checkbox to toggle completion styling")
                            .status(if self.task_done {
                                CheckboxState::Done
                            } else {
                                CheckboxState::Doing
                            })
                            .priority(2)
                            .selected(true)
                            .has_notes(true)
                            .timer("18m / 45m")
                            .project(TaskRowProject::new("Noon", ProjectHue::Blue))
                            .assignees(vec![
                                TaskRowPerson::new("a", "Alice Kim").hue(ProjectHue::Teal),
                                TaskRowPerson::new("b", "Bob Park"),
                            ])
                            .date(TaskRowDate::new("Today 14:00").tone(TaskRowDateTone::Imminent))
                            .meta_end(
                                TaskRowMetaItem::new("v0.6")
                                    .icon(IconName::Flag)
                                    .tone(TaskRowMetaTone::Warn),
                            )
                            .on_toggle(on_toggle_task),
                    )
                    .child(
                        TaskRow::new("dom-tr2", "Audit house rules across UI")
                            .estimate(TaskRowEstimate::new("30m"))
                            .date(TaskRowDate::new("Tomorrow").tone(TaskRowDateTone::Soon)),
                    ),
            )
            .child(
                SelectionBar::new(3)
                    .variant(SelectionBarVariant::Floating)
                    .action(SelectionBarButton::new(
                        "dom-sb-ok",
                        IconName::Check,
                        "Complete",
                    ))
                    .action(
                        SelectionBarButton::new("dom-sb-del", IconName::Trash, "Delete")
                            .danger(true),
                    ),
            )
            .child(
                CodeBlock::new("dom-cb", "cargo run --example storybook -p noon")
                    .language("sh")
                    .copied(self.code_copied)
                    .on_copy(on_toggle_copy),
            )
            .child(
                CopyField::new("dom-cf", "https://github.com/luvxxxu/noon")
                    .copied(self.code_copied),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap(px(16.0))
                    .child(
                        DropdownMenu::new(
                            Button::outline("dom-dd-btn", "Dropdown menu")
                                .size(ButtonSize::Sm)
                                .trailing_icon(IconName::ChevronDown)
                                .on_click(on_toggle_dropdown),
                            menu_entries,
                        )
                        .open(self.dropdown_open)
                        .align(MenuAlign::Start),
                    )
                    .child(ContextMenu::new(vec![
                        MenuEntry::label("Context menu"),
                        MenuEntry::item(
                            MenuEntryItem::new("dom-cm-1", "Schedule")
                                .icon(IconName::Calendar)
                                .has_submenu(true),
                        ),
                        MenuEntry::item(
                            MenuEntryItem::new("dom-cm-2", "Archive")
                                .icon(IconName::Archive)
                                .shortcut("E"),
                        ),
                    ])),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap(px(16.0))
                    .child(
                        PopoverSurface::new().child(
                            DatePickerPanel::new("dom-dp", "2026-12-21")
                                .value(self.selected_date.clone())
                                .visible_month(self.picker_year, self.picker_month)
                                .event_dates(["2026-12-21".to_string(), "2026-12-25".to_string()])
                                .on_prev_month(on_prev_month)
                                .on_next_month(on_next_month)
                                .on_pick(on_pick_date)
                                .on_clear(on_clear_date),
                        ),
                    )
                    .child(
                        PopoverSurface::new().child(
                            TimePickerPanel::new("dom-tp")
                                .value(self.selected_time.clone())
                                .min_time(Some("09:00".into()))
                                .step(TimeSlotStep::Min30)
                                .on_pick(on_pick_time),
                        ),
                    ),
            )
            .child(
                ImpactView::new(vec![
                    ImpactNode::new(
                        "dom-i1",
                        "Release freeze",
                        ImpactRowKind::Root,
                        "+2d",
                        "12/22",
                    )
                    .number(42)
                    .to("12/24"),
                    ImpactNode::new(
                        "dom-i2",
                        "Beta announcement",
                        ImpactRowKind::Conflict,
                        "1d overrun",
                        "12/24",
                    )
                    .depth(1),
                ])
                .headline(ImpactTone::Warn, "2 downstream tasks shift by up to 2 days")
                .counts(ImpactCounts {
                    delayed: 2,
                    conflicts: 1,
                    absorbed: 1,
                })
                .slips(vec![ImpactSlip {
                    id: "p1".into(),
                    name: "Pigeon 1.0".into(),
                    hue: ProjectHue::Blue,
                    from: "12/24".into(),
                    to: "12/26".into(),
                    shift: "+2d".into(),
                }]),
            )
            .child(
                Timeline::new("dom-tl", "2026-12-21", timeline_rows)
                    .scale(self.timeline_scale)
                    .now_minutes(640)
                    .selected_id(self.timeline_selected.clone())
                    .on_zoom_in(on_zoom_in)
                    .on_zoom_out(on_zoom_out)
                    .on_select(on_tl_select),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.0))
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
                PhotoEditor::new("dom-pe", "Workspace photo")
                    .aspect(PhotoAspect::Circle)
                    .view(self.photo_view)
                    .on_zoom_in(on_photo_zin)
                    .on_zoom_out(on_photo_zout),
            )
            .child(
                EmptyState::new("All caught up")
                    .icon(IconName::CheckCircle)
                    .body("No remaining items in this workspace."),
            )
    }
}

impl Render for StorybookView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scheme = cx.noon_scheme();
        let colors = cx.noon().colors;

        let on_light = cx.listener(|_, _, window, cx| {
            cx.set_global(NoonTheme::with_preference(ThemePreference::Light));
            window.refresh();
        });
        let on_dark = cx.listener(|_, _, window, cx| {
            cx.set_global(NoonTheme::with_preference(ThemePreference::Dark));
            window.refresh();
        });
        let on_true_black = cx.listener(|_, _, window, cx| {
            cx.set_global(NoonTheme::with_preference(ThemePreference::TrueBlack));
            window.refresh();
        });

        let on_sec_tokens = cx.listener(|view, _, _, cx| {
            view.section = StorybookSection::Tokens;
            cx.notify();
        });
        let on_sec_icons = cx.listener(|view, _, _, cx| {
            view.section = StorybookSection::Icons;
            cx.notify();
        });
        let on_sec_prims = cx.listener(|view, _, _, cx| {
            view.section = StorybookSection::Primitives;
            cx.notify();
        });
        let on_sec_domain = cx.listener(|view, _, _, cx| {
            view.section = StorybookSection::Domain;
            cx.notify();
        });
        let on_dismiss_toast = cx.listener(|view, _, _, cx| {
            view.show_toast = false;
            cx.notify();
        });

        let top_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .h(px(52.0))
            .pl(px(84.0))
            .pr(px(16.0))
            .border_b_1()
            .border_color(colors.border)
            .bg(colors.bg)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(WorkspaceMark::personal().size(WorkspaceMarkSize::Md))
                    .child(
                        div()
                            .text_size(px(TypeScale::MD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text_1)
                            .child("Noon Storybook"),
                    ),
            )
            .child(
                SegmentedControl::new("sb-nav")
                    .size(SegmentedSize::Sm)
                    .segment(
                        Segment::new("nav-tokens", "Tokens")
                            .active(self.section == StorybookSection::Tokens)
                            .on_click(on_sec_tokens),
                    )
                    .segment(
                        Segment::new("nav-icons", "Icons")
                            .count(IconName::ALL.len())
                            .active(self.section == StorybookSection::Icons)
                            .on_click(on_sec_icons),
                    )
                    .segment(
                        Segment::new("nav-prims", "Primitives")
                            .count(28)
                            .active(self.section == StorybookSection::Primitives)
                            .on_click(on_sec_prims),
                    )
                    .segment(
                        Segment::new("nav-domain", "Domain")
                            .count(13)
                            .active(self.section == StorybookSection::Domain)
                            .on_click(on_sec_domain),
                    ),
            )
            .child(
                SegmentedControl::new("sb-theme")
                    .size(SegmentedSize::Sm)
                    .segment(
                        Segment::new("th-light", "Light")
                            .active(scheme == ThemeScheme::Light)
                            .on_click(on_light),
                    )
                    .segment(
                        Segment::new("th-dark", "Dark")
                            .active(scheme == ThemeScheme::Dark)
                            .on_click(on_dark),
                    )
                    .segment(
                        Segment::new("th-true-black", "True Black")
                            .active(scheme == ThemeScheme::TrueBlack)
                            .on_click(on_true_black),
                    ),
            );

        let body_content = match self.section {
            StorybookSection::Tokens => self.render_tokens_section(cx).into_any_element(),
            StorybookSection::Icons => self.render_icons_section(cx).into_any_element(),
            StorybookSection::Primitives => self.render_primitives_section().into_any_element(),
            StorybookSection::Domain => self.render_domain_section(cx).into_any_element(),
        };

        let mut root = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .child(top_bar)
            .child(
                ScrollContainer::vertical("sb-main-scroll").child(
                    Page::new()
                        .wide(true)
                        .child(div().pt(px(20.0)).child(body_content)),
                ),
            );

        if self.show_toast {
            root = root.child(
                ToastStack::new(vec![
                    Toast::new("Noon toast notification preview")
                        .tone(ToastTone::Success)
                        .action(ToastAction::new("sb-toast-undo", "Undo"))
                        .progress(0.75)
                        .on_dismiss("sb-toast-x", on_dismiss_toast),
                ])
                .into_deferred(),
            );
        }

        root
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let forced_preference = if args.iter().any(|arg| arg == "--light") {
        Some(ThemePreference::Light)
    } else if args.iter().any(|arg| arg == "--dark") {
        Some(ThemePreference::Dark)
    } else if args.iter().any(|arg| arg == "--true-black") {
        Some(ThemePreference::TrueBlack)
    } else {
        None
    };

    application()
        .with_assets(NoonAssetSource)
        .run(move |cx: &mut App| {
            NoonTheme::init(cx);
            if let Some(pref) = forced_preference {
                cx.set_global(NoonTheme::with_preference(pref));
            }
            let bounds = Bounds::centered(None, size(px(1200.0), px(820.0)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Noon Storybook".into()),
                        appears_transparent: true,
                        traffic_light_position: Some(point(px(14.0), px(18.0))),
                    }),
                    ..Default::default()
                },
                move |window, cx| {
                    if forced_preference.is_none() {
                        NoonTheme::observe_window_appearance(window, cx).detach();
                    }
                    cx.new(|_| StorybookView::default())
                },
            )
            .detach();
            cx.activate(true);
        });
}
