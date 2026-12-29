use gpui::AssetSource;
use noon::assets::NoonAssetSource;
use noon::icons::{ICON_MAX_SIZE_PX, Icon, IconName, Logo, PigeonMark};

#[test]
fn all_113_icons_and_marks_resolve_valid_svg_through_asset_source() {
    assert_eq!(IconName::ALL.len(), 113);

    let source = NoonAssetSource;
    let listed = source.list("noon/icons").expect("list noon/icons");
    assert_eq!(listed.len(), 113);

    for icon in IconName::ALL {
        let path = icon.asset_path();
        assert!(path.starts_with("noon/icons/") && path.ends_with(".svg"));
        let bytes = source
            .load(path)
            .expect("asset load should not error")
            .unwrap_or_else(|| panic!("missing icon asset for {icon:?} at {path}"));
        let xml = std::str::from_utf8(&bytes).expect("SVG must be valid UTF-8");
        assert!(xml.starts_with("<svg "), "{icon:?} missing <svg root");
        assert!(
            xml.contains("viewBox=\"0 0 24 24\""),
            "{icon:?} wrong viewBox"
        );
        assert!(
            xml.contains("stroke-width=\"1.75\""),
            "{icon:?} wrong stroke width"
        );
        assert!(
            xml.contains("stroke-linecap=\"round\""),
            "{icon:?} missing round linecap"
        );
        assert!(
            xml.contains("stroke-linejoin=\"round\""),
            "{icon:?} missing round linejoin"
        );
        assert!(xml.contains("<path d=\""), "{icon:?} missing path data");
        assert!(xml.ends_with("</svg>"), "{icon:?} missing </svg> close");
    }

    for mark_path in [Logo::ASSET_PATH, PigeonMark::ASSET_PATH] {
        let bytes = source
            .load(mark_path)
            .expect("mark load should not error")
            .unwrap_or_else(|| panic!("missing mark at {mark_path}"));
        let xml = std::str::from_utf8(&bytes).expect("mark SVG must be valid UTF-8");
        assert!(xml.starts_with("<svg ") && xml.ends_with("</svg>"));
    }
}

#[test]
fn icon_enforces_house_rule_max_size_24px() {
    assert_eq!(ICON_MAX_SIZE_PX, 24.0);
    let clamped = Icon::new(IconName::Mail).size(48.0);
    assert_eq!(clamped.resolved_size_px(), 24.0);

    let default_icon = Icon::new(IconName::Inbox);
    assert_eq!(default_icon.resolved_size_px(), 16.0);
}
