//! Token revocation, end to end: a user's other signed-in devices lose their
//! tokens when the password changes, the user is deleted or disabled. Also what
//! changing an administrator's own password asks for, and the ways back in when
//! it is lost.
//!
//! Boots the real composition root over a fresh temp database, so the session
//! manager, the device manager and the shared auth cache are the ones the
//! server wires. Revocation is spread across the three, and a fake in any one
//! of them would let a broken composition pass: the API tests only check that
//! `revoke_user_tokens` was called.
//!
//! Each case signs the same user in on two devices and asserts which of the two
//! tokens still works afterwards. One case is the policy save's device check
//! (Jellyfin 12.1's `DeviceAccessHost`), which signs out a device the saved
//! policy no longer allows. Two cover the cache's other writers: a same-device
//! sign-in replacing its predecessor, and an API key deleted while its
//! resolution is cached. The last ones cover the WebSocket a signed-out device,
//! or a deleted API key, still has open.

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ferrofin_server::config::Config;
use ferrofin_server::state::{WiredApp, build_app_state};
use tower::ServiceExt as _;

/// The seeded administrator's credentials.
const ADMIN_USER: &str = "admin";
const ADMIN_PASSWORD: &str = "revocation-pw";
/// The administrator's own device, distinct from the user's two.
const ADMIN_DEVICE: &str = "revoke-admin";
/// The ordinary account each case signs in twice.
const USER_NAME: &str = "viewer";
const USER_PASSWORD: &str = "viewer-pw";
/// The user's two devices.
const DEVICE_A: &str = "revoke-a";
const DEVICE_B: &str = "revoke-b";
/// A second administrator, which [`second_administrator`] creates.
const SECOND_ADMIN: &str = "second-admin";

/// A booted server plus the temp dir keeping its database alive.
struct Harness {
    wired: WiredApp,
    temp: tempfile::TempDir,
}

/// Boots the composition root over a temp DB and seeds the administrator.
async fn boot() -> Harness {
    let temp = tempfile::tempdir().expect("temp dir");
    // `database_path()` lives under `data/`; SQLite will not create the parent.
    for d in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.path().join(d)).expect("dir");
    }
    let config = Config {
        server_name: "ferrofin-revocation".to_owned(),
        admin_user: ADMIN_USER.to_owned(),
        admin_password: ADMIN_PASSWORD.to_owned(),
        ..Config::test_stub(temp.path())
    };

    let db = ferrofin_db::Database::connect(&config.database_url())
        .await
        .expect("open db");
    db.run_migrations().await.expect("migrations");

    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: std::path::PathBuf::from("ffmpeg"),
        ffprobe: std::path::PathBuf::from("ffprobe"),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .expect("wire app state");
    ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
        .await
        .expect("seed admin");

    Harness { wired, temp }
}

/// Sends one request from `device`, optionally bearing `token`, and returns
/// status + body.
async fn call_as(
    router: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    device: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    let ident = format!(r#"Client="test", Device="d", DeviceId="{device}", Version="1""#);
    req = req.header(
        header::AUTHORIZATION,
        match token {
            Some(t) => format!(r#"MediaBrowser Token="{t}", {ident}"#),
            None => format!("MediaBrowser {ident}"),
        },
    );
    let req = match body {
        Some(v) => req
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&v).expect("body")))
            .expect("request"),
        None => req.body(Body::empty()).expect("request"),
    };
    let res = router.clone().oneshot(req).await.expect("response");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, bytes)
}

