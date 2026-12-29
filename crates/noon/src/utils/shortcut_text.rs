use gpui::{OperatingSystem, SharedString};

/// Modifiers in the order that Windows and Linux write them, with the glyphs of Apple.
const MODIFIERS: [(char, &str); 3] = [('⌘', "Ctrl"), ('⌥', "Alt"), ('⇧', "Shift")];

/// `keys` the way `os` writes a shortcut. Shortcuts are named with the glyphs of Apple in the
/// source, so `⇧⌘D` stays as it is on macOS and reads `Ctrl+Shift+D` everywhere else.
pub fn shortcut_text(keys: &SharedString, os: OperatingSystem) -> SharedString {
    if os == OperatingSystem::Mac {
        return keys.clone();
    }
    let is_modifier = |glyph: char| MODIFIERS.iter().any(|(it, _)| *it == glyph);
    let key = keys.trim_start_matches(is_modifier);
    let pressed = &keys[..keys.len() - key.len()];

    let mut parts: Vec<&str> = MODIFIERS
        .iter()
        .filter(|(glyph, _)| pressed.contains(*glyph))
        .map(|(_, name)| *name)
        .collect();
    let key = key_name(key.trim_start());
    if !key.is_empty() {
        parts.push(key);
    }
    parts.join("+").into()
}

fn key_name(key: &str) -> &str {
    match key {
        "↵" => "Enter",
        "⌫" => "Backspace",
        "esc" => "Esc",
        "space" => "Space",
        "tab" => "Tab",
        key => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_system_reads_its_own_shortcuts() {
        for (keys, elsewhere) in [
            ("⌘K", "Ctrl+K"),
            ("⌘1", "Ctrl+1"),
            ("⌘,", "Ctrl+,"),
            ("⌘\\", "Ctrl+\\"),
            ("⌘↵", "Ctrl+Enter"),
            ("⇧⌘D", "Ctrl+Shift+D"),
            ("⌥⌘⌫", "Ctrl+Alt+Backspace"),
            ("⇧J", "Shift+J"),
            ("⌥ drag", "Alt+drag"),
            ("⌘", "Ctrl"),
            ("↵", "Enter"),
            ("esc", "Esc"),
            ("space", "Space"),
            ("→", "→"),
            ("/", "/"),
            ("", ""),
        ] {
            let keys = SharedString::from(keys);
            assert_eq!(shortcut_text(&keys, OperatingSystem::Mac), keys);
            for os in [OperatingSystem::Windows, OperatingSystem::Linux] {
                assert_eq!(shortcut_text(&keys, os), elsewhere, "{keys} on {os:?}");
            }
        }
    }
}
