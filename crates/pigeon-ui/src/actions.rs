use gpui::{App, Global, KeyBinding, Menu, MenuItem, OsAction, SystemMenuType, actions};
use pigeon_ai::AiCapability;

use crate::ai;

pub const CTX_ROOT: &str = "PigeonRoot";
pub const CTX_ONBOARDING: &str = "OnboardingRoot";
pub const CTX_TEXT_INPUT: &str = "TextInput";
pub const CTX_IME_COMPOSING: &str = "ImeComposing";
pub const CTX_COMMAND_PALETTE: &str = "CommandPalette";
pub const CTX_ACCOUNT_SETUP: &str = "AccountSetup";
pub const CTX_SETTINGS: &str = "SettingsRoot";
pub const CTX_ALERT: &str = "AlertRoot";
pub const CTX_RECOVERY: &str = "RecoveryRoot";
pub const CTX_UPDATE: &str = "UpdateWindow";
pub const CTX_COMPOSER: &str = "Composer";
pub const CTX_COMPOSER_WINDOW: &str = "ComposerWindow";
pub const CTX_EDITOR_WINDOW: &str = "EventEditorWindow";
pub const CTX_VIEWER: &str = "EventViewer";
pub const CTX_POPOVER: &str = "Popover";
pub const CTX_SNOOZE_SCHEDULE: &str = "SnoozeSchedule";
pub const CTX_EVENT_EDITOR: &str = "EventEditor";
pub const CTX_MULTILINE_INPUT: &str = "MultilineInput";
pub const CTX_RECIPIENT_FIELD: &str = "RecipientField";
/// A text field of several lines in which Return sends the text.
pub const CTX_SUBMITS_ON_RETURN: &str = "SubmitsOnReturn";
pub const CTX_AI_CHAT: &str = "AiChat";

/// Opens the tab at this place in the sidebar of Settings, counted from zero.
#[derive(Debug, Clone, PartialEq, Eq, gpui::Action)]
#[action(namespace = pigeon, no_json)]
pub struct ShowSettingsTab(pub usize);

/// Unmodified keys only fire while no text field, palette, modal, composer, popover, or chat owns
/// focus, so typing (including Hangul IME composition) never triggers a shortcut.
pub const SINGLE_KEY_CONTEXT: &str =
    "PigeonRoot && !TextInput && !CommandPalette && !Composer && !Popover && !AiChat";

const ANY_WINDOW_CONTEXT: &str = "PigeonRoot || OnboardingRoot || SettingsRoot || AlertRoot || \
                                  ComposerWindow || EventEditorWindow || EventViewer || \
                                  UpdateWindow || RecoveryRoot";
/// The main window, and the windows for one message, event or conversation.
const MAILBOX_WINDOW_CONTEXT: &str =
    "PigeonRoot || ComposerWindow || EventEditorWindow || EventViewer";
const SETTINGS_KEY_CONTEXT: &str = "PigeonRoot || ComposerWindow || EventEditorWindow || \
                                    EventViewer || SettingsRoot || UpdateWindow";
const WORKSPACE_OR_SETTINGS_CONTEXT: &str = "PigeonRoot || SettingsRoot";
const PROVIDER_LIST_CONTEXT: &str = "AccountSetup && !TextInput";
const EVENT_EDITOR_CONTROL_CONTEXT: &str = "EventEditor && !TextInput";
const MAIL_CONTROL_CONTEXT: &str =
    "MailView && !TextInput && !CommandPalette && !Composer && !Popover";
const AI_CHAT_CONTROL_CONTEXT: &str = "AiChat && !TextInput";
const SETTINGS_TABS_CONTEXT: &str = "SettingsRoot && !TextInput";
const RECOVERY_CONTROL_CONTEXT: &str = "RecoveryRoot && !TextInput";

