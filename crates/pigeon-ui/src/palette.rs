use gpui::{
    Action, AnyElement, App, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle,
    Focusable, Render, ScrollHandle, SharedString, Stateful, Subscription, Window, div, prelude::*,
    px,
};
use noon::utils::choseong::match_score;
use noon::{Icon, IconName, Kbd, ModalSurface, NoonAppExt, TypeScale};
use pigeon_ai::AiCapability;

use crate::actions::*;
use crate::ai;
use crate::text_input::{TextInput, TextInputEvent};
use crate::webview::supports_embedded_webview;

const LABEL_MATCH_BONUS: u32 = 10;
/// Below every score of a whole phrase.
const SCATTERED_WORDS_SCORE: u32 = 20;

pub struct PaletteCommand {
    pub label: &'static str,
    pub keywords: &'static str,
    pub icon: IconName,
    pub shortcut: Option<&'static str>,
    pub action: Box<dyn Action>,
}

impl PaletteCommand {
    fn new(
        label: &'static str,
        keywords: &'static str,
        icon: IconName,
        shortcut: Option<&'static str>,
        action: impl Action,
    ) -> Self {
        Self {
            label,
            keywords,
            icon,
            shortcut,
            action: Box::new(action),
        }
    }

    /// Ranks a phrase found in the label first, then one in the keywords, then a query
    /// whose words all appear somewhere: "mark done" finds "Mark as done".
    fn score(&self, query: &str) -> Option<u32> {
        let query = query.trim();
        if query.is_empty() {
            return Some(0);
        }
        let label =
            match_score(self.label, query).map(|score| score.saturating_add(LABEL_MATCH_BONUS));
        let keywords = match_score(self.keywords, query);
        label.max(keywords).or_else(|| {
            query
                .split_whitespace()
                .all(|word| {
                    match_score(self.label, word)
                        .max(match_score(self.keywords, word))
                        .is_some()
                })
                .then_some(SCATTERED_WORDS_SCORE)
        })
    }
}

