//! What becomes of an account is announced to the server's event consumers
//! (upstream's `UserCreatedEventArgs`, `UserPasswordChangedEventArgs`,
//! `UserLockedOutEventArgs` and `UserDeletedEventArgs`), by its id and name.

use std::sync::{Arc, Mutex};

use ferrofin_db::sql;
use ferrofin_traits::events::{USER_CREATED, USER_DELETED, USER_LOCKED_OUT, USER_PASSWORD_CHANGED};
use ferrofin_traits::library::UserManager as _;
use uuid::Uuid;

use super::FerrofinUserManager;
use crate::event_manager::{FerrofinEventManager, consumer_done};

#[tokio::test]
async fn an_account_is_announced_from_its_creation_to_its_removal() {
    let db = crate::test_support::test_db().await;
    let bus = FerrofinEventManager::new();
    let seen = Arc::new(Mutex::new(Vec::<(&str, serde_json::Value)>::new()));
    for event in [
        USER_CREATED,
        USER_DELETED,
        USER_LOCKED_OUT,
        USER_PASSWORD_CHANGED,
    ] {
        let sink = Arc::clone(&seen);
        bus.subscribe(
            event,
            Arc::new(move |payload: &str| {
                let payload = serde_json::from_str(payload).expect("JSON");
                sink.lock().unwrap().push((event, payload));
                consumer_done()
            }),
        );
    }
    let users = FerrofinUserManager::new(db.clone()).with_events(Arc::new(bus));
    users.create_first_admin("root").await.expect("an admin");
    seen.lock().unwrap().clear();

    let dan = users.create_user("dan").await.expect("created");
    assert!(users.create_user("dan").await.is_err(), "taken");
    let id = Uuid::parse_str(&dan.id).expect("uuid");
    users.change_password(id, "pw").await.expect("changed");
    sql::query(r#"UPDATE "Users" SET "LoginAttemptsBeforeLockout" = 2 WHERE "Id" = ?1"#)
        .bind(&dan.id)
        .execute(db.writer())
        .await
        .expect("a threshold");
    for _ in 0..2 {
        let refused = users.authenticate_user("dan", "bad", "127.0.0.1", true);
        assert!(refused.await.expect("an answer").is_none());
    }
    users.delete_user(id).await.expect("deleted");
    assert!(users.delete_user(id).await.is_err(), "gone");

    let account = serde_json::json!({ "UserId": id, "UserName": "dan" });
    let expected = [
        USER_CREATED,
        USER_PASSWORD_CHANGED,
        USER_LOCKED_OUT,
        USER_DELETED,
    ];
    let expected = expected.map(|event| (event, account.clone()));
    assert_eq!(*seen.lock().unwrap(), expected);
}