actions!(
    pigeon,
    [
        ComposeNew,
        OpenInNewWindow,
        ToggleCommandPalette,
        OpenSettings,
        AddAccount,
        ShowAbout,
        CheckForUpdates,
        ShowMainWindow,
        ZoomWindow,
        PrevSettingsTab,
        NextSettingsTab,
        PrevControl,
        NextControl,
        SwitchToMail,
        SwitchToCalendar,
        ToggleSidebar,
        ToggleMyDayDrawer,
        ToggleAiChat,
        SummarizeConversation,
        ExtractEvent,
        SearchWithAi,
        ToggleThreadListDensity,
        FocusSearch,
        SyncNow,
        UndoLastAction,
        ToggleTheme,
        Dismiss,
        QuitApp,
        HideApp,
        HideOtherApps,
        ShowAllApps,
        MinimizeWindow,
        CloseWindow,
        NextThread,
        PrevThread,
        OpenThread,
        ExpandThread,
        CollapseThread,
        ToggleThreadMessages,
        FocusMailList,
        ToggleDone,
        CycleInboxFilter,
        SnoozeThread,
        SnoozePrevDay,
        SnoozeNextDay,
        TogglePin,
        ToggleStar,
        ToggleMute,
        ToggleRead,
        MoveToTrash,
        MoveToFolder,
        MarkAsSpam,
        DeleteForever,
        EmptyTrash,
        EmptySpam,
        ReplyThread,
        ReplyAllThread,
        ForwardThread,
        QuickLookAttachment,
        ShowAttachments,
        ToggleOriginalHtml,
        ToggleQuotes,
        ExportMessage,
        SelectNextThread,
        SelectPrevThread,
        CreateEvent,
        CalendarToday,
        CalendarPrev,
        CalendarNext,
        CalendarDayView,
        CalendarWorkWeekView,
        CalendarWeekView,
        CalendarMonthView,
        SelectPrevItem,
        SelectNextItem,
        ConfirmItem,
        SaveEvent,
        SendMessage,
    ]
);

actions!(
    text_input,
    [
        InputBackspace,
        InputDeleteToLineStart,
        InputDeleteToLineEnd,
        InputDeleteWordLeft,
        InputDeleteWordRight,
        InputDelete,
        InputLeft,
        InputRight,
        InputSelectLeft,
        InputSelectRight,
        InputWordLeft,
        InputWordRight,
        InputSelectWordLeft,
        InputSelectWordRight,
        InputSelectAll,
        InputHome,
        InputEnd,
        InputSelectHome,
        InputSelectEnd,
        InputDocumentStart,
        InputDocumentEnd,
        InputSelectDocumentStart,
        InputSelectDocumentEnd,
        InputUndo,
        InputRedo,
        InputPaste,
        InputCopy,
        InputCut,
        InputSubmit,
        InputTab,
        InputBackTab,
        InputCancel,
        InputShowCharacterPalette,
    ]
);

actions!(
    multiline_input,
    [
        InputNewline,
        InputLineUp,
        InputLineDown,
        InputSelectLineUp,
        InputSelectLineDown,
        InputParagraphUp,
        InputParagraphDown,
        InputSelectParagraphUp,
        InputSelectParagraphDown,
        InputPageUp,
        InputPageDown,
    ]
);

actions!(
    composer,
    [
        FormatBold,
        FormatItalic,
        FormatStrikethrough,
        FormatCode,
        InsertLink,
        FormatBulletedList,
        FormatNumberedList,
        FormatQuote,
        AttachFiles,
        TogglePreview,
        ShowWritingHelp,
    ]
);

