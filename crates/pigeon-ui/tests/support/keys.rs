//! The keys that edit text on the system that runs the tests.
#![allow(
    dead_code,
    reason = "each test target compiles this module and uses its own part"
)]

const fn on_mac_or(mac: &'static str, elsewhere: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        mac
    } else {
        elsewhere
    }
}

pub const WORD_LEFT: &str = on_mac_or("alt-left", "ctrl-left");
pub const WORD_RIGHT: &str = on_mac_or("alt-right", "ctrl-right");
pub const SELECT_WORD_LEFT: &str = on_mac_or("alt-shift-left", "ctrl-shift-left");
pub const DELETE_WORD_LEFT: &str = on_mac_or("alt-backspace", "ctrl-backspace");
pub const DELETE_WORD_RIGHT: &str = on_mac_or("alt-delete", "ctrl-delete");
pub const LINE_START: &str = on_mac_or("cmd-left", "home");
pub const LINE_END: &str = on_mac_or("cmd-right", "end");
pub const SELECT_TO_LINE_END: &str = on_mac_or("cmd-shift-right", "shift-end");
pub const DELETE_TO_LINE_START: &str = on_mac_or("cmd-backspace", "shift-home backspace");
pub const DELETE_TO_LINE_END: &str = on_mac_or("ctrl-k", "shift-end backspace");
pub const TEXT_START: &str = on_mac_or("cmd-up", "ctrl-home");
pub const TEXT_END: &str = on_mac_or("cmd-down", "ctrl-end");
pub const SELECT_TO_TEXT_END: &str = on_mac_or("cmd-shift-down", "ctrl-shift-end");
