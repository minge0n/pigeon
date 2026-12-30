use std::collections::BTreeMap;
use std::sync::LazyLock;

use gpui::{
    Action, App, Global, KeyBinding, KeyBindingContextPredicate, KeyContext, KeybindingKeystroke,
    Keystroke, OperatingSystem, SharedString,
};
use noon::shortcut_text;
use pigeon_ai::AiCapability;

use crate::actions::*;
use crate::ai;
use crate::platform_text::host;
use crate::preferences::{PreferenceStore, Preferences};
use crate::webview::supports_embedded_webview;

/// Moving to Trash also deletes the event in its own window.
const TRASH_CONTEXT: &str = "PigeonRoot && !TextInput && !CommandPalette && !Composer && \
                             !Popover && !AiChat || EventViewer";

/// The key contexts that can be active together, from the window down to the focus.
const SITUATIONS: [&[&str]; 26] = [
    &["PigeonRoot"],
    &["PigeonRoot", "MailView"],
    &["PigeonRoot", "CalendarView"],
    &["PigeonRoot", "TextInput"],
    &["PigeonRoot", "MailView", "TextInput"],
    &["PigeonRoot", "CommandPalette", "TextInput"],
    &["PigeonRoot", "Popover"],
    &["PigeonRoot", "Popover", "TextInput"],
    &["PigeonRoot", "Popover", "SnoozeSchedule"],
    &["PigeonRoot", "AiChat"],
    &["PigeonRoot", "AiChat", "TextInput MultilineInput"],
    &["OnboardingRoot", "AccountSetup"],
    &["OnboardingRoot", "AccountSetup", "TextInput"],
    &["SettingsRoot"],
    &["SettingsRoot", "AccountSetup"],
    &["SettingsRoot", "TextInput"],
    &["AlertRoot"],
    &["ComposerWindow", "Composer"],
    &["ComposerWindow", "Composer", "Popover"],
    &["ComposerWindow", "Composer", "RecipientField", "TextInput"],
    &["ComposerWindow", "Composer", "TextInput MultilineInput"],
    &["EventEditorWindow", "Popover EventEditor"],
    &["EventEditorWindow", "Popover EventEditor", "TextInput"],
    &["EventViewer"],
    &["UpdateWindow"],
    &["RecoveryRoot", "TextInput"],
];

/// No element has this context, so a binding in it never runs.
const NEVER_ACTIVE_CONTEXT: &str = "NeverActive";

/// One place for a key. A command with two of them runs from either.
pub(crate) struct ShortcutKey {
    /// Names the key in the preferences, so it never changes.
    pub(crate) id: &'static str,
    context: &'static str,
    /// The first is the one to show. The others are the same key on another keyboard layout.
    defaults: &'static [&'static str],
    /// Takes the place of `defaults` on Windows and Linux.
    elsewhere: Option<&'static str>,
}

pub(crate) struct ShortcutCommand {
    pub(crate) label: &'static str,
    /// In the order to show them.
    pub(crate) keys: Vec<ShortcutKey>,
    /// The command exists only while the user has this.
    pub(crate) needs: Option<AiCapability>,
    action_name: &'static str,
    action: fn() -> Box<dyn Action>,
}

