//! The image half of the Schedules Direct client: which image URLs may be
//! asked for, and what a refusal does.
//!
//! The first tests are the image cases of `SchedulesDirectTests` at
//! jellyfin/jellyfin#18048 (merged after v12.4), transliterated. Its
//! `ConvertImageToLocal_*` cases are in `ferrofin-providers`
//! `provider_manager.rs`, where the download is.

use std::sync::Arc;

use chrono::{Duration, Utc};
use ferrofin_traits::stubs::{ImageDownloadFailureAction as Action, SchedulesDirectImages as _};
use rstest::rstest;

use super::client_tests::{FakeSd, details, info, provider, setup};
use super::{MAX_REJECTED_IMAGE_URIS, REJECTED_IMAGES_FILE, SchedulesDirect, SdProgram};
use crate::fetch::RequestMethod;

const IMAGE_URL: &str = "https://json.schedulesdirect.org/20141201/image/assets/p1_b.jpg?token=abc";
const OTHER_URL: &str = "https://json.schedulesdirect.org/20141201/image/assets/p2_b.jpg?token=abc";

fn error_body(code: i32, response: &str) -> Vec<u8> {
    format!(
        r#"{{"response":"{response}","code":{code},"serverID":"20141201.debug","message":"test","datetime":"2026-09-14T00:00:00Z"}}"#
    )
    .into_bytes()
}

/// `ReportImageDownloadFailure_ImageLimitCode_BlocksOnFirstReport`. The limit
/// survives a restart, and ends with the UTC day.
#[rstest]
#[case(5002, "MAX_IMAGE_DOWNLOADS")]
#[case(5003, "MAX_IMAGE_DOWNLOADS_TRIAL")]
fn an_image_limit_code_blocks_on_the_first_report(#[case] code: i32, #[case] response: &str) {
    let (fake, dir, sd) = setup();

    let action =
        sd.report_image_download_failure(IMAGE_URL, Some(200), &error_body(code, response));

    assert_eq!(action, Action::None);
    assert!(!sd.can_download_image(IMAGE_URL));
    assert!(!provider(&fake, &dir).can_download_image(IMAGE_URL));

    let yesterday = super::round_trip(Utc::now() - Duration::days(1));
    std::fs::write(dir.path().join(super::IMAGE_LIMIT_FILE), yesterday).expect("write");
    assert!(provider(&fake, &dir).can_download_image(IMAGE_URL));
}

/// `ReportImageDownloadFailure_ImageNotFound_DropsUrlWithoutBlockingTheDay`.
#[test]
fn an_image_not_found_drops_the_url_without_blocking_the_day() {
    let (_fake, _dir, sd) = setup();

    let action = sd.report_image_download_failure(
        IMAGE_URL,
        Some(404),
        &error_body(5000, "IMAGE_NOT_FOUND"),
    );

    assert_eq!(action, Action::RemoveImage);
    assert!(!sd.can_download_image(IMAGE_URL));
    assert!(
        !sd.can_download_image(&IMAGE_URL.replace("token=abc", "token=def")),
        "a new token asks for the same image"
    );
    assert!(sd.can_download_image(OTHER_URL));
}

/// `ReportImageDownloadFailure_InvalidUriLimit_BlocksAndDropsUrl`. The URL
/// that met the limit is not necessarily a bad one, so it is not remembered.
#[test]
fn the_invalid_uri_limit_blocks_and_drops_the_url() {
    let (_fake, dir, sd) = setup();

    let action = sd.report_image_download_failure(
        IMAGE_URL,
        Some(404),
        &error_body(5004, "MAX_IMAGE_INVALID_URI_ERRORS"),
    );

    assert_eq!(action, Action::RemoveImage);
    assert!(!sd.can_download_image(IMAGE_URL));
    assert!(!sd.can_download_image(OTHER_URL));
    assert!(!dir.path().join(REJECTED_IMAGES_FILE).exists());
}

