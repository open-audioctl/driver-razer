//! Safe local PNG asset lookup for allowlisted Razer model artwork, delegated to
//! [`open_audioctl_driver_runtime::LocalPngAssetStore`].

use open_audioctl_driver_runtime::LocalPngAssetStore;
use open_audioctl_razer::HAMMERHEAD_V3_ASSET_ID;

const ASSET_ALLOWLIST: [(&str, &str); 1] =
    [(HAMMERHEAD_V3_ASSET_ID, "razer/hammerhead-v3-hyperspeed.png")];

/// Construct a [`LocalPngAssetStore`] rooted at `$XDG_DATA_HOME/open-audioctl/assets`.
#[must_use]
pub(super) fn default_asset_store() -> LocalPngAssetStore {
    LocalPngAssetStore::xdg_default(ASSET_ALLOWLIST)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use open_audioctl_driver_runtime::PNG_MAGIC;

    use super::*;

    #[test]
    fn loads_valid_png_only_for_allowlisted_asset_id() {
        let tmp =
            std::env::temp_dir().join(format!("open-audioctl-razer-assets-{}", std::process::id()));
        let dir = tmp.join("open-audioctl/assets/razer");
        fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join("hammerhead-v3-hyperspeed.png");
        let mut fake_png = PNG_MAGIC.to_vec();
        fake_png.extend_from_slice(&[0x00, 0x01, 0x02, 0x03]);
        fs::write(&file, &fake_png).expect("write png");

        let store =
            LocalPngAssetStore::with_root(tmp.join("open-audioctl/assets"), ASSET_ALLOWLIST);
        let loaded = store.get_asset(HAMMERHEAD_V3_ASSET_ID).expect("loaded");
        assert_eq!(loaded.mime_type, "image/png");
        assert_eq!(loaded.bytes, fake_png);

        assert!(store.get_asset("razer/../evil").is_none());
        assert!(store.get_asset("other/model").is_none());

        fs::write(&file, b"not-a-png").expect("write invalid");
        assert!(store.get_asset(HAMMERHEAD_V3_ASSET_ID).is_none());

        let _ = fs::remove_dir_all(&tmp);
    }
}