pub(crate) enum ShortcutRow {
    Command(ShortcutCommand),
    /// What the user can read about but not change.
    Fixed(&'static str, &'static [&'static str]),
}

pub(crate) struct ShortcutGroup {
    pub(crate) title: &'static str,
    pub(crate) rows: Vec<ShortcutRow>,
}

fn key(id: &'static str, context: &'static str, defaults: &'static [&'static str]) -> ShortcutKey {
    ShortcutKey {
        id,
        context,
        defaults,
        elsewhere: None,
    }
}

fn command<A: Action + Default>(
    label: &'static str,
    keys: impl Into<Vec<ShortcutKey>>,
) -> ShortcutRow {
    ShortcutRow::Command(ShortcutCommand {
        label,
        keys: keys.into(),
        needs: None,
        action_name: A::name_for_type(),
        action: || Box::<A>::default(),
    })
}

impl ShortcutRow {
    fn needs(mut self, capability: AiCapability) -> Self {
        if let Self::Command(command) = &mut self {
            command.needs = Some(capability);
        }
        self
    }
}

/// Every shortcut in the order of Settings.
pub(crate) static SHORTCUT_GROUPS: LazyLock<Vec<ShortcutGroup>> = LazyLock::new(|| {
    const ROOT: &str = CTX_ROOT;
    const SINGLE: &str = SINGLE_KEY_CONTEXT;
    use ShortcutRow::Fixed;
    vec![
        ShortcutGroup {
            title: "Navigation",
            rows: vec![
                command::<SwitchToMail>("Mail", [key("mail", ROOT, &["secondary-1"])]),
                command::<SwitchToCalendar>("Calendar", [key("calendar", ROOT, &["secondary-2"])]),
                command::<ToggleCommandPalette>(
                    "Command palette",
                    [key("palette", ROOT, &["secondary-k"])],
                ),
                command::<FocusSearch>(
                    "Find in mail",
                    [
                        key("search", ROOT, &["secondary-f"]),
                        key("search.quick", SINGLE, &["/"]),
                    ],
                ),
                command::<ToggleSidebar>(
                    "Show or hide sidebar",
                    [key("sidebar", ROOT, &["secondary-\\"])],
                ),
                command::<ToggleMyDayDrawer>(
                    "Show or hide My Day",
                    [key("my-day", ROOT, &["secondary-shift-d"])],
                ),
                command::<ToggleAiChat>(
                    "Show or hide AI Chat",
                    [key("ai-chat", ROOT, &["secondary-j"])],
                )
                .needs(AiCapability::SidebarChat),
                command::<ToggleThreadListDensity>(
                    "Comfortable or compact list",
                    [key("density", ROOT, &["secondary-shift-l"])],
                ),
                command::<ToggleTheme>(
                    "Light or dark appearance",
                    [key(
                        "appearance",
                        ANY_WINDOW_CONTEXT,
                        &["secondary-shift-t"],
                    )],
                ),
                command::<SyncNow>(
                    "Sync all accounts",
                    [key("sync", WORKSPACE_OR_SETTINGS_CONTEXT, &["secondary-r"])],
                ),
                command::<AddAccount>(
                    "Add account",
                    [key(
                        "add-account",
                        WORKSPACE_OR_SETTINGS_CONTEXT,
                        &["secondary-shift-a"],
                    )],
                ),
                command::<OpenInNewWindow>(
                    "Open in new window",
                    [key("new-window", ROOT, &["secondary-o"])],
                ),
                command::<OpenSettings>(
                    "Settings",
                    [key("settings", SETTINGS_KEY_CONTEXT, &["secondary-,"])],
                ),
            ],
        },
        ShortcutGroup {
            title: "Mail",
            rows: vec![
                command::<NextThread>("Next conversation", [key("next.quick", SINGLE, &["j"])]),
                command::<PrevThread>(
                    "Previous conversation",
                    [key("previous.quick", SINGLE, &["k"])],
                ),
                command::<ExpandThread>(
                    "Expand conversation",
                    [key("expand.quick", SINGLE, &["right"])],
                ),
                command::<CollapseThread>(
                    "Collapse conversation",
                    [key("collapse.quick", SINGLE, &["left"])],
                ),
                command::<SelectNextThread>(
                    "Select next conversation too",
                    [key("select-next.quick", SINGLE, &["shift-j"])],
                ),
                command::<SelectPrevThread>(
                    "Select previous conversation too",
                    [key("select-previous.quick", SINGLE, &["shift-k"])],
                ),
                command::<ToggleDone>(
                    "Mark done or reopen",
                    [
                        key("done.quick", SINGLE, &["e"]),
                        key("done", SINGLE, &["secondary-shift-e"]),
                    ],
                ),
                command::<SnoozeThread>(
                    "Snooze",
                    [
                        key("snooze.quick", SINGLE, &["h"]),
                        key("snooze", SINGLE, &["secondary-shift-h"]),
                    ],
                ),
                command::<CycleInboxFilter>(
                    "Next inbox filter",
                    [
                        key("filter.quick", SINGLE, &["d"]),
                        key("filter", SINGLE, &["secondary-shift-i"]),
                    ],
                ),
                command::<TogglePin>(
                    "Pin",
                    [
                        key("pin.quick", SINGLE, &["p"]),
                        key("pin", SINGLE, &["secondary-shift-p"]),
                    ],
                ),
                command::<ToggleStar>(
                    "Star",
                    [
                        key("star.quick", SINGLE, &["s"]),
                        key("star", SINGLE, &["secondary-shift-s"]),
                    ],
                ),
                command::<ToggleMute>(
                    "Mute",
                    [
                        key("mute.quick", SINGLE, &["m"]),
                        key("mute", SINGLE, &["secondary-shift-m"]),
                    ],
                ),
                command::<ToggleRead>(
                    "Read or unread",
                    [
                        key("read.quick", SINGLE, &["u"]),
                        key("read", SINGLE, &["secondary-shift-u"]),
                    ],
                ),
                command::<MoveToFolder>(
                    "Move to folder",
                    [
                        key("move.quick", SINGLE, &["v"]),
                        ShortcutKey {
                            elsewhere: Some("ctrl-shift-v"),
                            ..key("move", SINGLE, &["ctrl-cmd-m"])
                        },
                    ],
                ),
                command::<MarkAsSpam>(
                    "Spam or not spam",
                    [
                        key("spam.quick", SINGLE, &["!", "shift-1"]),
                        key("spam", SINGLE, &["secondary-shift-j"]),
                    ],
                ),
                command::<MoveToTrash>(
                    "Move to Trash",
                    [
                        key("trash.quick", SINGLE, &["#", "shift-3"]),
                        key("trash", TRASH_CONTEXT, &["secondary-backspace"]),
                        key("trash.backspace", SINGLE, &["backspace"]),
                    ],
                ),
                command::<DeleteForever>(
                    "Delete forever",
                    [key("delete-forever", SINGLE, &["alt-secondary-backspace"])],
                ),
                command::<EmptyTrash>(
                    "Empty Trash",
                    [key("empty-trash", SINGLE, &["secondary-shift-backspace"])],
                ),
                command::<EmptySpam>(
                    "Empty Spam",
                    [key("empty-spam", SINGLE, &["alt-secondary-j"])],
                ),
                command::<QuickLookAttachment>(
                    concat!(host!(preview_file), " attachment"),
                    [
                        key("attachment-preview.quick", SINGLE, &["space"]),
                        key("attachment-preview", SINGLE, &["secondary-y"]),
                    ],
                ),
                command::<ToggleQuotes>(
                    "Show or hide quoted text",
                    [
                        key("quotes.quick", SINGLE, &["x"]),
                        key("quotes", SINGLE, &["alt-secondary-x"]),
                    ],
                ),
                command::<ToggleOriginalHtml>(
                    "Original or simplified view",
                    [key("original-view", SINGLE, &["secondary-shift-o"])],
                ),
                command::<ExportMessage>(
                    "Export message",
                    [key("export", SINGLE, &["secondary-s"])],
                ),
                command::<UndoLastAction>(
                    "Undo mail or calendar action",
                    [key("undo", ROOT, &["secondary-z"])],
                ),
                Fixed("Copy selected text", &["⌘C"]),
            ],
        },
        ShortcutGroup {
            title: "Messages",
            rows: vec![
                command::<ComposeNew>(
                    "New message",
                    [
                        key("new-message", MAILBOX_WINDOW_CONTEXT, &["secondary-n"]),
                        key("new-message.quick", SINGLE, &["c"]),
                    ],
                ),
                command::<ReplyThread>(
                    "Reply",
                    [
                        key("reply.quick", SINGLE, &["r"]),
                        key("reply", SINGLE, &["secondary-shift-r"]),
                    ],
                ),
                command::<ReplyAllThread>(
                    "Reply all",
                    [
                        key("reply-all.quick", SINGLE, &["a"]),
                        key("reply-all", SINGLE, &["alt-secondary-r"]),
                    ],
                ),
                command::<ForwardThread>(
                    "Forward",
                    [
                        key("forward.quick", SINGLE, &["f"]),
                        key("forward", SINGLE, &["secondary-shift-f"]),
                    ],
                ),
                command::<SendMessage>("Send", [key("send", CTX_COMPOSER, &["secondary-enter"])]),
                command::<AttachFiles>(
                    "Attach files",
                    [key("attach", CTX_COMPOSER, &["secondary-shift-u"])],
                ),
                command::<ShowWritingHelp>(
                    "Writing help",
                    [key("writing-help", CTX_COMPOSER, &["secondary-j"])],
                )
                .needs(AiCapability::ComposeAssist),
                Fixed("Save draft and close", &["esc"]),
            ],
        },
        ShortcutGroup {
            title: "Calendar",
            rows: vec![
                command::<CreateEvent>(
                    "New event",
                    [key(
                        "new-event",
                        MAILBOX_WINDOW_CONTEXT,
                        &["secondary-shift-n"],
                    )],
                ),
                command::<SaveEvent>(
                    "Save event",
                    [key("save-event", CTX_EVENT_EDITOR, &["secondary-enter"])],
                ),
                command::<CalendarToday>("Today", [key("today.quick", SINGLE, &["t"])]),
                command::<CalendarPrev>(
                    "Previous period",
                    [key("calendar-previous.quick", SINGLE, &["["])],
                ),
                command::<CalendarNext>(
                    "Next period",
                    [key("calendar-next.quick", SINGLE, &["]"])],
                ),
                command::<CalendarDayView>("Day", [key("day.quick", SINGLE, &["1"])]),
                command::<CalendarWorkWeekView>(
                    "Work Week",
                    [key("work-week.quick", SINGLE, &["2"])],
                ),
                command::<CalendarWeekView>("Week", [key("week.quick", SINGLE, &["3"])]),
                command::<CalendarMonthView>("Month", [key("month.quick", SINGLE, &["4"])]),
                Fixed("Edit selected event", &["↵"]),
                Fixed("Drag in 5-minute steps", &["⌥ drag"]),
                Fixed("Cancel a drag", &["esc"]),
            ],
        },
        // macOS reports a shifted digit or symbol key as the character it types, so each of those
        // has a second form.
        ShortcutGroup {
            title: "Formatting",
            rows: vec![
                command::<FormatBold>("Bold", [key("bold", CTX_COMPOSER, &["secondary-b"])]),
                command::<FormatItalic>("Italic", [key("italic", CTX_COMPOSER, &["secondary-i"])]),
                command::<FormatStrikethrough>(
                    "Strikethrough",
                    [key("strikethrough", CTX_COMPOSER, &["secondary-shift-x"])],
                ),
                command::<FormatCode>(
                    "Code",
                    [key("code", CTX_COMPOSER, &["secondary-e", "secondary-`"])],
                ),
                command::<InsertLink>("Link", [key("link", CTX_COMPOSER, &["secondary-shift-k"])]),
                command::<FormatBulletedList>(
                    "Bulleted list",
                    [key(
                        "bulleted-list",
                        CTX_COMPOSER,
                        &["secondary-shift-8", "secondary-*"],
                    )],
                ),
                command::<FormatNumberedList>(
                    "Numbered list",
                    [key(
                        "numbered-list",
                        CTX_COMPOSER,
                        &["secondary-shift-7", "secondary-&"],
                    )],
                ),
                command::<FormatQuote>(
                    "Quote",
                    [key(
                        "quote",
                        CTX_COMPOSER,
                        &["secondary-shift-.", "secondary->"],
                    )],
                ),
                command::<TogglePreview>(
                    "Write or Preview",
                    [key("preview", CTX_COMPOSER, &["secondary-shift-p"])],
                ),
                Fixed("Undo or redo typing", &["⌘Z", "⇧⌘Z"]),
            ],
        },
    ]
});

/// What the keys of each [`ShortcutKey`] are now.
struct ActiveShortcuts {
    /// Only the choices that work. An empty text is a key that the user gave to another command.
    custom: BTreeMap<&'static str, String>,
    bindings: BTreeMap<&'static str, Vec<KeyBinding>>,
    /// The bindings that nobody can change.
    fixed: Vec<KeyBinding>,
}

impl Global for ActiveShortcuts {}

fn commands() -> impl Iterator<Item = &'static ShortcutCommand> {
    let rows = SHORTCUT_GROUPS.iter().flat_map(|group| &group.rows);
    rows.filter_map(|row| match row {
        ShortcutRow::Command(command) => Some(command),
        ShortcutRow::Fixed(..) => None,
    })
}

