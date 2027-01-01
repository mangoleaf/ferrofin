//! A refused password sign-in is announced (C# `AuthenticationRequestEventArgs`)
//! by the name it tried, whatever refused it: not with the address, and never
//! with the password.

use ferrofin_db::enums::PermissionKind;
use ferrofin_model::secret::Secret;
use ferrofin_traits::events::AUTHENTICATION_FAILED;
use ferrofin_traits::library::UserManager as _;
use ferrofin_traits::session::{AuthenticationRequest, SessionManager as _};
use uuid::Uuid;

use super::{manager_with_events, record_event, seed_named_user, set_permission, test_db};
use crate::user_manager::FerrofinUserManager;

#[tokio::test]
async fn a_refused_sign_in_is_announced_by_the_name_it_tried() {
    let db = test_db().await;
    let (mgr, events) = manager_with_events(&db);
    let failed = record_event(&events, AUTHENTICATION_FAILED);
    let id = Uuid::new_v4();
    let bob = seed_named_user(&db, id, "bob").await;
    set_permission(&db, &bob.id, PermissionKind::EnableRemoteAccess, true)
        .await
        .unwrap();
    FerrofinUserManager::new(db.clone())
        .change_password(id, "right")
        .await
        .unwrap();
    let attempt = |name: &str, password: &str| AuthenticationRequest {
        username: Some(name.to_owned()),
        password: Some(Secret::new(password)),
        app: Some("Web".to_owned()),
        app_version: Some("1.0".to_owned()),
        device_id: Some("dev-1".to_owned()),
        device_name: Some("Firefox".to_owned()),
        remote_endpoint: Some("127.0.0.1".to_owned()),
        ..AuthenticationRequest::default()
    };

    let long = "ü".repeat(1000);
    // The last has the password right, but no `EnableAllDevices`.
    for (name, password) in [
        ("bob", "guess"),
        ("nobody", "guess"),
        (&long, "guess"),
        ("bob", "right"),
    ] {
        let refused = mgr.authenticate_new_session(&attempt(name, password)).await;
        assert!(refused.is_err());
    }
    let named = |name: &str| serde_json::json!({ "UserName": name });
    let expected = ["bob", "nobody", &"ü".repeat(256), "bob"].map(named);
    assert_eq!(*failed.lock().unwrap(), expected);

    set_permission(&db, &bob.id, PermissionKind::EnableAllDevices, true)
        .await
        .unwrap();
    mgr.authenticate_new_session(&attempt("bob", "right"))
        .await
        .expect("signed in");
    assert_eq!(failed.lock().unwrap().len(), 4, "a success is no failure");
}