/// `ReportImageDownloadFailure_TokenCode_DoesNotBlockTheDay`, and the next
/// request logs in again when the token in use is the one the image was refused
/// with. An image URL stored with an older token says nothing about it, and
/// every login counts against the account (upstream drops both).
#[rstest]
#[case::missing(1004, "TOKEN_MISSING", true)]
#[case::invalid(1010, "INVALID_TOKEN", true)]
#[case::expired(4006, "TOKEN_EXPIRED", true)]
#[case::an_older_token(4006, "TOKEN_EXPIRED", false)]
#[tokio::test]
async fn a_token_code_does_not_block_the_day(
    #[case] code: i32,
    #[case] response: &str,
    #[case] in_use: bool,
) {
    let (fake, _dir, sd) = setup();
    fake.login_ok();
    let token = sd.get_token(&info()).await.expect("login").expect("token");
    let url = if in_use {
        IMAGE_URL.replace("abc", &token)
    } else {
        IMAGE_URL.to_owned()
    };

    let action = sd.report_image_download_failure(&url, Some(403), &error_body(code, response));

    assert_eq!(action, Action::RemoveImage);
    assert!(sd.can_download_image(&url));
    let _ = sd.get_channels(&with_lineup()).await;
    let logins = if in_use { 2 } else { 1 };
    assert_eq!(fake.sent("/token").len(), logins);
}

/// `ReportImageDownloadFailure_UnreadableBody_FallsBackToFailureStreak`; a
/// request that got no answer at all counts too.
#[rstest]
#[case::a_page(Some(403), b"<html>gateway error</html>")]
#[case::no_answer(None, b"")]
fn ten_unexplained_failures_in_a_row_block_the_day(
    #[case] status: Option<u16>,
    #[case] body: &[u8],
) {
    let (_fake, _dir, sd) = setup();
    for _ in 0..9 {
        assert_eq!(
            sd.report_image_download_failure(IMAGE_URL, status, body),
            Action::None
        );
        assert!(sd.can_download_image(IMAGE_URL));
    }

    sd.report_image_download_failure(IMAGE_URL, status, body);

    assert!(!sd.can_download_image(IMAGE_URL));
}

/// `ReportImageDownloadSuccess_ResetsUnexplainedFailureStreak`, and so does a
/// refusal that says why.
#[rstest]
#[case::a_success(None)]
#[case::a_reason(Some(error_body(5000, "IMAGE_NOT_FOUND")))]
fn an_unexplained_streak_ends(#[case] reason: Option<Vec<u8>>) {
    let (_fake, _dir, sd) = setup();
    let fail = || sd.report_image_download_failure(IMAGE_URL, Some(403), b"");
    for _ in 0..9 {
        fail();
    }

    match reason {
        None => sd.report_image_download_success(IMAGE_URL),
        Some(body) => {
            sd.report_image_download_failure(OTHER_URL, Some(404), &body);
        }
    }
    fail();

    assert!(sd.can_download_image(IMAGE_URL));
}

/// `ReportImageDownloadFailure_ForeignUrl_IsIgnored`.
#[test]
fn a_foreign_url_is_ignored() {
    let (_fake, _dir, sd) = setup();
    let foreign = "https://example.com/image.jpg";

    let action = sd.report_image_download_failure(
        foreign,
        Some(404),
        &error_body(5002, "MAX_IMAGE_DOWNLOADS"),
    );

    assert_eq!(action, Action::None);
    assert!(sd.can_download_image(IMAGE_URL));
    assert!(sd.can_download_image(foreign));

    // While Schedules Direct is blocked, the others go on.
    sd.report_image_download_failure(
        IMAGE_URL,
        Some(404),
        &error_body(5002, "MAX_IMAGE_DOWNLOADS"),
    );
    assert!(sd.can_download_image(foreign));
}

