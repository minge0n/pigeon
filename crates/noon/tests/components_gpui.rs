use gpui::{App, Context, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div};
use noon::components::{
    Alert, AlertTone, Avatar, AvatarSize, AvatarStack, Badge, BadgeTone, Button, ButtonSize, Card,
    CardAction, CardContent, CardDescription, CardFooter, CardHeader, CardTitle, Checkbox,
    CheckboxState, Chip, ComboboxList, ComboboxOption, ConfirmModal, Dot, EmptyBlock, Field,
    Heading, HelpText, IconButton, InputBox, Kbd, KbdGroup, Label, ListRow, MenuHint, MenuItem,
    MenuLabel, MenuSeparator, Modal, ModalOverlay, ModalSurface, Pill, PopoverSurface, ProgressBar,
    ProgressSize, ProgressTone, Radio, RadioGroup, ScrollContainer, SearchField, SectionHeader,
    Segment, SegmentedControl, SegmentedSize, Separator, SettingRow, Skeleton, Spinner, Stat,
    Switch, Tab, TabList, TabPanel, Table, TableCell, TableHead, TableRow, TableWrap, Tabs, Tag,
    TextLink, Toolbar, Tooltip, Truncate, filter_combobox_options,
};
use noon::icons::IconName;
use noon::theme::{NoonTheme, ThemePreference};
use noon::tokens::ProjectHue;

struct ComponentGalleryView;