fn every_key() -> impl Iterator<Item = (&'static ShortcutCommand, &'static ShortcutKey)> {
    commands().flat_map(|command| command.keys.iter().map(move |key| (command, key)))
}

/// The command that the key with this ID runs.
pub(crate) fn command_of(id: &str) -> Option<&'static ShortcutCommand> {
    every_key()
        .find(|(_, key)| key.id == id)
        .map(|(command, _)| command)
}

fn stroke(binding: &KeyBinding) -> &KeybindingKeystroke {
    &binding.keystrokes()[0]
}

fn is_same_key(a: &KeyBinding, b: &KeyBinding) -> bool {
    is_same_stroke(stroke(a).inner(), stroke(b).inner())
}

/// GPUI finds a binding by these two. The character that a key types is not a part of a binding,
/// but a file can name one, as in `e->x`.
fn is_same_stroke(a: &Keystroke, b: &Keystroke) -> bool {
    a.key == b.key && a.modifiers == b.modifiers
}

/// Whether some place in the app hears both bindings.
fn overlaps(a: &KeyBinding, b: &KeyBinding) -> bool {
    SITUATIONS.iter().any(|situation| {
        let contexts = contexts(situation);
        is_active(a, &contexts) && is_active(b, &contexts)
    })
}

fn contexts(situation: &[&str]) -> Vec<KeyContext> {
    let parsed = situation.iter().map(|context| KeyContext::parse(context));
    parsed
        .collect::<Result<_, _>>()
        .expect("the key contexts of Pigeon are valid")
}