/// Authenticates `name`/`password` on `device` and returns the token.
async fn login(router: &axum::Router, name: &str, password: &str, device: &str) -> String {
    let (status, body) = call_as(
        router,
        "POST",
        "/Users/AuthenticateByName",
        None,
        device,
        Some(serde_json::json!({ "Username": name, "Pw": password })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{name} must authenticate on {device}"
    );
    let v: serde_json::Value = serde_json::from_slice(&body).expect("auth json");
    v["AccessToken"]
        .as_str()
        .expect("AccessToken present")
        .to_owned()
}

/// The status `GET /Users/Me` answers for `token` on `device`.
async fn me_status(router: &axum::Router, token: &str, device: &str) -> StatusCode {
    call_as(router, "GET", "/Users/Me", Some(token), device, None)
        .await
        .0
}

/// A server with an administrator token and an ordinary user signed in on
/// [`DEVICE_A`] and [`DEVICE_B`].
struct SignedIn {
    router: axum::Router,
    admin: String,
    user_id: String,
    token_a: String,
    token_b: String,
    harness: Harness,
}

/// Boots, creates the ordinary user and signs it in on both devices.
async fn signed_in_twice() -> SignedIn {
    let harness = boot().await;
    let router = ferrofin_api::create_router(harness.wired.state.clone());
    let admin = login(&router, ADMIN_USER, ADMIN_PASSWORD, ADMIN_DEVICE).await;
    let (status, body) = call_as(
        &router,
        "POST",
        "/Users/New",
        Some(&admin),
        ADMIN_DEVICE,
        Some(serde_json::json!({ "Name": USER_NAME, "Password": USER_PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin may create a user");
    let created: serde_json::Value = serde_json::from_slice(&body).expect("user json");
    let user_id = created["Id"].as_str().expect("new user id").to_owned();

    let token_a = login(&router, USER_NAME, USER_PASSWORD, DEVICE_A).await;
    let token_b = login(&router, USER_NAME, USER_PASSWORD, DEVICE_B).await;
    assert_ne!(token_a, token_b, "each device gets its own token");
    assert_eq!(me_status(&router, &token_a, DEVICE_A).await, StatusCode::OK);
    assert_eq!(me_status(&router, &token_b, DEVICE_B).await, StatusCode::OK);
    SignedIn {
        router,
        admin,
        user_id,
        token_a,
        token_b,
        harness,
    }
}

/// The id of the user `token` signs in.
async fn id_of(s: &SignedIn, token: &str, device: &str) -> String {
    let (status, body) = call_as(&s.router, "GET", "/Users/Me", Some(token), device, None).await;
    assert_eq!(status, StatusCode::OK);
    let me: serde_json::Value = serde_json::from_slice(&body).expect("user json");
    me["Id"].as_str().expect("user id").to_owned()
}

/// Creates [`SECOND_ADMIN`], an administrator, with `password` or none.
async fn second_administrator(s: &SignedIn, password: Option<&str>) {
    let call = |uri: String, body: serde_json::Value| async move {
        call_as(
            &s.router,
            "POST",
            &uri,
            Some(&s.admin),
            ADMIN_DEVICE,
            Some(body),
        )
        .await
    };
    let new = serde_json::json!({ "Name": SECOND_ADMIN, "Password": password });
    let (status, body) = call("/Users/New".to_owned(), new).await;
    assert_eq!(status, StatusCode::OK);
    let mut user: serde_json::Value = serde_json::from_slice(&body).expect("user json");
    user["Policy"]["IsAdministrator"] = true.into();
    let uri = format!("/Users/{}/Policy", user["Id"].as_str().expect("user id"));
    let (status, _) = call(uri, user["Policy"].take()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

/// The user's policy as `GET /Users/{id}` reports it, for a save that changes
/// only the fields a case names, as the dashboard does.
async fn policy_of(s: &SignedIn) -> serde_json::Value {
    let (status, body) = call_as(
        &s.router,
        "GET",
        &format!("/Users/{}", s.user_id),
        Some(&s.admin),
        ADMIN_DEVICE,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let user: serde_json::Value = serde_json::from_slice(&body).expect("user json");
    user["Policy"].clone()
}

/// Saves `policy` for the user as the administrator.
async fn save_policy(s: &SignedIn, policy: serde_json::Value) {
    let (status, body) = call_as(
        &s.router,
        "POST",
        &format!("/Users/{}/Policy", s.user_id),
        Some(&s.admin),
        ADMIN_DEVICE,
        Some(policy),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );
}

/// The ids of the devices the user is signed in on: the `GET /Devices` rows
/// whose `LastUserId` is theirs. (`?userId=` filters by the devices a user
/// may use, `GetDevicesForUser`'s `CanAccessDevice`, not by whose they are.)
async fn device_ids_of(s: &SignedIn) -> Vec<String> {
    let (status, body) = call_as(
        &s.router,
        "GET",
        "/Devices",
        Some(&s.admin),
        ADMIN_DEVICE,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let devices: serde_json::Value = serde_json::from_slice(&body).expect("devices json");
    let user = s.user_id.replace('-', "").to_lowercase();
    let mut ids: Vec<String> = devices["Items"]
        .as_array()
        .expect("Items")
        .iter()
        .filter(|d| {
            d["LastUserId"]
                .as_str()
                .is_some_and(|id| id.replace('-', "").to_lowercase() == user)
        })
        .map(|d| d["Id"].as_str().expect("device Id").to_owned())
        .collect();
    ids.sort();
    ids
}

/// `UserController.UpdateUserPassword` → `RevokeUserTokens(user.Id, currentToken)`:
/// the device the change was made from keeps its token, every other one loses it.
#[tokio::test]
async fn a_password_change_signs_out_the_users_other_devices() {
    let s = signed_in_twice().await;

    let (status, body) = call_as(
        &s.router,
        "POST",
        "/Users/Password",
        Some(&s.token_a),
        DEVICE_A,
        Some(serde_json::json!({ "CurrentPw": USER_PASSWORD, "NewPw": "changed-pw" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );

    assert_eq!(
        me_status(&s.router, &s.token_a, DEVICE_A).await,
        StatusCode::OK,
        "the device that changed the password stays signed in"
    );
    assert_eq!(
        me_status(&s.router, &s.token_b, DEVICE_B).await,
        StatusCode::UNAUTHORIZED,
        "the other device's token is revoked"
    );
    assert_eq!(device_ids_of(&s).await, vec![DEVICE_A.to_owned()]);
}

/// An administrator changing the user's password keeps only the
/// administrator's own token: none of the user's devices is the caller's.
#[tokio::test]
async fn an_administrator_setting_the_password_signs_out_every_device_of_the_user() {
    let s = signed_in_twice().await;

    let (status, body) = call_as(
        &s.router,
        "POST",
        &format!("/Users/Password?userId={}", s.user_id),
        Some(&s.admin),
        ADMIN_DEVICE,
        Some(serde_json::json!({ "NewPw": "set-by-admin" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );

    for (token, device) in [(&s.token_a, DEVICE_A), (&s.token_b, DEVICE_B)] {
        assert_eq!(
            me_status(&s.router, token, device).await,
            StatusCode::UNAUTHORIZED,
            "{device} is signed out"
        );
    }
    assert_eq!(
        me_status(&s.router, &s.admin, ADMIN_DEVICE).await,
        StatusCode::OK,
        "the administrator's own token is untouched"
    );
    let found = device_ids_of(&s).await;
    assert!(found.is_empty(), "{found:?}");
}

/// Only an administrator may reset a password; a user changes or removes their
/// own with the current one.
#[tokio::test]
async fn a_user_cannot_reset_their_own_password() {
    let s = signed_in_twice().await;

    for uri in [
        "/Users/Password".to_owned(),
        format!("/Users/{}/Password", s.user_id),
    ] {
        let (status, _) = call_as(
            &s.router,
            "POST",
            &uri,
            Some(&s.token_a),
            DEVICE_A,
            Some(serde_json::json!({ "ResetPassword": true })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }

    let (status, _) = call_as(
        &s.router,
        "POST",
        "/Users/AuthenticateByName",
        None,
        "stranger",
        Some(serde_json::json!({ "Username": USER_NAME, "Pw": "" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "no sign-in without a password"
    );
    login(&s.router, USER_NAME, USER_PASSWORD, DEVICE_A).await;
}

/// With the current password, a user may still remove their own: that is a
/// change to an empty one, which signs out their other devices.
#[tokio::test]
async fn a_user_removes_their_password_with_the_current_one() {
    let s = signed_in_twice().await;

    let (status, body) = call_as(
        &s.router,
        "POST",
        "/Users/Password",
        Some(&s.token_a),
        DEVICE_A,
        Some(serde_json::json!({ "CurrentPw": USER_PASSWORD, "NewPw": "" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );

    assert_eq!(
        me_status(&s.router, &s.token_a, DEVICE_A).await,
        StatusCode::OK,
        "the device that removed the password stays signed in"
    );
    assert_eq!(
        me_status(&s.router, &s.token_b, DEVICE_B).await,
        StatusCode::UNAUTHORIZED,
        "the other device's token is revoked"
    );
    login(&s.router, USER_NAME, "", DEVICE_B).await;
}

/// An administrator's reset signs the user out everywhere, as setting a
/// password does. Upstream's reset leaves the old tokens working.
#[tokio::test]
async fn an_administrator_resetting_the_password_signs_out_every_device_of_the_user() {
    let s = signed_in_twice().await;
    let addr = serve(&s.router).await;
    let mut on_a = open_socket(addr, &s.token_a).await;
    let mut admin = open_socket(addr, &s.admin).await;

    let (status, body) = call_as(
        &s.router,
        "POST",
        &format!("/Users/Password?userId={}", s.user_id),
        Some(&s.admin),
        ADMIN_DEVICE,
        Some(serde_json::json!({ "ResetPassword": true })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );

    for (token, device) in [(&s.token_a, DEVICE_A), (&s.token_b, DEVICE_B)] {
        assert_eq!(
            me_status(&s.router, token, device).await,
            StatusCode::UNAUTHORIZED,
            "{device} is signed out"
        );
    }
    assert_eq!(
        me_status(&s.router, &s.admin, ADMIN_DEVICE).await,
        StatusCode::OK,
        "the administrator's own token is untouched"
    );
    assert_closed(&mut on_a, "the user's socket").await;
    assert_open(&mut admin, "the administrator's socket").await;
    login(&s.router, USER_NAME, "", DEVICE_A).await;
}

/// An administrator gives their current password to change their own, however
/// the request names them: Jellyfin 12.4 asks only when it names a user.
#[tokio::test]
async fn an_administrator_changes_their_own_password_with_the_current_one() {
    let s = signed_in_twice().await;
    let id = id_of(&s, &s.admin, ADMIN_DEVICE).await;
    let mut current = ADMIN_PASSWORD.to_owned();
    for uri in [
        "/Users/Password".to_owned(),
        format!("/Users/Password?userId={id}"),
        format!("/Users/{id}/Password"),
    ] {
        let change = |body: serde_json::Value| {
            let (router, admin, uri) = (&s.router, &s.admin, &uri);
            async move { call_as(router, "POST", uri, Some(admin), ADMIN_DEVICE, Some(body)).await }
        };
        for refused in [
            serde_json::json!({ "NewPw": "refused-new" }),
            serde_json::json!({ "CurrentPw": "wrong", "NewPw": "refused-new" }),
        ] {
            let (status, _) = change(refused).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        }
        login(&s.router, ADMIN_USER, &current, "revoke-admin-check").await;

        let next = format!("{current}-next");
        let (status, _) = change(serde_json::json!({ "CurrentPw": current, "NewPw": next })).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        current = next;
        login(&s.router, ADMIN_USER, &current, "revoke-admin-check").await;
    }
}

/// An administrator without a password sets the first one with no current
/// password.
#[tokio::test]
async fn an_administrator_without_a_password_sets_the_first_one() {
    for body in [
        serde_json::json!({ "NewPw": "first" }),
        serde_json::json!({ "CurrentPw": "", "NewPw": "first" }),
    ] {
        let s = signed_in_twice().await;
        second_administrator(&s, None).await;
        let token = login(&s.router, SECOND_ADMIN, "", "second").await;
        let (status, _) = call_as(
            &s.router,
            "POST",
            "/Users/Password",
            Some(&token),
            "second",
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        login(&s.router, SECOND_ADMIN, "first", "second").await;
    }
}

/// The ways back in for an administrator who lost their password
/// (docs/CONFIG.md, "Lost administrator password") never ask for it.
#[tokio::test]
async fn an_administrator_who_lost_their_password_gets_back_in() {
    let s = signed_in_twice().await;
    let id = id_of(&s, &s.admin, ADMIN_DEVICE).await;
    let own = format!("/Users/{id}/Password");
    second_administrator(&s, Some("second-pw")).await;

    // The PIN from the server's data directory becomes the password.
    let router = &s.router;
    let post = |uri: &'static str, body: serde_json::Value| async move {
        let (status, body) = call_as(router, "POST", uri, None, "lost", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        serde_json::from_slice::<serde_json::Value>(&body).expect("json")
    };
    let started = post(
        "/Users/ForgotPassword",
        serde_json::json!({ "EnteredUsername": ADMIN_USER }),
    )
    .await;
    let file = std::path::PathBuf::from(started["PinFile"].as_str().expect("a PIN file"));
    // `Config::test_stub`'s data directory.
    assert_eq!(
        file.parent(),
        Some(s.harness.temp.path().join("data").as_path())
    );
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).expect("the PIN file")).expect("json");
    let pin = record["Pin"].as_str().expect("a PIN");
    let redeemed = post(
        "/Users/ForgotPassword/Pin",
        serde_json::json!({ "Pin": pin }),
    )
    .await;
    assert_eq!(redeemed["Success"], true);
    let token = login(&s.router, ADMIN_USER, pin, "lost").await;
    let (status, _) = call_as(
        &s.router,
        "POST",
        "/Users/Password",
        Some(&token),
        "lost",
        Some(serde_json::json!({ "CurrentPw": pin, "NewPw": "after-the-pin" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "the PIN is the current one");

    // Another administrator sets it.
    let second = login(&s.router, SECOND_ADMIN, "second-pw", "second").await;
    let set = |password: &'static str| Some(serde_json::json!({ "NewPw": password }));
    let (status, _) = call_as(
        &s.router,
        "POST",
        &own,
        Some(&second),
        "second",
        set("by-another"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "another administrator");
    login(&s.router, ADMIN_USER, "by-another", "lost").await;

    // An API key sets it.
    let (status, _) = call_as(
        &s.router,
        "POST",
        "/Auth/Keys?app=recovery",
        Some(&second),
        "second",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, keys) = call_as(
        &s.router,
        "GET",
        "/Auth/Keys",
        Some(&second),
        "second",
        None,
    )
    .await;
    let keys: serde_json::Value = serde_json::from_slice(&keys).expect("keys json");
    let key = keys["Items"][0]["AccessToken"].as_str().expect("key token");
    let (status, _) = call_as(&s.router, "POST", &own, Some(key), "key", set("by-a-key")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "an API key");
    login(&s.router, ADMIN_USER, "by-a-key", "lost").await;
}

/// `UserController.DeleteUser` → `RevokeUserTokens(user.Id, null)`: every device
/// row of the user goes, not only the user row.
#[tokio::test]
async fn deleting_a_user_revokes_every_token_and_device_of_theirs() {
    let s = signed_in_twice().await;
    assert_eq!(
        device_ids_of(&s).await,
        vec![DEVICE_A.to_owned(), DEVICE_B.to_owned()]
    );

    let (status, body) = call_as(
        &s.router,
        "DELETE",
        &format!("/Users/{}", s.user_id),
        Some(&s.admin),
        ADMIN_DEVICE,
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&body)
    );

    for (token, device) in [(&s.token_a, DEVICE_A), (&s.token_b, DEVICE_B)] {
        assert_eq!(
            me_status(&s.router, token, device).await,
            StatusCode::UNAUTHORIZED,
            "{device} is signed out"
        );
    }
    assert!(
        device_ids_of(&s).await.is_empty(),
        "the deleted user's devices are gone"
    );
}

/// `UserController.UpdateUserPolicy` revokes a newly disabled user's tokens. A
/// disabled account is refused on every request anyway, so the proof that the
/// tokens are gone, and not merely refused, is that they stay refused once the
/// account is enabled again.
#[tokio::test]
async fn disabling_a_user_revokes_their_tokens_for_good() {
    let s = signed_in_twice().await;
    let mut policy = policy_of(&s).await;

    policy["IsDisabled"] = serde_json::Value::Bool(true);
    save_policy(&s, policy.clone()).await;
    let found = device_ids_of(&s).await;
    assert!(found.is_empty(), "{found:?}");

    policy["IsDisabled"] = serde_json::Value::Bool(false);
    save_policy(&s, policy).await;
    for (token, device) in [(&s.token_a, DEVICE_A), (&s.token_b, DEVICE_B)] {
        assert_eq!(
            me_status(&s.router, token, device).await,
            StatusCode::UNAUTHORIZED,
            "{device}'s old token stays revoked after the user is enabled again"
        );
    }
    login(&s.router, USER_NAME, USER_PASSWORD, DEVICE_A).await;
}

/// Jellyfin 12.1 registers `DeviceAccessHost`, and `UpdatePolicyAsync` raises
/// `OnUserUpdated`: after a policy save, every device of the user that the
/// policy no longer allows is logged out. Before, only a new sign-in from it
/// was refused, and its token kept working.
#[tokio::test]
async fn a_policy_that_no_longer_allows_a_device_signs_that_device_out() {
    let s = signed_in_twice().await;
    let mut policy = policy_of(&s).await;
    policy["EnableAllDevices"] = serde_json::Value::Bool(false);
    policy["EnabledDevices"] = serde_json::json!([DEVICE_A]);
    save_policy(&s, policy).await;

    assert_eq!(
        me_status(&s.router, &s.token_a, DEVICE_A).await,
        StatusCode::OK,
        "the allowed device stays signed in"
    );
    assert_eq!(
        me_status(&s.router, &s.token_b, DEVICE_B).await,
        StatusCode::UNAUTHORIZED,
        "the device the policy dropped is signed out"
    );
    assert_eq!(device_ids_of(&s).await, vec![DEVICE_A.to_owned()]);
}

/// Signing in again on the same device replaces that device's token: the
/// predecessor is refused on the next request, while the user's other device
/// keeps working.
#[tokio::test]
async fn a_same_device_sign_in_revokes_only_its_predecessor() {
    let s = signed_in_twice().await;
    let renewed = login(&s.router, USER_NAME, USER_PASSWORD, DEVICE_A).await;
    assert_ne!(renewed, s.token_a);
    assert_eq!(
        me_status(&s.router, &s.token_a, DEVICE_A).await,
        StatusCode::UNAUTHORIZED,
        "the predecessor token is revoked"
    );
    assert_eq!(
        me_status(&s.router, &renewed, DEVICE_A).await,
        StatusCode::OK
    );
    assert_eq!(
        me_status(&s.router, &s.token_b, DEVICE_B).await,
        StatusCode::OK
    );
}

/// An API key keeps working while it exists (the second use is a cache hit)
/// and is refused on the first request after `DELETE /Auth/Keys/{key}`: the
/// server's API-key manager must share the authorization context's cache.
#[tokio::test]
async fn deleting_an_api_key_revokes_its_cached_resolution_at_once() {
    let s = signed_in_twice().await;
    let admin_call = |method: &'static str, uri: &'static str| {
        call_as(&s.router, method, uri, Some(&s.admin), ADMIN_DEVICE, None)
    };
    assert_eq!(
        admin_call("POST", "/Auth/Keys?app=automation").await.0,
        StatusCode::NO_CONTENT
    );
    let (status, body) = admin_call("GET", "/Auth/Keys").await;
    assert_eq!(status, StatusCode::OK);
    let keys: serde_json::Value = serde_json::from_slice(&body).expect("keys json");
    let key = keys["Items"][0]["AccessToken"]
        .as_str()
        .expect("key token")
        .to_owned();
    // `/Sessions` needs an authenticated caller even before the startup
    // wizard completes (`/System/Info` does not).
    let with_key = format!("/Sessions?ApiKey={key}");
    let (status, _) = call_as(&s.router, "GET", "/Sessions", None, "automation", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no key, no access");
    for _ in 0..2 {
        let (status, _) = call_as(&s.router, "GET", &with_key, None, "automation", None).await;
        assert_eq!(status, StatusCode::OK, "the key authenticates");
    }

    let (status, _) = call_as(
        &s.router,
        "DELETE",
        &format!("/Auth/Keys/{key}"),
        Some(&s.admin),
        ADMIN_DEVICE,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call_as(&s.router, "GET", &with_key, None, "automation", None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a deleted key is refused at once"
    );
}

/// A client side of the session WebSocket.
type ClientSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Serves `router` on an ephemeral loopback port, for real sockets.
async fn serve(router: &axum::Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let served = router.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, served).await;
    });
    addr
}

/// Opens `token`'s session socket and reads its greeting, which is sent once
/// the socket is registered for its session.
async fn open_socket(addr: std::net::SocketAddr, token: &str) -> ClientSocket {
    use futures_util::StreamExt as _;
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/socket?ApiKey={token}"))
            .await
            .expect("upgrade");
    let greeting = socket.next().await.expect("open").expect("greeting");
    assert!(greeting.to_string().contains("ForceKeepAlive"));
    socket
}

/// Asserts that the server closes `socket` with the frame Jellyfin 12.4 sends
/// (`WebSocketConnection.DisposeAsyncCore`).
async fn assert_closed(socket: &mut ClientSocket, label: &str) {
    use futures_util::StreamExt as _;
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};
    let close = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Close(frame))) => return frame.expect("a close code"),
                Some(Ok(_)) => {}
                other => panic!("{label}: expected a close frame, got {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: the socket stayed open"));
    assert_eq!(close.code, CloseCode::Normal, "{label}");
    assert_eq!(close.reason.as_str(), "System Shutdown", "{label}");
}

/// Asserts that `socket` is still served: its `KeepAlive` is acknowledged.
async fn assert_open(socket: &mut ClientSocket, label: &str) {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;
    socket
        .send(Message::text(r#"{"MessageType":"KeepAlive"}"#))
        .await
        .unwrap_or_else(|e| panic!("{label}: {e}"));
    let ack = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
        .await
        .unwrap_or_else(|_| panic!("{label}: no answer"));
    match ack {
        Some(Ok(Message::Text(text))) => assert!(text.contains("KeepAlive"), "{label}: {text}"),
        other => panic!("{label}: expected the acknowledgement, got {other:?}"),
    }
}

/// `SessionManager.Logout(Device)` → `OnSessionEnded` → `SessionInfo.DisposeAsync`:
/// a device's sign-out closes every socket its session has open, whichever way
/// it is signed out, and no other device's.
#[tokio::test]
async fn signing_a_device_out_closes_its_open_sockets() {
    let s = signed_in_twice().await;
    let addr = serve(&s.router).await;
    let mut admin = open_socket(addr, &s.admin).await;
    let mut first_a = open_socket(addr, &s.token_a).await;
    let mut second_a = open_socket(addr, &s.token_a).await;
    let mut on_b = open_socket(addr, &s.token_b).await;

    let (status, _) = call_as(
        &s.router,
        "POST",
        "/Sessions/Logout",
        Some(&s.token_a),
        DEVICE_A,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_closed(&mut first_a, "first socket of the device that logged out").await;
    assert_closed(&mut second_a, "its second socket").await;
    assert_open(&mut on_b, "the user's other device").await;

    let (status, _) = call_as(
        &s.router,
        "DELETE",
        &format!("/Devices?id={DEVICE_B}"),
        Some(&s.admin),
        ADMIN_DEVICE,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_closed(&mut on_b, "the deleted device").await;
    assert_open(&mut admin, "the administrator's device").await;
}

/// Signing in again on a device replaces its token, so the socket the old token
/// opened closes, and the new token's stays open.
#[tokio::test]
async fn a_same_device_sign_in_closes_its_predecessors_socket() {
    let s = signed_in_twice().await;
    let addr = serve(&s.router).await;
    let mut old = open_socket(addr, &s.token_a).await;

    let renewed = login(&s.router, USER_NAME, USER_PASSWORD, DEVICE_A).await;
    let mut new = open_socket(addr, &renewed).await;
    assert_closed(&mut old, "the predecessor's socket").await;
    assert_open(&mut new, "the new sign-in's socket").await;
}

/// Deleting an API key closes every socket opened with it, and no other: two
/// keys of one name share a session, which lasts as long as either has one. A
/// client that stopped reading, whose socket's task is blocked in a write, is
/// no exception.
#[tokio::test]
async fn deleting_an_api_key_closes_its_open_sockets() {
    let s = signed_in_twice().await;
    let addr = serve(&s.router).await;
    let send = |method: &'static str, uri: String, body: Option<serde_json::Value>| {
        let (router, admin) = (s.router.clone(), s.admin.clone());
        async move { call_as(&router, method, &uri, Some(&admin), ADMIN_DEVICE, body).await }
    };
    for _ in 0..2 {
        let (status, _) = send("POST", "/Auth/Keys?app=automation".to_owned(), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let (_, body) = send("GET", "/Auth/Keys".to_owned(), None).await;
    let keys: serde_json::Value = serde_json::from_slice(&body).expect("keys json");
    let key = |at: usize| {
        let token = keys["Items"][at]["AccessToken"].as_str();
        token.expect("key token").to_owned()
    };
    let key_sessions = || async {
        let (_, body) = send("GET", "/Sessions".to_owned(), None).await;
        let mut sessions: Vec<serde_json::Value> = serde_json::from_slice(&body).expect("json");
        sessions.retain(|session| session["Client"] == "automation");
        sessions
    };
    let mut admin = open_socket(addr, &s.admin).await;
    let mut on_a = open_socket(addr, &s.token_a).await;
    let mut first = open_socket(addr, &key(0)).await;
    let mut first_again = open_socket(addr, &key(0)).await;
    let mut second = open_socket(addr, &key(1)).await;
    assert_eq!(key_sessions().await.len(), 1, "the keys share a session");

    let (status, _) = send("DELETE", format!("/Auth/Keys/{}", key(0)), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_closed(&mut first, "the deleted key's first socket").await;
    assert_closed(&mut first_again, "its second socket").await;
    assert_open(&mut second, "the other key of that name").await;
    assert_open(&mut on_a, "a signed-in device").await;
    assert_open(&mut admin, "the administrator's device").await;
    let left = key_sessions().await;
    assert_eq!(left.len(), 1, "the other key's session stays");

    // Far more than the kernel buffers of a loopback connection, never read.
    let message = format!("/Sessions/{}/Message", left[0]["Id"].as_str().expect("id"));
    for _ in 0..200 {
        let text = serde_json::json!({ "Text": "x".repeat(256 * 1024) });
        let (status, _) = send("POST", message.clone(), Some(text)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(key_sessions().await.len(), 1, "its socket is still served");
    let (status, _) = send("DELETE", format!("/Auth/Keys/{}", key(1)), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !key_sessions().await.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the last socket ended, and the session with it");
    assert_open(&mut admin, "the administrator's device").await;
}