/// Registration order matters: the macOS menu bar shows the first binding registered for an
/// action as its key equivalent, and AppKit then swallows that key app-wide. Every action that
/// appears in [`app_menus`] therefore gets its `cmd-` binding before any single-key alias.
pub fn bind_keys(cx: &mut App) {
    let root = Some(CTX_ROOT);
    cx.bind_keys([
        KeyBinding::new("cmd-n", ComposeNew, Some(MAILBOX_WINDOW_CONTEXT)),
        KeyBinding::new("cmd-shift-n", CreateEvent, Some(MAILBOX_WINDOW_CONTEXT)),
        KeyBinding::new("cmd-o", OpenInNewWindow, root),
        KeyBinding::new("cmd-k", ToggleCommandPalette, root),
        KeyBinding::new("cmd-,", OpenSettings, Some(SETTINGS_KEY_CONTEXT)),
        KeyBinding::new("cmd-1", SwitchToMail, root),
        KeyBinding::new("cmd-2", SwitchToCalendar, root),
        KeyBinding::new("cmd-\\", ToggleSidebar, root),
        KeyBinding::new("cmd-shift-d", ToggleMyDayDrawer, root),
        KeyBinding::new("cmd-shift-l", ToggleThreadListDensity, root),
        KeyBinding::new("cmd-f", FocusSearch, root),
        KeyBinding::new("cmd-r", SyncNow, Some(WORKSPACE_OR_SETTINGS_CONTEXT)),
        KeyBinding::new("cmd-z", UndoLastAction, root),
        KeyBinding::new(
            "cmd-shift-a",
            AddAccount,
            Some(WORKSPACE_OR_SETTINGS_CONTEXT),
        ),
        KeyBinding::new("cmd-shift-t", ToggleTheme, Some(ANY_WINDOW_CONTEXT)),
        KeyBinding::new("cmd-0", ShowMainWindow, None),
        KeyBinding::new("cmd-q", QuitApp, None),
        KeyBinding::new("cmd-h", HideApp, None),
        KeyBinding::new("alt-cmd-h", HideOtherApps, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("escape", Dismiss, Some(ANY_WINDOW_CONTEXT)),
    ]);

    let single = Some(SINGLE_KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("cmd-shift-r", ReplyThread, single),
        KeyBinding::new("alt-cmd-r", ReplyAllThread, single),
        KeyBinding::new("cmd-shift-f", ForwardThread, single),
        KeyBinding::new("cmd-shift-e", ToggleDone, single),
        KeyBinding::new("cmd-shift-h", SnoozeThread, single),
        KeyBinding::new("cmd-shift-i", CycleInboxFilter, single),
        KeyBinding::new("cmd-shift-u", ToggleRead, single),
        KeyBinding::new("cmd-shift-p", TogglePin, single),
        KeyBinding::new("cmd-shift-s", ToggleStar, single),
        KeyBinding::new("cmd-shift-m", ToggleMute, single),
        KeyBinding::new("cmd-shift-o", ToggleOriginalHtml, single),
        KeyBinding::new("alt-cmd-x", ToggleQuotes, single),
        KeyBinding::new("cmd-s", ExportMessage, single),
        KeyBinding::new("cmd-y", QuickLookAttachment, single),
        KeyBinding::new("cmd-backspace", MoveToTrash, single),
        KeyBinding::new("ctrl-cmd-m", MoveToFolder, single),
        KeyBinding::new("cmd-shift-j", MarkAsSpam, single),
        KeyBinding::new("alt-cmd-backspace", DeleteForever, single),
        KeyBinding::new("cmd-shift-backspace", EmptyTrash, single),
        KeyBinding::new("alt-cmd-j", EmptySpam, single),
    ]);
    cx.bind_keys([
        KeyBinding::new("c", ComposeNew, single),
        KeyBinding::new("j", NextThread, single),
        KeyBinding::new("down", NextThread, single),
        KeyBinding::new("k", PrevThread, single),
        KeyBinding::new("up", PrevThread, single),
        KeyBinding::new("enter", OpenThread, single),
        KeyBinding::new("right", ExpandThread, single),
        KeyBinding::new("left", CollapseThread, single),
        KeyBinding::new("e", ToggleDone, single),
        KeyBinding::new("d", CycleInboxFilter, single),
        KeyBinding::new("h", SnoozeThread, single),
        KeyBinding::new("p", TogglePin, single),
        KeyBinding::new("s", ToggleStar, single),
        KeyBinding::new("m", ToggleMute, single),
        KeyBinding::new("u", ToggleRead, single),
        KeyBinding::new("#", MoveToTrash, single),
        KeyBinding::new("shift-3", MoveToTrash, single),
        KeyBinding::new("backspace", MoveToTrash, single),
        KeyBinding::new("r", ReplyThread, single),
        KeyBinding::new("a", ReplyAllThread, single),
        KeyBinding::new("f", ForwardThread, single),
        KeyBinding::new("/", FocusSearch, single),
        KeyBinding::new("space", QuickLookAttachment, single),
        KeyBinding::new("v", MoveToFolder, single),
        KeyBinding::new("!", MarkAsSpam, single),
        KeyBinding::new("shift-1", MarkAsSpam, single),
        KeyBinding::new("x", ToggleQuotes, single),
        KeyBinding::new("shift-j", SelectNextThread, single),
        KeyBinding::new("shift-down", SelectNextThread, single),
        KeyBinding::new("shift-k", SelectPrevThread, single),
        KeyBinding::new("shift-up", SelectPrevThread, single),
        KeyBinding::new("cmd-a", InputSelectAll, single),
        KeyBinding::new("cmd-c", InputCopy, single),
        KeyBinding::new("t", CalendarToday, single),
        KeyBinding::new("[", CalendarPrev, single),
        KeyBinding::new("]", CalendarNext, single),
        KeyBinding::new("1", CalendarDayView, single),
        KeyBinding::new("2", CalendarWorkWeekView, single),
        KeyBinding::new("3", CalendarWeekView, single),
        KeyBinding::new("4", CalendarMonthView, single),
    ]);

    for context in [CTX_COMMAND_PALETTE, CTX_POPOVER] {
        cx.bind_keys([
            KeyBinding::new("up", SelectPrevItem, Some(context)),
            KeyBinding::new("down", SelectNextItem, Some(context)),
        ]);
    }
    cx.bind_keys([
        KeyBinding::new("enter", ConfirmItem, Some(CTX_POPOVER)),
        KeyBinding::new("enter", ConfirmItem, Some(CTX_ALERT)),
        KeyBinding::new("enter", ConfirmItem, Some(CTX_VIEWER)),
        KeyBinding::new("enter", ConfirmItem, Some(CTX_UPDATE)),
        KeyBinding::new("tab", NextControl, Some(CTX_UPDATE)),
        KeyBinding::new("shift-tab", PrevControl, Some(CTX_UPDATE)),
        KeyBinding::new("tab", NextControl, Some(RECOVERY_CONTROL_CONTEXT)),
        KeyBinding::new("shift-tab", PrevControl, Some(RECOVERY_CONTROL_CONTEXT)),
        KeyBinding::new("cmd-backspace", MoveToTrash, Some(CTX_VIEWER)),
        KeyBinding::new("left", SnoozePrevDay, Some(CTX_SNOOZE_SCHEDULE)),
        KeyBinding::new("right", SnoozeNextDay, Some(CTX_SNOOZE_SCHEDULE)),
        KeyBinding::new("tab", NextControl, Some(CTX_SNOOZE_SCHEDULE)),
        KeyBinding::new("shift-tab", PrevControl, Some(CTX_SNOOZE_SCHEDULE)),
        KeyBinding::new("cmd-enter", SendMessage, Some(CTX_COMPOSER)),
        KeyBinding::new("cmd-enter", SaveEvent, Some(CTX_EVENT_EDITOR)),
        KeyBinding::new("tab", NextControl, Some(MAIL_CONTROL_CONTEXT)),
        KeyBinding::new("shift-tab", PrevControl, Some(MAIL_CONTROL_CONTEXT)),
        KeyBinding::new("tab", NextControl, Some(EVENT_EDITOR_CONTROL_CONTEXT)),
        KeyBinding::new("shift-tab", PrevControl, Some(EVENT_EDITOR_CONTROL_CONTEXT)),
    ]);

    let choice = Some(PROVIDER_LIST_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("up", SelectPrevItem, choice),
        KeyBinding::new("shift-tab", SelectPrevItem, choice),
        KeyBinding::new("down", SelectNextItem, choice),
        KeyBinding::new("tab", SelectNextItem, choice),
        KeyBinding::new("enter", ConfirmItem, choice),
    ]);
    let tabs = Some(SETTINGS_TABS_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("up", PrevSettingsTab, tabs),
        KeyBinding::new("down", NextSettingsTab, tabs),
        KeyBinding::new("shift-tab", PrevControl, tabs),
        KeyBinding::new("tab", NextControl, tabs),
        KeyBinding::new("ctrl-shift-tab", PrevSettingsTab, Some(CTX_SETTINGS)),
        KeyBinding::new("ctrl-tab", NextSettingsTab, Some(CTX_SETTINGS)),
    ]);

    let tab_keys = [
        "cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9",
    ];
    cx.bind_keys(
        tab_keys
            .into_iter()
            .enumerate()
            .map(|(index, keys)| KeyBinding::new(keys, ShowSettingsTab(index), Some(CTX_SETTINGS))),
    );

    bind_text_editing_keys(cx);
    bind_composer_keys(cx);
    if ai::offers(AiCapability::SidebarChat, cx) {
        let controls = Some(AI_CHAT_CONTROL_CONTEXT);
        cx.bind_keys([
            KeyBinding::new("cmd-j", ToggleAiChat, root),
            KeyBinding::new("tab", NextControl, controls),
            KeyBinding::new("shift-tab", PrevControl, controls),
        ]);
    }
    if ai::offers(AiCapability::ComposeAssist, cx) {
        cx.bind_keys([KeyBinding::new(
            "cmd-j",
            ShowWritingHelp,
            Some(CTX_COMPOSER),
        )]);
    }
}