fn is_active(binding: &KeyBinding, contexts: &[KeyContext]) -> bool {
    let predicate = binding.predicate();
    predicate.is_none_or(|predicate| predicate.depth_of(contexts).is_some())
}

fn works_while_typing(binding: &KeyBinding) -> bool {
    SITUATIONS.iter().any(|situation| {
        let is_text = situation
            .last()
            .is_some_and(|it| it.starts_with(CTX_TEXT_INPUT));
        is_text && is_active(binding, &contexts(situation))
    })
}

impl ShortcutCommand {
    /// The ID that the keys of this command begin with.
    pub(crate) fn id(&self) -> &'static str {
        let first = self.keys[0].id;
        first.split_once('.').map_or(first, |(id, _)| id)
    }

    pub(crate) fn runs(&self, action: &dyn Action) -> bool {
        self.action_name == action.name()
    }

    /// Whether the user can have this command now. Settings never name one that they cannot.
    pub(crate) fn is_offered(&self, cx: &App) -> bool {
        let needs_two_views = self.runs(&ToggleOriginalHtml);
        (!needs_two_views || supports_embedded_webview())
            && self.needs.is_none_or(|it| ai::offers(it, cx))
    }

    fn bind(&self, keys: &str, context: &str, cx: &App) -> Option<KeyBinding> {
        let context = KeyBindingContextPredicate::parse(context)
            .expect("the key contexts of Pigeon are valid");
        let action = (self.action)();
        KeyBinding::load(keys, action, Some(context.into()), false, None, cx).ok()
    }

    fn default_bindings(&self, key: &ShortcutKey, cx: &App) -> Vec<KeyBinding> {
        let defaults = match &key.elsewhere {
            Some(elsewhere) if !cx.platform_info().is_mac() => std::slice::from_ref(elsewhere),
            _ => key.defaults,
        };
        let bindings = defaults.iter().map(|keys| {
            self.bind(keys, key.context, cx)
                .expect("the default shortcuts are valid")
        });
        bindings.collect()
    }

    fn bindings(
        &self,
        key: &ShortcutKey,
        custom: &BTreeMap<&'static str, String>,
        cx: &App,
    ) -> Vec<KeyBinding> {
        match custom.get(key.id) {
            None => self.default_bindings(key, cx),
            Some(keys) if keys.is_empty() => Vec::new(),
            Some(keys) => self.bind(keys, key.context, cx).into_iter().collect(),
        }
    }
}