impl Render for ComponentGalleryView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let options = vec![
            ComboboxOption::new("launch", "제품 런칭").hint("Q1"),
            ComboboxOption::new("review", "디자인 리뷰").keywords("design"),
            ComboboxOption::new("inbox", "Pigeon Inbox"),
        ];
        let filtered = filter_combobox_options(&options, "ㅈㅍ");

        div()
            .flex()
            .flex_col()
            .child(Heading::page("Noon component gallery"))
            .child(Heading::section("Primitives"))
            .child(SectionHeader::new("Actions").trailing_text("3 items"))
            .child(
                Toolbar::new()
                    .primary(
                        Button::primary("btn-primary", "Send")
                            .leading_icon(IconName::Check)
                            .kbd("⌘↵"),
                    )
                    .primary(Button::outline("btn-outline", "Reply").size(ButtonSize::Sm))
                    .primary(Button::danger("btn-danger", "Delete").loading(true))
                    .overflow(IconButton::new("btn-more", IconName::More).tooltip("More actions")),
            )
            .child(TextLink::new("link-docs", "View documentation"))
            .child(Badge::new("Accepted").tone(BadgeTone::Ok))
            .child(Tag::project("Pigeon", ProjectHue::Blue))
            .child(Pill::count(12))
            .child(Chip::new("from:alice").removable("rm-chip"))
            .child(Dot::info())
            .child(Dot::project(ProjectHue::Violet))
            .child(
                Avatar::new("Alice Kim")
                    .size(AvatarSize::Md)
                    .hue(ProjectHue::Teal),
            )
            .child(AvatarStack::new(vec![Avatar::new("A"), Avatar::new("B")]).overflow_count(3))
            .child(
                Checkbox::new("chk-1")
                    .state(CheckboxState::Done)
                    .priority(2),
            )
            .child(Switch::new("sw-1").checked(true))
            .child(
                SegmentedControl::new("seg-inbox")
                    .size(SegmentedSize::Sm)
                    .full_width(true)
                    .segment(Segment::new("seg-active", "Active").count(12).active(true))
                    .segment(Segment::new("seg-done", "Done").count(4))
                    .segment(Segment::new("seg-inline", "Inline")),
            )
            .child(Tabs::new(
                TabList::new("tabs-acct")
                    .tab(Tab::new("tab-google", "Google").active(true))
                    .tab(Tab::new("tab-imap", "IMAP / CalDAV")),
                TabPanel::new().child("Account tab body"),
            ))
            .child(KbdGroup::new(vec![Kbd::new("⌘"), Kbd::new("K")]))
            .child(Separator::horizontal())
            .child(Separator::vertical())
            .child(Spinner::new())
            .child(Skeleton::new().w(120.0).h(14.0))
            .child(
                ProgressBar::new(0.65)
                    .size(ProgressSize::Md)
                    .tone(ProgressTone::Ok),
            )
            .child(Tooltip::new("Archive thread").kbd("E"))
            .child(
                Card::new()
                    .interactive(true)
                    .child(
                        CardHeader::new()
                            .title(CardTitle::new("Weekly sync"))
                            .description(CardDescription::new("Room 4B"))
                            .action(
                                CardAction::new().child(Badge::new("Free").tone(BadgeTone::Ok)),
                            ),
                    )
                    .child(CardContent::new().child(Truncate::new("Long meeting summary text")))
                    .child(CardFooter::new().child(Button::ghost("card-join", "Join"))),
            )
            .child(
                Alert::new(AlertTone::Warn)
                    .title("Conflict detected")
                    .description("Overlaps with Design review"),
            )
            .child(
                Field::new()
                    .label(Label::new("Email"))
                    .control(
                        InputBox::new()
                            .leading_icon(IconName::Mail)
                            .child("alice@example.com"),
                    )
                    .help(HelpText::new("Used for SMTP authentication")),
            )
            .child(SearchField::new().child("Search messages"))
            .child(
                ListRow::new("row-1")
                    .selected(true)
                    .leading(Dot::info())
                    .child("Alice Kim — Noon design review")
                    .trailing(Kbd::new("↵")),
            )
            .child(
                RadioGroup::new()
                    .option(Radio::new("r-1", "This event").checked(true))
                    .option(
                        Radio::new("r-2", "All events").description("Updates recurring series"),
                    ),
            )
            .child(
                SettingRow::new("Appearance")
                    .description("Follow macOS Light and Dark mode")
                    .control(Switch::new("sw-theme").checked(true)),
            )
            .child(Stat::new("Unread", "12").meta("Inbox"))
            .child(
                TableWrap::new().child(
                    Table::new()
                        .header(
                            TableRow::new()
                                .child(TableHead::new("Account"))
                                .child(TableHead::new("Status")),
                        )
                        .row(
                            TableRow::new()
                                .child(TableCell::new("Work"))
                                .child(TableCell::new("Synced")),
                        ),
                ),
            )
            .child(
                EmptyBlock::new("All caught up")
                    .icon(IconName::CheckCircle)
                    .description("No active messages left."),
            )
            .child(ScrollContainer::vertical("scroll-1").child("Scrollable content"))
            .child(
                PopoverSurface::new()
                    .child(MenuLabel::new("Actions"))
                    .child(
                        MenuItem::new("mi-reply", "Reply")
                            .icon(IconName::Reply)
                            .hint(MenuHint::new("R")),
                    )
                    .child(MenuSeparator::new())
                    .child(
                        ComboboxList::new("cb-list", filtered, &["launch"])
                            .create_query(Some("새 프로젝트")),
                    ),
            )
            .child(
                ModalOverlay::new("modal-bg").child(
                    ModalSurface::new().child(
                        Modal::new("Add account")
                            .description("Connect Google or IMAP/CalDAV")
                            .body("Form goes here")
                            .footer(Button::primary("modal-ok", "Continue")),
                    ),
                ),
            )
            .child(ConfirmModal::new(
                "Delete draft",
                "This cannot be undone.",
                "Delete",
            ))
    }
}

#[test]
fn combobox_filter_supports_hangul_choseong_and_keywords() {
    let options = vec![
        ComboboxOption::new("launch", "제품 런칭").keywords("product launch"),
        ComboboxOption::new("interview", "고객 인터뷰").keywords("customer"),
        ComboboxOption::new("meeting", "주간 회의록"),
    ];
    let matched = filter_combobox_options(&options, "ㅈㅍ");
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].value, "launch");

    let by_kw = filter_combobox_options(&options, "customer");
    assert_eq!(by_kw.len(), 1);
    assert_eq!(by_kw[0].value, "interview");
}

#[test]
fn toolbar_caps_primary_slots_at_three() {
    let toolbar = Toolbar::new()
        .primary(Button::primary("a", "One"))
        .primary(Button::outline("b", "Two"))
        .primary(Button::ghost("c", "Three"))
        .primary(Button::ghost("d", "Four"));
    assert_eq!(toolbar.primary_count(), 3);
}

#[gpui::test]
fn base_components_render_in_headless_gpui_light_and_dark(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        NoonTheme::init(cx);
    });

    let (_window, visual_cx) = cx.add_window_view(|_window, _cx| ComponentGalleryView);
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        cx.set_global(NoonTheme::with_preference(ThemePreference::Dark));
    });
    visual_cx.run_until_parked();
}