/// A binding cannot be taken back alone, so all of them are made again.
pub(crate) fn rebind_keys(cx: &mut App) {
    cx.clear_key_bindings();
    bind_keys(cx);
}

/// macOS reports a shifted digit or symbol key as the character it types, so each of those has a
/// second form.
fn bind_composer_keys(cx: &mut App) {
    let composer = Some(CTX_COMPOSER);
    cx.bind_keys([
        KeyBinding::new("cmd-b", FormatBold, composer),
        KeyBinding::new("cmd-i", FormatItalic, composer),
        KeyBinding::new("cmd-shift-x", FormatStrikethrough, composer),
        KeyBinding::new("cmd-e", FormatCode, composer),
        KeyBinding::new("cmd-`", FormatCode, composer),
        KeyBinding::new("cmd-shift-k", InsertLink, composer),
        KeyBinding::new("cmd-shift-7", FormatNumberedList, composer),
        KeyBinding::new("cmd-&", FormatNumberedList, composer),
        KeyBinding::new("cmd-shift-8", FormatBulletedList, composer),
        KeyBinding::new("cmd-*", FormatBulletedList, composer),
        KeyBinding::new("cmd-shift-.", FormatQuote, composer),
        KeyBinding::new("cmd->", FormatQuote, composer),
        KeyBinding::new("cmd-shift-u", AttachFiles, composer),
        KeyBinding::new("cmd-shift-p", TogglePreview, composer),
    ]);
}