/// Why a key cannot be a shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Unsupported,
    TypesText,
    EditsText,
    /// Pigeon needs it for the command with this name.
    Fixed(String),
}

impl Refusal {
    pub(crate) fn message(&self, keys: &str, cx: &App) -> SharedString {
        let is_mac = cx.platform_info().is_mac();
        let modifier = if is_mac { "⌘ or ⌃" } else { "Ctrl" };
        match self {
            Self::Unsupported => "This key can't be a shortcut. Try another one.".into(),
            Self::TypesText => format!(
                "{keys} is for typing, and this shortcut also works in text fields. Add {modifier}."
            )
            .into(),
            Self::EditsText => format!("{keys} is for editing text. Try another key.").into(),
            Self::Fixed(name) => format!("{keys} always means “{name}”. Try another key.").into(),
        }
    }
}

/// `pigeon::CloseWindow` is `Close window` to people.
fn readable_name(action_name: &str) -> String {
    let name = action_name.rsplit("::").next().unwrap_or(action_name);
    let mut words = String::new();
    for letter in name.chars() {
        if letter.is_uppercase() && !words.is_empty() {
            words.push(' ');
            words.extend(letter.to_lowercase());
        } else {
            words.push(letter);
        }
    }
    words
}

fn is_known_key(key: &str) -> bool {
    const NAMED_KEYS: [&str; 15] = [
        "backspace",
        "delete",
        "down",
        "end",
        "enter",
        "escape",
        "home",
        "insert",
        "left",
        "pagedown",
        "pageup",
        "right",
        "space",
        "tab",
        "up",
    ];
    key.chars().count() == 1 || is_function_key(key) || NAMED_KEYS.contains(&key)
}

fn is_function_key(key: &str) -> bool {
    let number = key.strip_prefix('f');
    number.is_some_and(|number| number.parse::<u8>().is_ok())
}

/// Whether the keystroke is a command and never text, wherever it is pressed.
fn is_command_key(keystroke: &KeybindingKeystroke) -> bool {
    let modifiers = &keystroke.inner().modifiers;
    modifiers.platform || modifiers.control
}

fn types_text(keystroke: &KeybindingKeystroke, os: OperatingSystem) -> bool {
    // Option types the other symbols of a key on macOS.
    let is_menu_key = keystroke.inner().modifiers.alt && os != OperatingSystem::Mac;
    !is_command_key(keystroke) && !is_menu_key && !is_function_key(&keystroke.inner().key)
}