/// An account error in an image's refusal stops the account like one from the
/// API.
#[tokio::test]
async fn an_account_code_on_an_image_disables_schedules_direct() {
    let (fake, _dir, sd) = setup();
    fake.login_ok();

    let action = sd.report_image_download_failure(
        IMAGE_URL,
        Some(403),
        &error_body(4005, "ACCOUNT_LOCKOUT"),
    );

    assert_eq!(action, Action::None);
    assert_eq!(sd.get_channels(&with_lineup()).await.expect("asked"), None);
    assert_eq!(fake.sent("/token").len(), 0);
}

/// The rejected images are upstream's file, `yyyy-MM-dd<TAB>uri` a line: a
/// line that is damaged or 30 days old is dropped when it is read, and the
/// file rewritten without it.
#[test]
fn the_rejected_images_survive_a_restart_and_a_damaged_file() {
    let (fake, dir, sd) = setup();
    let file = dir.path().join(REJECTED_IMAGES_FILE);
    sd.report_image_download_failure(IMAGE_URL, Some(404), &error_body(5000, "IMAGE_NOT_FOUND"));
    let day = |days: i64| (Utc::now() - Duration::days(days)).format("%Y-%m-%d");
    let written = format!("{}\tassets/p1_b.jpg\n", day(0));
    assert_eq!(std::fs::read_to_string(&file).expect("file"), written);

    let recent = format!("{}\tassets/recent.jpg\n", day(29));
    let mut damaged = format!(
        "{recent}{}\tassets/old.jpg\nnot a line\n\n\tassets/undated.jpg\n{written}{written}",
        day(31),
    )
    .into_bytes();
    damaged.extend_from_slice(b"\xff\xfe\0\n2026-12-");
    std::fs::write(&file, damaged).expect("damage");

    let again = provider(&fake, &dir);
    assert!(!again.can_download_image(IMAGE_URL));
    let image = |name: &str| IMAGE_URL.replace("p1_b", name);
    assert!(!again.can_download_image(&image("recent")));
    assert!(again.can_download_image(&image("old")));
    assert!(again.can_download_image(&image("undated")));
    assert_eq!(
        std::fs::read_to_string(&file).expect("file"),
        format!("{recent}{written}")
    );
}

/// The list stops learning at its cap: forgetting would offer every bad image
/// again at once.
#[test]
fn the_rejected_images_are_capped() {
    let (fake, dir, _) = setup();
    let file = dir.path().join(REJECTED_IMAGES_FILE);
    let today = Utc::now().format("%Y-%m-%d").to_string();
    let lines: Vec<String> = (0..=MAX_REJECTED_IMAGE_URIS)
        .map(|i| format!("{today}\tassets/{i}.jpg"))
        .collect();
    std::fs::write(&file, lines.join("\n")).expect("fill");

    let sd = provider(&fake, &dir);
    let url = |i: usize| IMAGE_URL.replace("p1_b", &i.to_string());
    assert!(!sd.can_download_image(&url(0)));
    assert!(sd.can_download_image(&url(MAX_REJECTED_IMAGE_URIS)));
    sd.report_image_download_failure(IMAGE_URL, Some(404), &error_body(5000, "IMAGE_NOT_FOUND"));

    assert!(sd.can_download_image(IMAGE_URL));
    let kept = std::fs::read_to_string(&file).expect("file");
    assert_eq!(kept.lines().count(), MAX_REJECTED_IMAGE_URIS);
}

fn with_lineup() -> ferrofin_model::live_tv::ListingsProviderInfo {
    ferrofin_model::live_tv::ListingsProviderInfo {
        listings_id: Some("USA-OTA-90210".to_owned()),
        ..info()
    }
}