/// The standard AppKit text bindings, including its Emacs-style control keys.
fn bind_text_editing_keys(cx: &mut App) {
    let input = Some(CTX_TEXT_INPUT);
    cx.bind_keys([
        KeyBinding::new("cmd-backspace", InputDeleteToLineStart, input),
        KeyBinding::new("ctrl-k", InputDeleteToLineEnd, input),
        KeyBinding::new("backspace", InputBackspace, input),
        KeyBinding::new("shift-backspace", InputBackspace, input),
        KeyBinding::new("ctrl-h", InputBackspace, input),
        KeyBinding::new("delete", InputDelete, input),
        KeyBinding::new("ctrl-d", InputDelete, input),
        KeyBinding::new("alt-backspace", InputDeleteWordLeft, input),
        KeyBinding::new("ctrl-backspace", InputDeleteWordLeft, input),
        KeyBinding::new("alt-delete", InputDeleteWordRight, input),
        KeyBinding::new("left", InputLeft, input),
        KeyBinding::new("ctrl-b", InputLeft, input),
        KeyBinding::new("right", InputRight, input),
        KeyBinding::new("ctrl-f", InputRight, input),
        KeyBinding::new("shift-left", InputSelectLeft, input),
        KeyBinding::new("shift-right", InputSelectRight, input),
        KeyBinding::new("alt-left", InputWordLeft, input),
        KeyBinding::new("alt-right", InputWordRight, input),
        KeyBinding::new("alt-shift-left", InputSelectWordLeft, input),
        KeyBinding::new("alt-shift-right", InputSelectWordRight, input),
        KeyBinding::new("cmd-a", InputSelectAll, input),
        KeyBinding::new("home", InputHome, input),
        KeyBinding::new("cmd-left", InputHome, input),
        KeyBinding::new("ctrl-a", InputHome, input),
        KeyBinding::new("end", InputEnd, input),
        KeyBinding::new("cmd-right", InputEnd, input),
        KeyBinding::new("ctrl-e", InputEnd, input),
        KeyBinding::new("shift-home", InputSelectHome, input),
        KeyBinding::new("cmd-shift-left", InputSelectHome, input),
        KeyBinding::new("shift-end", InputSelectEnd, input),
        KeyBinding::new("cmd-shift-right", InputSelectEnd, input),
        KeyBinding::new("cmd-up", InputDocumentStart, input),
        KeyBinding::new("cmd-down", InputDocumentEnd, input),
        KeyBinding::new("cmd-shift-up", InputSelectDocumentStart, input),
        KeyBinding::new("cmd-shift-down", InputSelectDocumentEnd, input),
        KeyBinding::new("shift-up", InputSelectDocumentStart, input),
        KeyBinding::new("shift-down", InputSelectDocumentEnd, input),
        KeyBinding::new("cmd-z", InputUndo, input),
        KeyBinding::new("cmd-shift-z", InputRedo, input),
        KeyBinding::new("cmd-v", InputPaste, input),
        KeyBinding::new("cmd-c", InputCopy, input),
        KeyBinding::new("cmd-x", InputCut, input),
        KeyBinding::new("enter", InputSubmit, input),
        KeyBinding::new("tab", InputTab, input),
        KeyBinding::new("shift-tab", InputBackTab, input),
        KeyBinding::new("escape", InputCancel, input),
        KeyBinding::new("ctrl-cmd-space", InputShowCharacterPalette, input),
    ]);

    let multiline = Some(CTX_MULTILINE_INPUT);
    let recipient = Some(CTX_RECIPIENT_FIELD);
    cx.bind_keys([
        KeyBinding::new("enter", InputNewline, multiline),
        KeyBinding::new("shift-enter", InputNewline, multiline),
        KeyBinding::new("enter", InputSubmit, Some(CTX_SUBMITS_ON_RETURN)),
        KeyBinding::new("up", InputLineUp, multiline),
        KeyBinding::new("ctrl-p", InputLineUp, multiline),
        KeyBinding::new("down", InputLineDown, multiline),
        KeyBinding::new("ctrl-n", InputLineDown, multiline),
        KeyBinding::new("shift-up", InputSelectLineUp, multiline),
        KeyBinding::new("shift-down", InputSelectLineDown, multiline),
        KeyBinding::new("alt-up", InputParagraphUp, multiline),
        KeyBinding::new("alt-down", InputParagraphDown, multiline),
        KeyBinding::new("alt-shift-up", InputSelectParagraphUp, multiline),
        KeyBinding::new("alt-shift-down", InputSelectParagraphDown, multiline),
        KeyBinding::new("pageup", InputPageUp, multiline),
        KeyBinding::new("pagedown", InputPageDown, multiline),
        KeyBinding::new("up", SelectPrevItem, recipient),
        KeyBinding::new("down", SelectNextItem, recipient),
    ]);
}