pub fn palette_commands() -> Vec<PaletteCommand> {
    use PaletteCommand as C;
    vec![
        C::new(
            "New message",
            "compose write 새 메일 작성",
            IconName::SquarePen,
            Some("⌘N"),
            ComposeNew,
        ),
        C::new(
            "Go to Mail",
            "inbox 메일 받은편지함",
            IconName::Inbox,
            Some("⌘1"),
            SwitchToMail,
        ),
        C::new(
            "Go to Calendar",
            "schedule 캘린더 일정",
            IconName::Calendar,
            Some("⌘2"),
            SwitchToCalendar,
        ),
        C::new(
            "Open in new window",
            "viewer separate 새 창 열기",
            IconName::External,
            Some("⌘O"),
            OpenInNewWindow,
        ),
        C::new(
            "Close conversation",
            "clear empty reader deselect 닫기 비우기",
            IconName::X,
            None,
            CloseConversation,
        ),
        C::new(
            "Search mail",
            "find 검색 찾기",
            IconName::Search,
            Some("⌘F"),
            FocusSearch,
        ),
        C::new(
            "Mark as done",
            "archive 완료 보관",
            IconName::Check,
            Some("E"),
            ToggleDone,
        ),
        C::new(
            "Snooze",
            "later remind 나중에 미루기",
            IconName::Clock,
            Some("H"),
            SnoozeThread,
        ),
        C::new(
            "Move to folder",
            "file label 폴더 이동 라벨",
            IconName::Folder,
            Some("V"),
            MoveToFolder,
        ),
        C::new(
            "Mark as spam",
            "not junk 스팸 신고 해제",
            IconName::AlertCircle,
            Some("!"),
            MarkAsSpam,
        ),
        C::new(
            "Move to Trash",
            "delete 휴지통 삭제",
            IconName::Trash,
            Some("#"),
            MoveToTrash,
        ),
        C::new(
            "Delete forever",
            "erase permanently 영구 삭제",
            IconName::Trash,
            Some("⌥⌘⌫"),
            DeleteForever,
        ),
        C::new(
            "Empty Trash",
            "erase deleted 휴지통 비우기",
            IconName::Trash,
            Some("⇧⌘⌫"),
            EmptyTrash,
        ),
        C::new(
            "Empty Spam",
            "erase junk 스팸 비우기",
            IconName::AlertCircle,
            Some("⌥⌘J"),
            EmptySpam,
        ),
        C::new(
            "Reply",
            "respond 답장",
            IconName::Reply,
            Some("R"),
            ReplyThread,
        ),
        C::new(
            "Reply all",
            "respond everyone 전체 답장",
            IconName::ReplyAll,
            Some("A"),
            ReplyAllThread,
        ),
        C::new(
            "Forward",
            "send on 전달",
            IconName::Forward,
            Some("F"),
            ForwardThread,
        ),
        C::new(
            "Expand or collapse selected conversation",
            "thread messages replies list 대화 스레드 메시지 펼치기 접기",
            IconName::ChevronRight,
            None,
            ToggleThreadMessages,
        ),
        C::new(
            "Show or hide quoted text",
            "show hide quote 인용문 펼치기",
            IconName::Quote,
            Some("X"),
            ToggleQuotes,
        ),
        C::new(
            "Original or simplified view",
            "original html source design webview 원본 보기",
            IconName::FileText,
            Some("⇧⌘O"),
            ToggleOriginalHtml,
        ),
        C::new(
            "Show attachments",
            "files documents conversation 첨부파일 모두 보기",
            IconName::Paperclip,
            None,
            ShowAttachments,
        ),
        C::new(
            "Export message",
            "save eml download 메일 내보내기 저장",
            IconName::Download,
            Some("⌘S"),
            ExportMessage,
        ),
        C::new(
            "Next inbox filter",
            "cycle active done both all 필터 완료 전체",
            IconName::Filter,
            Some("D"),
            CycleInboxFilter,
        ),
        C::new(
            "Show or hide sidebar",
            "folders panel 사이드바 폴더",
            IconName::PanelLeft,
            Some("⌘\\"),
            ToggleSidebar,
        ),
        C::new(
            "Show or hide My Day",
            "today agenda 오늘 하루",
            IconName::CalendarClock,
            Some("⇧⌘D"),
            ToggleMyDayDrawer,
        ),
        C::new(
            "Comfortable or compact list",
            "density dense 밀도 촘촘",
            IconName::List,
            Some("⇧⌘L"),
            ToggleThreadListDensity,
        ),
        C::new(
            "Sync now",
            "refresh fetch 동기화 새로고침",
            IconName::RefreshCw,
            Some("⌘R"),
            SyncNow,
        ),
        C::new(
            "Undo",
            "revert 되돌리기 취소",
            IconName::Undo,
            Some("⌘Z"),
            UndoLastAction,
        ),
        C::new(
            "Light or dark appearance",
            "theme 테마 다크 라이트",
            IconName::Moon,
            Some("⇧⌘T"),
            ToggleTheme,
        ),
        C::new(
            "Settings",
            "preferences 설정 환경설정",
            IconName::Settings,
            Some("⌘,"),
            OpenSettings,
        ),
        C::new(
            "Add account",
            "connect gmail icloud fastmail imap caldav 계정 추가 연결",
            IconName::UserPlus,
            Some("⇧⌘A"),
            AddAccount,
        ),
        C::new(
            "Check for updates",
            "software version upgrade 업데이트 확인 버전",
            IconName::Download,
            None,
            CheckForUpdates,
        ),
        C::new(
            "New event",
            "create meeting 새 일정 만들기",
            IconName::Plus,
            Some("⇧⌘N"),
            CreateEvent,
        ),
        C::new(
            "Go to today",
            "calendar now 오늘",
            IconName::Calendar,
            Some("T"),
            CalendarToday,
        ),
        C::new(
            "Day view",
            "calendar 일간",
            IconName::Calendar,
            Some("1"),
            CalendarDayView,
        ),
        C::new(
            "Work week view",
            "calendar 평일 주간",
            IconName::Calendar,
            Some("2"),
            CalendarWorkWeekView,
        ),
        C::new(
            "Week view",
            "calendar 주간",
            IconName::Calendar,
            Some("3"),
            CalendarWeekView,
        ),
        C::new(
            "Month view",
            "calendar 월간",
            IconName::Calendar,
            Some("4"),
            CalendarMonthView,
        ),
    ]
}