/// One airing an hour from now whose programme has the artwork `images`.
fn guide_with_artwork(fake: &FakeSd, images: &str) {
    fake.login_ok();
    let at = (Utc::now() + Duration::hours(1)).format("%Y-%m-%dT%H:%M:%SZ");
    let program = "EP000000010001";
    fake.answer(
        RequestMethod::Post,
        "/schedules",
        &[(
            200,
            &format!(
                r#"[{{"stationID":"20454","programs":[{{"programID":"{program}","airDateTime":"{at}","duration":1800,"md5":"m"}}]}}]"#
            ),
        )],
    );
    fake.answer(
        RequestMethod::Post,
        "/programs",
        &[(
            200,
            &format!("[{}]", details(program, r#","hasImageArtwork":true"#)),
        )],
    );
    fake.answer(
        RequestMethod::Post,
        "/metadata/programs/",
        &[(
            200,
            &format!(r#"[{{"programID":"EP00000001","data":[{images}]}}]"#),
        )],
    );
}

async fn programs(sd: &SchedulesDirect) -> Vec<SdProgram> {
    let programs = sd
        .get_programs(&info(), "20454", Utc::now(), Utc::now() + Duration::days(1))
        .await
        .expect("programs")
        .expect("a guide");
    assert_eq!(programs.len(), 1);
    programs
}

const ARTWORK: &str =
    r#"{"uri":"assets/p1_b.jpg","width":"240","height":"360","text":"yes","category":"Banner"}"#;

/// `GetProgramsAsync_ImageLimitHit_StillReturnsPrograms`.
#[tokio::test]
async fn the_image_limit_leaves_the_programs_without_artwork() {
    let (fake, _dir, sd) = setup();
    guide_with_artwork(&fake, ARTWORK);

    sd.report_image_download_failure(
        IMAGE_URL,
        Some(404),
        &error_body(5002, "MAX_IMAGE_DOWNLOADS"),
    );

    assert!(programs(&sd).await.iter().all(|p| p.image_url.is_none()));
    assert_eq!(fake.sent("/metadata/programs/").len(), 0);
}

/// `GetProgramsAsync_AfterImageNotFound_StopsOfferingTheUri` and
/// `…AndRestart…`: the next best image is offered in its place, if there is
/// one.
#[rstest]
#[case::the_only_one(ARTWORK.to_owned(), None)]
#[case::another(
    format!("{ARTWORK},{}", ARTWORK.replace("p1_b", "p2_b").replace("360", "300")),
    Some("assets/p2_b.jpg")
)]
#[tokio::test]
async fn an_image_not_found_is_not_offered_again(
    #[case] artwork: String,
    #[case] next: Option<&str>,
) {
    let (fake, dir, sd) = setup();
    guide_with_artwork(&fake, &artwork);
    let first = programs(&sd).await[0].image_url.clone().expect("artwork");
    assert!(first.contains("assets/p1_b.jpg?token="), "{first}");

    assert_eq!(
        sd.report_image_download_failure(&first, Some(404), &error_body(5000, "IMAGE_NOT_FOUND")),
        Action::RemoveImage
    );

    let restarted = provider(&fake, &dir);
    for sd in [&sd, &restarted] {
        let offered = programs(sd).await[0].image_url.clone();
        match next {
            None => assert_eq!(offered, None),
            Some(next) => assert!(offered.is_some_and(|url| url.contains(next))),
        }
    }
}

/// A `403` naming a token code was retried with a new token before the code
/// was known, and still is.
#[rstest]
#[case(1004)]
#[case(1010)]
#[tokio::test]
async fn a_rejected_token_is_refreshed_once(#[case] code: i32) {
    let (fake, _dir, sd) = setup();
    fake.login_ok();
    let refused = String::from_utf8(error_body(code, "TOKEN")).expect("text");
    fake.answer(
        RequestMethod::Get,
        "/lineups/USA-OTA-90210",
        &[(403, &refused), (200, "{}")],
    );

    assert!(sd.get_channels(&with_lineup()).await.expect("ok").is_some());

    assert_eq!(fake.sent("/token").len(), 2);
}

/// Clones share the state, as upstream's one instance does.
#[test]
fn clones_share_the_image_state() {
    let (_fake, _dir, sd) = setup();
    let clone: Arc<dyn ferrofin_traits::stubs::SchedulesDirectImages> = Arc::new(sd.clone());
    clone.report_image_download_failure(IMAGE_URL, Some(404), &error_body(5000, "IMAGE_NOT_FOUND"));
    assert!(!sd.can_download_image(IMAGE_URL));
}
