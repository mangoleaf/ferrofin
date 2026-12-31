//! The images a plugin offers: what of a `remote-images` answer the host
//! passes on, by the image types the plugin declares and the hosts it may
//! contact.

use std::sync::Arc;

use ferrofin_model::entities::ImageType;
use ferrofin_traits::providers::{DynamicMetadataLookup, DynamicMetadataProvider};
use ferrofin_wasm::{WasmPluginHost, WasmSettings};

mod common;

use common::{EnabledStub, LookupAnswer, armed, built_for, metadata_provider_fixture, offering};

const LOGO: &str = "https://art.example/logo.png";

/// The one plugin of a server that lets it contact any host when `trusted`,
/// built for the contract `version`: it serves movies and declares the image
/// `types`.
async fn provider(
    version: &str,
    types: &[&str],
    images: &[(&str, &str, Option<u32>)],
    trusted: bool,
) -> (
    tempfile::TempDir,
    WasmPluginHost,
    Arc<dyn DynamicMetadataProvider>,
) {
    let dir = tempfile::tempdir().unwrap();
    let id = "77777777-7777-7777-7777-777777777777";
    let fixture = metadata_provider_fixture(id, "WatDb", "Movie", LookupAnswer::Metadata);
    let component = built_for(version, &offering(&fixture, types, images));
    std::fs::write(dir.path().join("watdb.wasm"), component).unwrap();
    let path = dir.path().to_path_buf();
    let settings = WasmSettings::resolve(None, None, None, trusted.then_some("*"));
    let host = tokio::task::spawn_blocking(move || WasmPluginHost::load(&path, &settings))
        .await
        .unwrap()
        .unwrap();
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        plugins: Arc::new(EnabledStub(b"{}".to_vec())),
        ..armed(tokio::runtime::Handle::current())
    });
    let provider = host.metadata_providers().remove(0);
    (dir, host, provider)
}

fn movie() -> DynamicMetadataLookup {
    DynamicMetadataLookup {
        kind: "Movie".to_owned(),
        name: "Big Buck Bunny".to_owned(),
        language: "FR".to_owned(),
        ..Default::default()
    }
}

/// Only an image of a declared type at a web address the plugin may contact is
/// offered, in the plugin's order. The plugin is told the library's language.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_offers_the_types_it_declares() {
    let images = [
        ("Banner", "https://art.example/banner.png", Some(1000)),
        ("Primary", "https://art.example/poster.png", None),
        ("Logo", "file:///etc/passwd", None),
        ("Logo", LOGO, None),
    ];
    let types = ["Logo", "Banner", "Logo", "Chapter", "Poster"];
    let (_dir, host, provider) = provider("0.6.0", &types, &images, true).await;

    let declared = [ImageType::Logo, ImageType::Banner];
    assert_eq!(provider.image_types("Movie"), declared);
    assert_eq!(provider.image_types("Series"), []);
    assert_eq!(host.provider_names()[0].image_types, declared);

    let offered = provider.images(&movie()).await.unwrap();
    let offered: Vec<_> = offered
        .iter()
        .map(|image| {
            assert_eq!(
                image.language.as_deref(),
                Some("fr"),
                "the language asked in"
            );
            (image.type_, image.url.as_deref(), image.width)
        })
        .collect();
    assert_eq!(
        offered,
        [
            (
                ImageType::Banner,
                Some("https://art.example/banner.png"),
                Some(1000)
            ),
            (ImageType::Logo, Some(LOGO), None),
        ]
    );
}

/// An address on a host the plugin did not declare is left out: the server
/// would refuse to download it for the plugin.
#[tokio::test(flavor = "multi_thread")]
async fn an_image_on_an_undeclared_host_is_not_offered() {
    let (_dir, _host, provider) =
        provider("0.6.0", &["Logo"], &[("Logo", LOGO, None)], false).await;
    assert_eq!(provider.images(&movie()).await.unwrap(), []);
}

/// A plugin built for 0.5.0 cannot declare image types: it stays a source of
/// posters and backdrops, which is all it was ever asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_0_5_0_plugin_supplies_posters_and_backdrops() {
    let (_dir, _host, provider) = provider("0.5.0", &[], &[], true).await;
    assert_eq!(
        provider.image_types("Movie"),
        [ImageType::Primary, ImageType::Backdrop]
    );
    assert_eq!(provider.images(&movie()).await.unwrap(), []);
}