/// The commands of the AI features that the user left on.
fn ai_commands(cx: &App) -> impl Iterator<Item = PaletteCommand> {
    use PaletteCommand as C;
    let commands = [
        (
            AiCapability::SidebarChat,
            C::new(
                "Toggle AI Chat",
                "show hide ask assistant panel 채팅 대화 질문",
                IconName::Chat,
                Some("⌘J"),
                ToggleAiChat,
            ),
        ),
        (
            AiCapability::ThreadSummary,
            C::new(
                "Summarize conversation",
                "ai summary catch up thread 요약 정리",
                IconName::FileText,
                None,
                SummarizeConversation,
            ),
        ),
        (
            AiCapability::EventExtraction,
            C::new(
                "Extract event from message",
                "ai calendar meeting invite 일정 추출 등록",
                IconName::CalendarClock,
                None,
                ExtractEvent,
            ),
        ),
        (
            AiCapability::NaturalLanguageSearch,
            C::new(
                "Search with AI",
                "natural language find filter 자연어 검색",
                IconName::Search,
                None,
                SearchWithAi,
            ),
        ),
    ];
    let offered =
        commands.map(|(capability, command)| ai::offers(capability, cx).then_some(command));
    offered.into_iter().flatten()
}

pub enum PaletteEvent {
    Dismissed,
    Run(Box<dyn Action>),
}

pub struct CommandPalette {
    input: Entity<TextInput>,
    commands: Vec<PaletteCommand>,
    matches: Vec<usize>,
    highlighted: usize,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<PaletteEvent> for CommandPalette {}

impl CommandPalette {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextInput::new("Type a command", window, cx).with_borderless(true));
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);
        let mut commands = palette_commands();
        if !supports_embedded_webview() {
            commands.retain(|command| !command.action.partial_eq(&ToggleOriginalHtml));
        }
        commands.extend(ai_commands(cx));
        let matches = (0..commands.len()).collect();
        Self {
            input,
            commands,
            matches,
            highlighted: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        }
    }

    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).text().to_string()
    }

    pub fn matched_labels(&self) -> Vec<&'static str> {
        self.matches
            .iter()
            .map(|index| self.commands[*index].label)
            .collect()
    }

    pub fn highlighted_label(&self) -> Option<&'static str> {
        self.matches
            .get(self.highlighted)
            .map(|index| self.commands[*index].label)
    }

    fn refilter(&mut self, query: &str) {
        let mut scored: Vec<(u32, usize)> = self
            .commands
            .iter()
            .enumerate()
            .filter_map(|(index, command)| command.score(query).map(|score| (score, index)))
            .collect();
        scored.sort_by_key(|(score, index)| (std::cmp::Reverse(*score), *index));
        self.matches = scored.into_iter().map(|(_, index)| index).collect();
        self.highlighted = 0;
        self.scroll.scroll_to_item(0);
    }

    fn on_input_event(
        &mut self,
        _input: &Entity<TextInput>,
        event: &TextInputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(text) => {
                self.refilter(text);
                cx.notify();
            }
            TextInputEvent::Submitted(_) => self.run_highlighted(cx),
            TextInputEvent::Cancelled => cx.emit(PaletteEvent::Dismissed),
            TextInputEvent::TabPressed
            | TextInputEvent::BackTabPressed
            | TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn run_highlighted(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.matches.get(self.highlighted) {
            cx.emit(PaletteEvent::Run(
                self.commands[*index].action.boxed_clone(),
            ));
        }
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(last) = self.matches.len().checked_sub(1) else {
            return;
        };
        self.highlighted = self.highlighted.saturating_add_signed(delta).min(last);
        self.scroll.scroll_to_item(self.highlighted);
        cx.notify();
    }
}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

