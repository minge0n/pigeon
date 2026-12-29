use gpui::{App, Font, FontFallbacks, Global, SharedString, font};

use crate::tokens::FontTokens;

/// The font of the system in GPUI.
const SYSTEM_FAMILY: &str = ".SystemUIFont";

/// The fonts of this run. Linux has no font that every system ships, so the first installed ones of
/// [`FontTokens`] are used there.
#[derive(Debug, Clone, PartialEq)]
pub struct NoonFonts {
    pub ui: Font,
    pub mono: SharedString,
}

impl Global for NoonFonts {}

impl Default for NoonFonts {
    fn default() -> Self {
        Self::among(&[])
    }
}

impl NoonFonts {
    pub fn init(cx: &mut App) {
        let has_choice = !FontTokens::UI_FAMILIES.is_empty() || FontTokens::MONO_FAMILIES.len() > 1;
        if has_choice && !cx.has_global::<Self>() {
            let installed = cx.text_system().all_font_names();
            cx.set_global(Self::among(&installed));
        }
    }

    /// The best fonts among the families with these `names`.
    pub fn among(names: &[String]) -> Self {
        let family = installed(FontTokens::UI_FAMILIES, names).next();
        let cjk: Vec<String> = installed(FontTokens::CJK_FAMILIES, names)
            .map(str::to_string)
            .collect();
        let mono = installed(FontTokens::MONO_FAMILIES, names).next();
        Self {
            ui: Font {
                fallbacks: (!cjk.is_empty()).then(|| FontFallbacks::from_fonts(cjk)),
                ..font(family.unwrap_or(SYSTEM_FAMILY))
            },
            mono: mono.unwrap_or(FontTokens::MONO_FAMILIES[0]).into(),
        }
    }
}

/// Those of `families` that are among `names`, best first.
fn installed<'a>(
    families: &'a [&'static str],
    names: &'a [String],
) -> impl Iterator<Item = &'static str> + 'a {
    let families = families.iter().copied();
    families.filter(|family| names.iter().any(|name| name == family))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_installed_family_comes_first() {
        let names = ["Noto Sans", "Arial", "Cantarell"].map(str::to_string);
        let families = ["Inter", "Cantarell", "Noto Sans"];
        let found: Vec<_> = installed(&families, &names).collect();
        assert_eq!(found, ["Cantarell", "Noto Sans"]);
    }
}
