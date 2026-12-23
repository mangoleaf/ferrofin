//! The programme images a guide refresh takes off its programmes because
//! Schedules Direct must not be asked for them again.
//!
//! `GuideManagerTests.PreCacheImages_ImageNotFound_ReportsTheBodyAndRemovesTheImage`
//! and `PreCacheImages_ImageBlocked_RemovesItWithoutDownloading`
//! (jellyfin/jellyfin#18048, merged after v12.4). The reporting half and "without
//! downloading" are the remote image cache's (`ferrofin-providers`
//! `provider_manager.rs`): both reach the refresh as `NotFound`.

use std::sync::Arc;

use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::ImageType;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::stubs::LiveTvManager as _;
use uuid::Uuid;

use super::{ArtServices, M3U, dated, item_images, item_lab};

/// Two airings that share a poster, one of them with a backdrop of its own,
/// and one whose poster merely fails to download.
const GUIDE: &str = "<tv>\
    <channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
    <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" channel=\"one.tv\">\
    <title>First</title><icon src=\"http://img/gone.png\"/>\
    <image type=\"backdrop\">http://img/back.jpg</image></programme>\
    <programme start=\"20260725070000 +0000\" stop=\"20260725080000 +0000\" channel=\"one.tv\">\
    <title>Second</title><icon src=\"http://img/gone.png\"/></programme>\
    <programme start=\"20260725080000 +0000\" stop=\"20260725090000 +0000\" channel=\"one.tv\">\
    <title>Third</title><icon src=\"http://img/down.png\"/></programme></tv>";

#[tokio::test]
async fn a_refresh_drops_the_images_schedules_direct_withdrew() {
    let lab = item_lab(M3U, Some(dated(GUIDE))).await;
    let art = Arc::new(ArtServices {
        refused: vec!["http://img/down.png".to_owned()],
        withdrawn: vec!["http://img/gone.png".to_owned()],
        ..ArtServices::default()
    });
    lab.mgr.set_images(art.clone(), art.clone());

    lab.mgr.refresh_guide().await.expect("refresh");

    let programs = lab
        .items
        .get_item_list(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::LiveTvProgram],
            ..InternalItemsQuery::default()
        })
        .await
        .expect("programmes");
    let id = |title: &str| {
        programs
            .iter()
            .find(|p| p.name.as_deref() == Some(title))
            .and_then(|p| Uuid::parse_str(&p.id).ok())
            .expect("the programme")
    };
    assert_eq!(
        item_images(&lab.items, id("First")).await,
        [(ImageType::Backdrop, "http://img/back.jpg".to_owned())]
    );
    assert_eq!(item_images(&lab.items, id("Second")).await, Vec::new());
    // A failure that may pass keeps its image.
    assert_eq!(
        item_images(&lab.items, id("Third")).await,
        [(ImageType::Primary, "http://img/down.png".to_owned())]
    );

    let mut asked = art.cached.lock().expect("cache log").clone();
    asked.sort();
    assert_eq!(
        asked,
        [
            "http://img/back.jpg",
            "http://img/down.png",
            "http://img/gone.png"
        ],
        "the shared poster is asked for once"
    );
    let mut updated = art.updated.lock().expect("updates").clone();
    updated.sort();
    let mut dropped = [id("First"), id("Second")];
    dropped.sort();
    assert_eq!(
        updated, dropped,
        "one save per programme that lost an image"
    );
}