/// One line of a list that is filtered by typing.
pub(crate) struct PickerRow {
    pub(crate) id: SharedString,
    pub(crate) icon: IconName,
    pub(crate) label: SharedString,
    pub(crate) shortcut: Option<&'static str>,
    pub(crate) is_highlighted: bool,
}

impl PickerRow {
    pub(crate) fn render(self, cx: &App) -> Stateful<Div> {
        let colors = cx.noon().colors;
        let selector = self.id.clone();
        div()
            .id(self.id)
            .debug_selector(move || selector.to_string())
            .h(px(36.0))
            .mx(px(6.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .rounded(px(noon::Radius::SM))
            .text_size(px(TypeScale::SM))
            .when(self.is_highlighted, |el| el.bg(colors.surface_2))
            .cursor_pointer()
            .child(
                Icon::new(self.icon)
                    .size(16.0)
                    .color(if self.is_highlighted {
                        colors.text_1
                    } else {
                        colors.text_3
                    }),
            )
            .child(div().flex_1().min_w_0().truncate().child(self.label))
            .when_some(self.shortcut, |el, keys| el.child(Kbd::new(keys)))
    }
}

pub(crate) fn picker_list(
    id: &'static str,
    scroll: &ScrollHandle,
    rows: Vec<Stateful<Div>>,
) -> AnyElement {
    div()
        .id(id)
        .max_h(px(360.0))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .py(px(6.0))
        .children(rows)
        .into_any_element()
}

pub(crate) fn picker_empty(message: &'static str, cx: &App) -> AnyElement {
    div()
        .py(px(28.0))
        .flex()
        .justify_center()
        .text_size(px(TypeScale::SM))
        .text_color(cx.noon().colors.text_3)
        .child(message)
        .into_any_element()
}

/// The panel of a list that is filtered by typing. The caller adds the arrow keys.
pub(crate) fn picker_surface(
    icon: IconName,
    input: &Entity<TextInput>,
    list: AnyElement,
    cx: &App,
) -> Div {
    let colors = cx.noon().colors;
    div()
        .key_context(CTX_COMMAND_PALETTE)
        .w_full()
        .flex()
        .justify_center()
        .child(
            ModalSurface::new()
                .max_width(560.0)
                .child(
                    div()
                        .h(px(48.0))
                        .px(px(16.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .border_b_1()
                        .border_color(colors.border)
                        .child(Icon::new(icon).size(16.0).color(colors.text_3))
                        .child(div().flex_1().min_w_0().child(input.clone()))
                        .child(Kbd::new("esc")),
                )
                .child(list),
        )
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .matches
            .iter()
            .enumerate()
            .map(|(position, index)| {
                let command = &self.commands[*index];
                PickerRow {
                    id: SharedString::from(format!("palette-item-{index}")),
                    icon: command.icon,
                    label: command.label.into(),
                    shortcut: command.shortcut,
                    is_highlighted: position == self.highlighted,
                }
                .render(cx)
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if this.highlighted != position {
                        this.highlighted = position;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.highlighted = position;
                    this.run_highlighted(cx);
                }))
            })
            .collect();
        let list = if rows.is_empty() {
            picker_empty("No commands match", cx)
        } else {
            picker_list("palette-list", &self.scroll, rows)
        };
        picker_surface(IconName::Search, &self.input, list, cx)
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_highlight(1, cx)))
    }
}