/// Why `binding` cannot be, whatever the other commands use. Each command may have its default.
fn refusal(binding: &KeyBinding, fixed: &[KeyBinding], cx: &App) -> Option<Refusal> {
    let keystroke = stroke(binding);
    let modifiers = &keystroke.inner().modifiers;
    let is_windows_key = modifiers.platform && !cx.platform_info().is_mac();
    if modifiers.function || is_windows_key || !is_known_key(&keystroke.inner().key) {
        return Some(Refusal::Unsupported);
    }
    let closes_window = modifiers.alt && keystroke.inner().key == "f4";
    if closes_window && !cx.platform_info().is_mac() {
        return Some(Refusal::Fixed("Close window".to_string()));
    }
    let same = fixed.iter().filter(|it| is_same_key(it, binding));
    for taken in same {
        let name = taken.action().name();
        let edits_text = name.starts_with("text_input::") || name.starts_with("multiline_input::");
        if edits_text && (is_command_key(keystroke) || overlaps(taken, binding)) {
            return Some(Refusal::EditsText);
        }
        if overlaps(taken, binding) {
            return Some(Refusal::Fixed(readable_name(name)));
        }
    }
    (works_while_typing(binding) && types_text(keystroke, cx.platform_info().os))
        .then_some(Refusal::TypesText)
}

/// The saved choices that work together. A file can hold anything, so every other choice gives way
/// to the default, and no key ends up with two commands.
fn resolve(
    saved: &BTreeMap<String, String>,
    fixed: &[KeyBinding],
    cx: &App,
) -> BTreeMap<&'static str, String> {
    let mut custom = BTreeMap::new();
    for (command, key) in every_key() {
        let Some(keys) = saved.get(key.id) else {
            continue;
        };
        let is_usable = keys.is_empty()
            || Keystroke::parse_with_os(keys, cx.platform_info().os).is_ok()
                && command.bind(keys, key.context, cx).is_some_and(|binding| {
                    let mut defaults = command.default_bindings(key, cx).into_iter();
                    binding.keystrokes().len() == 1
                        && !defaults.any(|it| is_same_key(&it, &binding))
                        && refusal(&binding, fixed, cx).is_none()
                });
        if is_usable {
            custom.insert(key.id, keys.clone());
        }
    }
    while let Some(id) = colliding_choice(&custom, cx) {
        tracing::warn!(id, "ignoring a custom shortcut that another command has");
        custom.remove(id);
    }
    custom
}

