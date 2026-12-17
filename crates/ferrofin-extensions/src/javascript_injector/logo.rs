//! Ferrofin's mark in the place of Jellyfin's square logo in the web client:
//! Ferrofin's own addition, the upstream plugin has nothing like it.
//!
//! jellyfin-web 12.4 (`JELLYFIN_WEB_VERSION` in the `Dockerfile`) emits its
//! square logos from `@jellyfin/ux-web` under fixed base names: a file at the
//! root gets a `.<content hash>` before its extension (`webpack.common.js:126-133`
//! at `v12.4`), the copies under `favicons/` that `manifest.json` names do not
//! (`:88-90`). The two wide banners, `banner-light` and `banner-dark`, keep
//! Jellyfin's art. The images under `assets/javascriptinjector/logo/` were made
//! once from `docs/assets/ferrofin-logo.png`: the favicon and the touch icons
//! at the sizes of the files they replace (`touchicon512` scaled up), and the
//! mark itself at its own 400 px for `icon-transparent` (536 px in
//! jellyfin-web) and `notificationicon` (440 px), which the page scales.

use std::sync::LazyLock;

use ferrofin_traits::javascript_injector::WebAsset;
use regex::Regex;

/// Ferrofin's logo image of this name, compiled in.
macro_rules! image {
    ($file:literal) => {
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/javascriptinjector/logo/",
            $file
        ))
    };
}

const PNG: &str = "image/png";

/// The mark itself, 400 px with its margin: the page scales it.
const ICON: &[u8] = image!("icon.png");

/// The 180 px touch icon, opaque on `#101010` as jellyfin-web's is.
const TOUCH_ICON: &[u8] = image!("touchicon.png");

/// The 144 px touch icon.
const TOUCH_ICON_144: &[u8] = image!("touchicon144.png");

/// The files at the root of jellyfin-web's build, by base name and extension:
/// (base name, extension, image, content type).
const ROOT: [(&str, &str, &[u8], &str); 5] = [
    // The toolbar's server button, the drawer header, the logo screensaver.
    ("icon-transparent", "png", ICON, PNG),
    // Desktop notifications.
    ("notificationicon", "png", ICON, PNG),
    // 16 and 32 px.
    ("favicon", "ico", image!("favicon.ico"), "image/x-icon"),
    ("touchicon", "png", TOUCH_ICON, PNG),
    ("touchicon144", "png", TOUCH_ICON_144, PNG),
];

/// The home-screen icons under `favicons/`, by file name.
const FAVICONS: [(&str, &[u8]); 5] = [
    ("touchicon.png", TOUCH_ICON),
    ("touchicon72.png", image!("touchicon72.png")),
    ("touchicon114.png", image!("touchicon114.png")),
    ("touchicon144.png", TOUCH_ICON_144),
    // Upscaled from the 400 px mark until a larger master exists.
    ("touchicon512.png", image!("touchicon512.png")),
];

/// Ferrofin's image for a `/web` file, by its path below `/web/`, when the
/// file is one jellyfin-web keeps a square Jellyfin logo in: a root file by
/// its base name with or without a hexadecimal hash segment, a `favicons/`
/// file by its exact name. `None` for any other path.
pub(super) fn image(web_path: &str) -> Option<WebAsset> {
    let (bytes, content_type) = if let Some(name) = web_path.strip_prefix("favicons/") {
        let (_, bytes) = FAVICONS.iter().find(|(file, _)| *file == name)?;
        (*bytes, PNG)
    } else {
        let (stem, extension) = web_path.rsplit_once('.')?;
        let base = match stem.rsplit_once('.') {
            Some((base, hash))
                if !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                base
            }
            Some(_) => return None,
            None => stem,
        };
        let (_, _, bytes, content_type) = ROOT
            .iter()
            .find(|(name, ext, ..)| *name == base && *ext == extension)?;
        (*bytes, *content_type)
    };
    Some(WebAsset {
        bytes,
        content_type,
        // Revalidated at every load, so a change of the switch reaches a
        // browser at its next page load.
        cache_control: "no-cache",
    })
}

