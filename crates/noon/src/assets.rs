use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

use crate::icons::{IconName, Logo, PigeonMark};

#[derive(Debug, Clone, Copy, Default)]
pub struct NoonAssetSource;

impl AssetSource for NoonAssetSource {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == Logo::ASSET_PATH {
            return Ok(Some(Cow::Borrowed(Logo::svg_bytes())));
        }
        if path == PigeonMark::ASSET_PATH {
            return Ok(Some(Cow::Borrowed(PigeonMark::svg_bytes())));
        }
        if let Some(icon) = IconName::from_asset_path(path) {
            return Ok(Some(Cow::Borrowed(icon.svg_bytes())));
        }
        Ok(None)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let normalized = path.trim_end_matches('/');
        if normalized == "noon/icons" {
            return Ok(IconName::ALL
                .iter()
                .map(|icon| SharedString::from(icon.asset_path()))
                .collect());
        }
        if normalized == "noon" || normalized.is_empty() {
            let mut out = Vec::with_capacity(IconName::ALL.len() + 2);
            out.push(SharedString::from(Logo::ASSET_PATH));
            out.push(SharedString::from(PigeonMark::ASSET_PATH));
            out.extend(
                IconName::ALL
                    .iter()
                    .map(|icon| SharedString::from(icon.asset_path())),
            );
            return Ok(out);
        }
        Ok(Vec::new())
    }
}