pub fn register_app_actions(cx: &mut App) {
    cx.on_action(|_: &QuitApp, cx| crate::lifecycle::request_quit(cx));
    cx.on_action(|_: &HideApp, cx| cx.hide());
    cx.on_action(|_: &HideOtherApps, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAllApps, cx| cx.unhide_other_apps());
    cx.on_action(|_: &ShowMainWindow, cx| crate::windows::show_main_window(cx));
}

/// What the front window shows, which decides what the menu bar calls its commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuState {
    pub is_sidebar_open: bool,
    pub is_my_day_open: bool,
    /// `None` while the user does without AI Chat.
    pub is_ai_chat_open: Option<bool>,
    pub is_list_dense: bool,
    pub is_simplified: bool,
    pub is_dark: bool,
    pub is_done: bool,
    pub is_unread: bool,
    pub is_pinned: bool,
    pub is_starred: bool,
    pub is_muted: bool,
    pub is_spam: bool,
    pub shows_quotes: bool,
}

impl Default for MenuState {
    fn default() -> Self {
        Self {
            is_sidebar_open: true,
            is_my_day_open: false,
            is_ai_chat_open: None,
            is_list_dense: false,
            is_simplified: false,
            is_dark: true,
            is_done: false,
            is_unread: false,
            is_pinned: false,
            is_starred: false,
            is_muted: false,
            is_spam: false,
            shows_quotes: false,
        }
    }
}