fn colliding_choice(custom: &BTreeMap<&'static str, String>, cx: &App) -> Option<&'static str> {
    let all: Vec<(&'static str, KeyBinding)> = every_key()
        .flat_map(|(command, key)| {
            let bindings = command.bindings(key, custom, cx);
            bindings.into_iter().map(|binding| (key.id, binding))
        })
        .collect();
    let mut chosen = all.iter().filter(|(id, _)| custom.contains_key(id));
    let collides = |(id, binding): &&(&'static str, KeyBinding)| {
        let mut others = all.iter().filter(|(other, _)| other != id);
        others.any(|(_, other)| is_same_key(other, binding) && overlaps(other, binding))
    };
    chosen.find(collides).map(|(id, _)| *id)
}

/// Binds every shortcut that the user can change. The bindings that are there already are the ones
/// that nobody can.
pub(crate) fn bind(cx: &mut App) {
    let fixed: Vec<KeyBinding> = cx.key_bindings().borrow().bindings().cloned().collect();
    let custom = match cx.try_global::<PreferenceStore>() {
        Some(_) => resolve(&Preferences::global(cx).custom_shortcuts, &fixed, cx),
        None => BTreeMap::new(),
    };
    let mut active = BTreeMap::new();
    for command in commands() {
        let is_offered = command.needs.is_none_or(|it| ai::offers(it, cx));
        let mut bindings = Vec::new();
        for key in &command.keys {
            let of_key = command.bindings(key, &custom, cx);
            bindings.extend(of_key.iter().cloned());
            active.insert(key.id, of_key);
        }
        if is_offered {
            bind_command(command, bindings, cx);
        }
    }
    cx.set_global(ActiveShortcuts {
        custom,
        bindings: active,
        fixed,
    });
}

/// The macOS menu bar shows the first binding of an action as its key equivalent, and AppKit then
/// takes that key from the whole app. A bare key would be gone from every text field, so a key with
/// Command goes first. Without one, the first is a sequence, which menus cannot show.
fn bind_command(command: &ShortcutCommand, mut bindings: Vec<KeyBinding>, cx: &mut App) {
    bindings.sort_by_key(|binding| !is_command_key(stroke(binding)));
    if bindings
        .first()
        .is_some_and(|it| !is_command_key(stroke(it)))
    {
        cx.bind_keys(command.bind("escape escape", NEVER_ACTIVE_CONTEXT, cx));
    }
    cx.bind_keys(bindings);
}

/// The keys of the shortcut with this ID, named with the glyphs of Apple. `None` without a key.
pub(crate) fn keys_of(id: &str, cx: &App) -> Option<SharedString> {
    let active = cx.try_global::<ActiveShortcuts>()?;
    let binding = active.bindings.get(id)?.first()?;
    Some(glyphs(stroke(binding), cx.platform_info().os))
}

/// The keys to show next to a control that does the same as `action`.
pub(crate) fn hint(action: &dyn Action, cx: &App) -> Option<SharedString> {
    if let Some(command) = commands().find(|command| command.runs(action)) {
        return command.keys.iter().find_map(|key| keys_of(key.id, cx));
    }
    let keymap = cx.key_bindings();
    let keymap = keymap.borrow();
    let binding = keymap.bindings_for_action(action).next()?;
    Some(glyphs(stroke(binding), cx.platform_info().os))
}

pub(crate) fn is_customized(id: &str, cx: &App) -> bool {
    let active = cx.try_global::<ActiveShortcuts>();
    active.is_some_and(|active| active.custom.contains_key(id))
}

pub(crate) fn has_customized(cx: &App) -> bool {
    commands()
        .filter(|command| command.is_offered(cx))
        .any(|command| command.keys.iter().any(|key| is_customized(key.id, cx)))
}

fn glyphs(keystroke: &KeybindingKeystroke, os: OperatingSystem) -> SharedString {
    let modifiers = keystroke.modifiers();
    let is_mac = os == OperatingSystem::Mac;
    let command = if is_mac {
        modifiers.platform
    } else {
        modifiers.control
    };
    let mut text = String::new();
    for (is_held, glyph) in [
        (is_mac && modifiers.control, '⌃'),
        (modifiers.alt, '⌥'),
        (modifiers.shift, '⇧'),
        (command, '⌘'),
    ] {
        if is_held {
            text.push(glyph);
        }
    }
    text.push_str(&match keystroke.key() {
        "enter" => "↵".to_string(),
        "backspace" => "⌫".to_string(),
        "escape" => "esc".to_string(),
        "delete" => "del".to_string(),
        "left" => "←".to_string(),
        "right" => "→".to_string(),
        "up" => "↑".to_string(),
        "down" => "↓".to_string(),
        "pageup" => "page up".to_string(),
        "pagedown" => "page down".to_string(),
        key if key.chars().count() == 1 || is_function_key(key) => key.to_uppercase(),
        key => key.to_string(),
    });
    text.into()
}

/// The keys of `typed` the way that the host system writes them.
pub(crate) fn typed_text(typed: &Keystroke, cx: &App) -> SharedString {
    let os = cx.platform_info().os;
    let typed = KeybindingKeystroke::from_keystroke(typed.clone());
    shortcut_text(&glyphs(&typed, os), os)
}

/// `typed` in the notation of GPUI, with `secondary-` for the command key of the host system.
fn portable(typed: &Keystroke, os: OperatingSystem) -> String {
    let modifiers = &typed.modifiers;
    let is_mac = os == OperatingSystem::Mac;
    let secondary = if is_mac {
        modifiers.platform
    } else {
        modifiers.control
    };
    let mut text = String::new();
    for (is_held, name) in [
        (is_mac && modifiers.control, "ctrl-"),
        (modifiers.alt, "alt-"),
        (secondary, "secondary-"),
        (modifiers.shift, "shift-"),
    ] {
        if is_held {
            text.push_str(name);
        }
    }
    text + &typed.key
}

/// What `typed` stands for in this app. On some keyboard layouts only Option types a symbol, so ⌥3
/// is the # key there, and it already runs whatever # does.
fn shortcut_key(typed: &Keystroke, cx: &App) -> Keystroke {
    let active = cx.global::<ActiveShortcuts>();
    let defaults = every_key().flat_map(|(command, key)| command.default_bindings(key, cx));
    let known: Vec<KeyBinding> = active
        .bindings
        .values()
        .flatten()
        .cloned()
        .chain(defaults)
        .collect();
    let mut meant = known
        .iter()
        .map(stroke)
        .filter(|known| typed.should_match(known));
    let is_exact = |known: &&KeybindingKeystroke| is_same_stroke(known.inner(), typed);
    match meant.clone().any(|known| is_exact(&known)) {
        true => typed.clone(),
        false => meant
            .next()
            .map_or_else(|| typed.clone(), |known| known.inner().clone()),
    }
}

/// New keys for some shortcuts, which may take them from others.
pub(crate) struct ShortcutChange {
    /// `None` goes back to the default.
    keys: Vec<(&'static str, Option<String>)>,
    /// The shortcuts that have one of the keys now. They end up without a key.
    pub(crate) owners: Vec<&'static str>,
    /// Owners of commands that the user does not have now. They lose the key without a question,
    /// because a question would name them.
    hidden_owners: Vec<&'static str>,
}

impl ShortcutChange {
    fn new(keys: Vec<(&'static str, Option<String>)>, wanted: &[KeyBinding], cx: &App) -> Self {
        let bindings = &cx.global::<ActiveShortcuts>().bindings;
        let others = every_key().filter(|(_, key)| !keys.iter().any(|(id, _)| *id == key.id));
        let is_taken = |(_, key): &(&ShortcutCommand, &ShortcutKey)| {
            bindings[key.id].iter().any(|taken| {
                let mut wanted = wanted.iter();
                wanted.any(|it| is_same_key(it, taken) && overlaps(it, taken))
            })
        };
        let (offered, hidden): (Vec<_>, Vec<_>) = others
            .filter(is_taken)
            .partition(|(command, _)| command.is_offered(cx));
        let ids = |owners: Vec<(&ShortcutCommand, &ShortcutKey)>| {
            owners.into_iter().map(|(_, key)| key.id).collect()
        };
        Self {
            keys,
            owners: ids(offered),
            hidden_owners: ids(hidden),
        }
    }

    /// Gives the shortcut with this ID the keys that the user pressed.
    pub(crate) fn record(id: &'static str, typed: &Keystroke, cx: &App) -> Result<Self, Refusal> {
        let (command, key) = every_key()
            .find(|(_, key)| key.id == id)
            .ok_or(Refusal::Unsupported)?;
        let typed = shortcut_key(typed, cx);
        let keys = portable(&typed, cx.platform_info().os);
        let binding = command
            .bind(&keys, key.context, cx)
            .filter(|binding| {
                matches!(binding.keystrokes(), [only] if is_same_stroke(only.inner(), &typed))
            })
            .ok_or(Refusal::Unsupported)?;

        let defaults = command.default_bindings(key, cx);
        if defaults.iter().any(|it| is_same_key(it, &binding)) {
            return Ok(Self::new(vec![(id, None)], &defaults, cx));
        }
        match refusal(&binding, &cx.global::<ActiveShortcuts>().fixed, cx) {
            Some(refusal) => Err(refusal),
            None => Ok(Self::new(vec![(id, Some(keys))], &[binding], cx)),
        }
    }

    pub(crate) fn reset(command: &ShortcutCommand, cx: &App) -> Self {
        let customized = command.keys.iter().filter(|key| is_customized(key.id, cx));
        let (keys, defaults): (Vec<_>, Vec<_>) = customized
            .map(|key| ((key.id, None), command.default_bindings(key, cx)))
            .unzip();
        Self::new(keys, &defaults.concat(), cx)
    }

    pub(crate) fn save(self, cx: &mut App) {
        let mut custom = cx.global::<ActiveShortcuts>().custom.clone();
        let owners = self.owners.into_iter().chain(self.hidden_owners);
        let taken = owners.map(|id| (id, Some(String::new())));
        for (id, keys) in self.keys.into_iter().chain(taken) {
            match keys {
                Some(keys) => custom.insert(id, keys),
                None => custom.remove(id),
            };
        }
        let custom: BTreeMap<String, String> = custom
            .into_iter()
            .map(|(id, keys)| (id.to_string(), keys))
            .collect();
        Preferences::update(cx, |it| it.custom_shortcuts.clone_from(&custom));
    }
}

#[cfg(test)]
mod tests {
    use gpui::{PlatformInfo, PlatformTarget, TestAppContext};

    use super::*;

    /// One key for two commands would run whichever was bound last.
    #[gpui::test]
    fn no_two_defaults_share_a_key_on_any_system(cx: &mut TestAppContext) {
        for os in [
            OperatingSystem::Mac,
            OperatingSystem::Windows,
            OperatingSystem::Linux,
        ] {
            cx.set_platform_info(PlatformInfo {
                os,
                target: PlatformTarget::Native,
            });
            cx.update(|cx| {
                crate::actions::bind_keys(cx);
                for (command, key) in every_key() {
                    let defaults = command.default_bindings(key, cx);
                    let change = ShortcutChange::new(vec![(key.id, None)], &defaults, cx);
                    let owners = [change.owners, change.hidden_owners].concat();
                    assert!(owners.is_empty(), "{}: {owners:?}", key.id);
                }
            });
        }
    }

    #[test]
    fn every_shortcut_is_saved_under_its_own_id() {
        let ids: std::collections::BTreeSet<_> = every_key().map(|(_, key)| key.id).collect();
        assert_eq!(ids.len(), every_key().count());
    }
}