/// `index.html` with each link to a logo file this module replaces given a
/// URL of Ferrofin's own: the path, then `?ferrofin=` and the image's hash
/// (jellyfin-web 12.4 links two, the tab icon and the home-screen icon).
/// `None` when it links to none. Chrome keeps a page's icon by its URL and
/// does not fetch it again when the page is opened anew (a reload does), so an
/// icon it stored under jellyfin-web's URL, before the upgrade or while the
/// switch was off, would stay in the tab; a URL it has never stored makes it
/// fetch Ferrofin's, and new art gets a new one. The server answers it by its
/// path, the query ignored.
pub(super) fn icon_links(html: &str) -> Option<String> {
    use sha2::Digest as _;
    static HREF: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"href="([^"?#]+)""#).expect("a valid pattern"));
    let mut linked = false;
    let html = HREF.replace_all(html, |found: &regex::Captures<'_>| {
        let path = &found[1];
        let Some(image) = image(path) else {
            return found[0].to_owned();
        };
        linked = true;
        let digest = sha2::Sha256::digest(image.bytes);
        let mut first = [0u8; 8];
        first.copy_from_slice(&digest[..8]);
        // The server's `ETag` for the image, unquoted.
        format!(
            r#"href="{path}?ferrofin={:016x}""#,
            u64::from_be_bytes(first)
        )
    });
    linked.then(|| html.into_owned())
}

/// The "Use Ferrofin branding" switch of a stored configuration: on unless it
/// says `false`, so a configuration without it, or with a `null` (a save
/// stores one for any member), replaces the logo. Only the switch is read: any
/// other member may hold anything.
pub(super) fn switch(config: &[u8]) -> Result<bool, serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct Switch {
        #[serde(rename = "ReplaceJellyfinLogo", default)]
        replace: Option<bool>,
    }
    Ok(serde_json::from_slice::<Switch>(config)?
        .replace
        .unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// The image's pixel size, read from its PNG header.
    fn png_side(bytes: &[u8]) -> (u32, u32) {
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let int = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        (int(16), int(20))
    }

    #[rstest]
    #[case::hashed("icon-transparent.baba78f2a106d9baee83.png", 400, PNG)]
    #[case::unhashed("icon-transparent.png", 400, PNG)]
    #[case::notification("notificationicon.d6ecf2254db85ff3b545.png", 400, PNG)]
    #[case::touch("touchicon.f5bbb798cb2c65908633.png", 180, PNG)]
    #[case::touch_144("touchicon144.39209dd2362c0db7c673.png", 144, PNG)]
    #[case::favicons_touch("favicons/touchicon.png", 180, PNG)]
    #[case::favicons_72("favicons/touchicon72.png", 72, PNG)]
    #[case::favicons_114("favicons/touchicon114.png", 114, PNG)]
    #[case::favicons_144("favicons/touchicon144.png", 144, PNG)]
    #[case::favicons_512("favicons/touchicon512.png", 512, PNG)]
    fn a_logo_file_gets_the_image_of_its_size(
        #[case] path: &str,
        #[case] side: u32,
        #[case] content_type: &str,
    ) {
        let asset = image(path).expect(path);
        assert_eq!(png_side(asset.bytes), (side, side), "{path}");
        assert_eq!(asset.content_type, content_type);
        assert_eq!(asset.cache_control, "no-cache");
    }

    /// `favicon.ico` holds a 16 and a 32 px image.
    #[test]
    fn the_favicon_holds_16_and_32_pixels() {
        let asset = image("favicon.bc8d51405ec040305a87.ico").unwrap();
        assert_eq!(asset.content_type, "image/x-icon");
        let bytes = asset.bytes;
        // ICONDIR: reserved 0, type 1, then the count; each entry starts with
        // its width and height (0 meaning 256).
        assert_eq!(&bytes[..4], &[0, 0, 1, 0]);
        let count = usize::from(u16::from_le_bytes([bytes[4], bytes[5]]));
        let mut sides: Vec<u8> = (0..count).map(|n| bytes[6 + 16 * n]).collect();
        sides.sort_unstable();
        assert_eq!(sides, [16, 32]);
    }

    #[rstest]
    #[case::on(r#"{"ReplaceJellyfinLogo":true}"#, true)]
    #[case::off(r#"{"ReplaceJellyfinLogo":false}"#, false)]
    #[case::absent(r#"{"AllowExternalScriptUrls":true}"#, true)]
    #[case::null(r#"{"ReplaceJellyfinLogo":null}"#, true)]
    #[case::other_members_null(
        r#"{"CustomJavaScripts":null,"PluginJavaScripts":[{"Enabled":"yes"}],"ReplaceJellyfinLogo":false}"#,
        false
    )]
    fn the_switch_is_on_unless_it_says_false(#[case] config: &str, #[case] replace: bool) {
        assert_eq!(switch(config.as_bytes()).unwrap(), replace);
    }

    #[rstest]
    #[case::not_json("{")]
    #[case::not_a_flag(r#"{"ReplaceJellyfinLogo":"secret text"}"#)]
    fn a_switch_that_cannot_be_read_is_an_error(#[case] config: &str) {
        assert!(switch(config.as_bytes()).is_err());
    }

    #[rstest]
    #[case::banner_light("banner-light.b113d4d1c6c07fcb73f0.png")]
    #[case::banner_dark("banner-dark.31011bc0c5e6acb07879.png")]
    #[case::look_alike("touchicon1440.39209dd2362c0db7c673.png")]
    #[case::wrong_extension("favicon.bc8d51405ec040305a87.png")]
    #[case::not_a_hash("icon-transparent.copy.png")]
    #[case::empty_hash("icon-transparent..png")]
    #[case::two_hashes("touchicon.f5bb.f5bb.png")]
    #[case::under_another_directory("assets/img/icon-transparent.png")]
    #[case::root_name_under_favicons("favicons/favicon.ico")]
    #[case::hash_under_favicons("favicons/touchicon.f5bbb798cb2c65908633.png")]
    #[case::favicons_only_name_at_root("touchicon512.png")]
    #[case::index("index.html")]
    #[case::directory("")]
    fn any_other_path_is_not_a_logo(#[case] path: &str) {
        assert_eq!(image(path), None, "{path}");
    }
}