#[derive(Default)]
struct ShownMenus(MenuState);

impl Global for ShownMenus {}

pub fn app_menus(state: MenuState) -> Vec<Menu> {
    let title = |is_on: bool, on: &'static str, off: &'static str| if is_on { on } else { off };
    let sidebar = title(state.is_sidebar_open, "Hide Sidebar", "Show Sidebar");
    let my_day = title(state.is_my_day_open, "Hide My Day", "Show My Day");
    let ai_chat = state.is_ai_chat_open.map(|is_open| {
        let name = title(is_open, "Hide AI Chat", "Show AI Chat");
        MenuItem::action(name, ToggleAiChat)
    });
    let density = title(
        state.is_list_dense,
        "Use Comfortable List",
        "Use Compact List",
    );
    let view = title(state.is_simplified, "Original View", "Simplified View");
    let appearance = title(
        state.is_dark,
        "Switch to Light Appearance",
        "Switch to Dark Appearance",
    );
    let done = title(state.is_done, "Reopen", "Mark as Done");
    let read = title(state.is_unread, "Mark as Read", "Mark as Unread");
    let pin = title(state.is_pinned, "Unpin", "Pin");
    let star = title(state.is_starred, "Unstar", "Star");
    let mute = title(state.is_muted, "Unmute", "Mute");
    let spam = title(state.is_spam, "Not Spam", "Mark as Spam");
    let quotes = title(state.shows_quotes, "Hide Quoted Text", "Show Quoted Text");
    vec![
        Menu::new("Pigeon").items([
            MenuItem::action("About Pigeon", ShowAbout),
            MenuItem::action("Check for Updates…", CheckForUpdates),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Pigeon", HideApp),
            MenuItem::action("Hide Others", HideOtherApps),
            MenuItem::action("Show All", ShowAllApps),
            MenuItem::separator(),
            MenuItem::action("Quit Pigeon", QuitApp),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Message", ComposeNew),
            MenuItem::action("New Event", CreateEvent),
            MenuItem::action("Open in New Window", OpenInNewWindow),
            MenuItem::separator(),
            MenuItem::action("Add Account…", AddAccount),
            MenuItem::separator(),
            MenuItem::action("Sync All Accounts", SyncNow),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", UndoLastAction, OsAction::Undo),
            MenuItem::os_action("Redo", InputRedo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", InputCut, OsAction::Cut),
            MenuItem::os_action("Copy", InputCopy, OsAction::Copy),
            MenuItem::os_action("Paste", InputPaste, OsAction::Paste),
            MenuItem::os_action("Select All", InputSelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Find in Mail…", FocusSearch),
        ]),
        Menu::new("View").items(
            [
                MenuItem::action("Mail", SwitchToMail),
                MenuItem::action("Calendar", SwitchToCalendar),
                MenuItem::separator(),
                MenuItem::action("Command Palette…", ToggleCommandPalette),
                MenuItem::separator(),
                MenuItem::action(sidebar, ToggleSidebar),
                MenuItem::action(my_day, ToggleMyDayDrawer),
            ]
            .into_iter()
            .chain(ai_chat)
            .chain([
                MenuItem::action(density, ToggleThreadListDensity),
                MenuItem::action("Next Inbox Filter", CycleInboxFilter),
                MenuItem::action(view, ToggleOriginalHtml),
                MenuItem::action(appearance, ToggleTheme),
            ]),
        ),
        Menu::new("Message").items([
            MenuItem::action("Reply", ReplyThread),
            MenuItem::action("Reply All", ReplyAllThread),
            MenuItem::action("Forward", ForwardThread),
            MenuItem::separator(),
            MenuItem::action(done, ToggleDone),
            MenuItem::action("Snooze…", SnoozeThread),
            MenuItem::separator(),
            MenuItem::action(read, ToggleRead),
            MenuItem::action(pin, TogglePin),
            MenuItem::action(star, ToggleStar),
            MenuItem::action(mute, ToggleMute),
            MenuItem::separator(),
            MenuItem::action(quotes, ToggleQuotes),
            MenuItem::action("Quick Look Attachment", QuickLookAttachment),
            MenuItem::action("Export Message…", ExportMessage),
            MenuItem::separator(),
            MenuItem::action("Move to Folder…", MoveToFolder),
            MenuItem::action(spam, MarkAsSpam),
            MenuItem::action("Move to Trash", MoveToTrash),
            MenuItem::action("Delete Forever…", DeleteForever),
            MenuItem::separator(),
            MenuItem::action("Empty Trash…", EmptyTrash),
            MenuItem::action("Empty Spam…", EmptySpam),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", MinimizeWindow),
            MenuItem::action("Zoom", ZoomWindow),
            MenuItem::separator(),
            MenuItem::action("Main Window", ShowMainWindow),
        ]),
    ]
}

pub fn register_app_menus(cx: &mut App) {
    show_app_menus(MenuState::default(), cx);
}

/// Follows the switch for AI Chat at once, whatever window is in front.
pub(crate) fn offer_ai_chat_in_menus(is_offered: bool, cx: &mut App) {
    let shown = cx.default_global::<ShownMenus>().0;
    let state = MenuState {
        is_ai_chat_open: is_offered.then_some(false),
        ..shown
    };
    show_app_menus(state, cx);
}

/// Names the commands of the menu bar for `state`, unless they have those names already.
pub(crate) fn show_app_menus(state: MenuState, cx: &mut App) {
    let shown = cx.try_global::<ShownMenus>();
    if shown.is_none_or(|shown| shown.0 != state) {
        cx.set_global(ShownMenus(state));
        cx.set_menus(app_menus(state));
    }
}
