//! A plugin's own playlists, collections and tags, over the server's own
//! managers and database: it changes what it made, for whom it may, and
//! nothing else.

use std::path::PathBuf;

use ferrofin_model::entities::MetadataField;
use ferrofin_model::playlists::{PlaylistCreationRequest, PlaylistUserUpdateRequest};
use ferrofin_wasm::access::Caller;
use ferrofin_wasm::bindings::HostState;
use ferrofin_wasm::bindings::host::Host as _;
use ferrofin_wasm::bindings::types::{CollectionChanges, ItemTags};
use uuid::Uuid;

mod common;
#[path = "common/lists.rs"]
mod lists;
use lists::Server;

/// Changes that change nothing.
const NOTHING: CollectionChanges = CollectionChanges {
    name: None,
    sort_name: None,
    overview: None,
    item_ids: None,
    image: None,
};

async fn tag(server: &Server, id: Uuid, tags: &[&str]) -> Result<u32, String> {
    let items = vec![item_tags(id, tags)];
    server.task(move |host| host.set_own_tags(items)).await
}

fn item_tags(id: Uuid, tags: &[&str]) -> ItemTags {
    ItemTags {
        item_id: id.to_string(),
        tags: tags.iter().map(|&tag| tag.to_owned()).collect(),
    }
}

fn ids(ids: &[Uuid]) -> Vec<String> {
    ids.iter().map(Uuid::to_string).collect()
}

/// A small PNG file.
fn png() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4, 6)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_keeps_a_playlist_for_a_user() {
    let server = Server::start().await;
    let (a, b, c) = (server.a, server.b, server.c);
    let owner = server.viewer.to_string();

    // An item its user may not open, a library, no such user, and no name.
    let name = "Next".to_owned();
    let library = server.row(&a.to_string()).await.unwrap().parent_id;
    let library = library.unwrap().parse().unwrap();
    for (owner, name, item) in [
        (owner.clone(), name.clone(), c),
        (owner.clone(), name.clone(), library),
        (Uuid::new_v4().to_string(), name.clone(), a),
        (owner.clone(), " ".to_owned(), a),
        (owner.clone(), "x".repeat(257), a),
    ] {
        let create =
            move |host: &mut HostState| host.create_playlist(owner, name, ids(&[a, item]), false);
        server.task(create).await.unwrap_err();
    }
    let list = {
        let owner = owner.clone();
        let create =
            move |host: &mut HostState| host.create_playlist(owner, name, ids(&[b, a, b]), false);
        server.task(create).await.unwrap()
    };
    // In the given order, an item twice.
    assert_eq!(server.members(&list).await, [b, a, b]);
    let access = |user| (server.cx().playlists).get_playlist_access(list.parse().unwrap(), user);
    assert_eq!(
        access(server.viewer).await.unwrap().level,
        ferrofin_traits::collections::PlaylistAccessLevel::Owner
    );
    access(server.other).await.unwrap_err();

    // Renamed and reordered, by a task and by its user; not with an item the
    // user may not open, and not for anybody else.
    for caller in [Caller::Background, Caller::User(server.viewer)] {
        for items in [[a, b], [b, a]] {
            let id = list.clone();
            let update = move |host: &mut HostState| {
                host.update_playlist(id, Some(" Later ".to_owned()), Some(ids(&items)))
            };
            server.call(caller, update).await.unwrap();
            assert_eq!(server.members(&list).await, items);
        }
        let id = list.clone();
        let hidden = move |host: &mut HostState| host.update_playlist(id, None, Some(ids(&[c])));
        server.call(caller, hidden).await.unwrap_err();
    }
    assert_eq!(server.row(&list).await.unwrap().name.unwrap(), "Later");
    let id = list.clone();
    let theirs = move |host: &mut HostState| {
        [
            host.update_playlist(id.clone(), Some("Mine".to_owned()), None),
            host.create_playlist(owner, "Theirs".to_owned(), Vec::new(), false)
                .map(drop),
            host.delete_own_list(id),
        ]
    };
    for refused in server.call(Caller::User(server.other), theirs).await {
        let refused = refused.unwrap_err();
        assert!(
            refused.contains("only for the user who made it"),
            "{refused}"
        );
    }
    assert_eq!(server.members(&list).await, [b, a]);

    // It takes no folder, is no collection, and goes with its folder.
    let id = list.clone();
    let folder = PathBuf::from(server.row(&list).await.unwrap().path.unwrap());
    assert!(folder.is_dir());
    let end = move |host: &mut HostState| {
        let changes = CollectionChanges {
            name: Some("Set".to_owned()),
            ..NOTHING
        };
        let as_collection = host.update_own_collection(id.clone(), changes);
        assert!(as_collection.unwrap_err().contains("is a playlist"));
        let folder = host.update_playlist(id.clone(), None, Some(ids(&[a, library])));
        assert!(folder.unwrap_err().contains("a playlist holds films"));
        // Twice is no error: a plugin may have stopped before it noted the
        // first.
        host.delete_own_list(id.clone()).unwrap();
        host.delete_own_list(id.clone()).unwrap();
        host.update_playlist(id, None, None)
    };
    assert!(server.task(end).await.unwrap_err().starts_with("gone"));
    assert!(server.row(&list).await.is_none());
    assert!(!folder.exists());
}

/// The id of a list follows from the name of its folder, so what a user makes
/// under the name of a deleted one gets its id. It is the user's.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_a_user_makes_again_is_not_the_plugins() {
    let server = Server::start().await;
    let (a, b, owner) = (server.a, server.b, server.viewer.to_string());
    let (playlist, collection) = server
        .task(move |host| {
            (
                host.create_playlist(owner, "Favs".to_owned(), ids(&[a]), true)
                    .unwrap(),
                host.create_collection("Best".to_owned(), ids(&[a]))
                    .unwrap(),
            )
        })
        .await;
    let change = |playlist: &str, collection: &str| {
        let (playlist, collection) = (playlist.to_owned(), collection.to_owned());
        move |host: &mut HostState| {
            let changes = CollectionChanges {
                overview: Some("Mine".to_owned()),
                ..NOTHING
            };
            [
                host.update_playlist(playlist, None, Some(ids(&[b]))),
                host.update_own_collection(collection.clone(), changes),
                host.update_collection(collection, ids(&[b]), Vec::new()),
            ]
        }
    };
    for changed in server.task(change(&playlist, &collection)).await {
        changed.unwrap();
    }

    server.delete(&playlist).await;
    server.delete(&collection).await;
    for gone in server.task(change(&playlist, &collection)).await {
        assert!(gone.unwrap_err().starts_with("gone"));
    }
    let request = PlaylistCreationRequest {
        name: Some("Favs".to_owned()),
        item_id_list: vec![a],
        user_id: server.viewer,
        ..PlaylistCreationRequest::default()
    };
    let again = server.cx().playlists.create_playlist(&request).await;
    assert_eq!(again.unwrap().id.parse(), playlist.parse::<Uuid>());
    let options = ferrofin_traits::collections::CollectionCreationOptions {
        name: "Best".to_owned(),
        item_id_list: vec![a],
        ..Default::default()
    };
    let again = server.cx().collections.create_collection(&options).await;
    assert_eq!(again.unwrap().id.parse(), collection.parse::<Uuid>());
    for list in [&playlist, &collection] {
        // Made later than this test takes.
        let later =
            r#"UPDATE "BaseItems" SET "DateCreated" = '2030-01-02 03:04:05' WHERE "Id" = ?1"#;
        server.set(later, list).await;
    }
    for gone in server.task(change(&playlist, &collection)).await {
        assert!(gone.unwrap_err().starts_with("gone"));
    }
    // Taking them off the record leaves them alone.
    let lists = [playlist.clone(), collection.clone()];
    server
        .task(move |host| lists.map(|list| host.delete_own_list(list).unwrap()))
        .await;
    for list in [&playlist, &collection] {
        assert_eq!(server.members(list).await, [a]);
    }
    for refused in server.task(change(&playlist, &collection)).await {
        assert!(refused.unwrap_err().contains("not owned"));
    }
}

/// Also when it is public, so that its former user may still open it.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_playlist_that_went_to_somebody_else_is_gone(#[values(false, true)] public: bool) {
    let server = Server::start().await;
    let (a, owner) = (server.a, server.viewer.to_string());
    let list = server
        .task(move |host| host.create_playlist(owner, "Next".to_owned(), ids(&[a]), public))
        .await
        .unwrap();
    let playlists = &server.cx().playlists;
    let share = PlaylistUserUpdateRequest {
        id: list.parse().unwrap(),
        user_id: server.other,
        can_edit: Some(true),
    };
    playlists.add_user_to_shares(&share).await.unwrap();
    playlists.remove_playlists(server.viewer).await.unwrap();
    assert!(server.row(&list).await.is_some());
    let id = list.clone();
    let gone = server
        .task(move |host| host.update_playlist(id, Some("Mine".to_owned()), None))
        .await;
    assert!(gone.unwrap_err().starts_with("gone"));
    let id = list.clone();
    server
        .task(move |host| host.delete_own_list(id))
        .await
        .unwrap();
    assert!(server.row(&list).await.is_some());
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines, reason = "one collection through every change")]
async fn a_plugin_describes_and_orders_its_collection() {
    let server = Server::start().await;
    let (a, b, c) = (server.a, server.b, server.c);
    let set = server
        .task(move |host| host.create_collection("Best".to_owned(), ids(&[a])))
        .await
        .unwrap();
    let all = || CollectionChanges {
        name: Some("The Best".to_owned()),
        sort_name: Some("Best 01".to_owned()),
        overview: Some(" Hand-picked. ".to_owned()),
        item_ids: Some(ids(&[c, b, a, b])),
        image: Some(png()),
    };
    let update = |changes: CollectionChanges| {
        let set = set.clone();
        move |host: &mut HostState| host.update_own_collection(set, changes)
    };
    // Only for an administrator in a web request, and all of it or nothing.
    server
        .set_policy(server.viewer, |policy| {
            policy.enable_collection_management = true;
        })
        .await;
    let refused = server
        .call(Caller::User(server.viewer), update(all()))
        .await;
    assert_eq!(refused.unwrap_err(), "the user may not edit collections");
    for bad in [
        CollectionChanges {
            name: Some(String::new()),
            ..all()
        },
        CollectionChanges {
            sort_name: Some("x".repeat(257)),
            ..all()
        },
        CollectionChanges {
            overview: Some("é".repeat(10_001)),
            ..all()
        },
        CollectionChanges {
            item_ids: Some(vec!["junk".to_owned()]),
            ..all()
        },
        CollectionChanges {
            item_ids: Some(vec![a.to_string(); 5001]),
            ..all()
        },
        CollectionChanges {
            image: Some(b"GIF89a".to_vec()),
            ..all()
        },
        CollectionChanges {
            overview: Some("a\u{1}b".to_owned()),
            ..all()
        },
        // One that only starts as an image, with its size and without.
        CollectionChanges {
            image: Some(png()[..png().len() / 2].to_vec()),
            ..all()
        },
        CollectionChanges {
            image: Some(b"\x89PNG\r\n\x1a\nand no more".to_vec()),
            ..all()
        },
        CollectionChanges {
            image: Some(b"\xFF\xD8\xFF\xE0and no more".to_vec()),
            ..all()
        },
    ] {
        server.task(update(bad)).await.unwrap_err();
    }
    assert_eq!(server.members(&set).await, [a]);
    assert_eq!(server.row(&set).await.unwrap().name.unwrap(), "Best");
    let left = std::fs::read_dir(server.dir.path()).unwrap();
    let mut left = left.map(|file| file.unwrap().file_name().into_string().unwrap());
    assert!(!left.any(|file| file.ends_with(".poster")));

    let administrator = Caller::Administrator(Some(server.other));
    server.call(administrator, update(all())).await.unwrap();
    assert_eq!(server.members(&set).await, [c, b, a]);
    let row = server.row(&set).await.unwrap();
    assert_eq!(row.name.as_deref(), Some("The Best"));
    assert_eq!(row.forced_sort_name.as_deref(), Some("Best 01"));
    assert_eq!(row.overview.as_deref(), Some("Hand-picked."));
    let data: serde_json::Value = serde_json::from_str(row.data.as_deref().unwrap()).unwrap();
    assert_eq!(data["DisplayOrder"], "Default");
    let folder = PathBuf::from(row.path.as_deref().unwrap());
    // In the server's own data, beside the collection.
    let files = || -> Vec<PathBuf> {
        let files = std::fs::read_dir(&folder).unwrap();
        files.map(|file| file.unwrap().path()).collect()
    };
    let [poster] = files().try_into().unwrap();
    assert_eq!(std::fs::read(&poster).unwrap(), png());

    // Empty takes away; what is not named stays.
    let empty = CollectionChanges {
        sort_name: Some(String::new()),
        overview: Some(String::new()),
        ..NOTHING
    };
    server.task(update(empty)).await.unwrap();
    server.task(update(NOTHING)).await.unwrap();
    let row = server.row(&set).await.unwrap();
    assert_eq!((row.forced_sort_name, row.overview), (None, None));
    assert_eq!(server.members(&set).await, [c, b, a]);

    // What an administrator locked stays.
    let locked = [MetadataField::Name.json_value()];
    let library = &server.cx().library;
    let id: Uuid = set.parse().unwrap();
    library
        .update_item_locked_fields(id, &locked)
        .await
        .unwrap();
    let changes = CollectionChanges {
        name: Some("Worse".to_owned()),
        overview: Some("New".to_owned()),
        ..NOTHING
    };
    server.task(update(changes)).await.unwrap();
    let row = server.row(&set).await.unwrap();
    assert_eq!(row.name.as_deref(), Some("The Best"));
    assert_eq!(row.overview.as_deref(), Some("New"));
    let lock = r#"UPDATE "BaseItems" SET "IsLocked" = 1 WHERE "Id" = ?1"#;
    server.set(lock, &set).await;
    std::fs::remove_file(poster).unwrap();
    let changes = CollectionChanges {
        item_ids: Some(ids(&[a])),
        ..all()
    };
    server.task(update(changes)).await.unwrap();
    let row = server.row(&set).await.unwrap();
    assert_eq!(row.overview.as_deref(), Some("New"));
    assert_eq!(server.members(&set).await, [a]);
    assert_eq!(files(), Vec::<PathBuf>::new());

    // Deleting it needs what deleting it in the web client does.
    let end = |set: &str| {
        let set = set.to_owned();
        move |host: &mut HostState| host.delete_own_list(set)
    };
    let refused = server.call(Caller::User(server.other), end(&set)).await;
    assert_eq!(refused.unwrap_err(), "the user may not manage collections");
    server.task(end(&set)).await.unwrap();
    assert!(server.row(&set).await.is_none());
    assert!(!folder.exists());
    assert!(server.row(&a.to_string()).await.is_some());
}

/// The collections made before the record held more than their ids.
#[tokio::test(flavor = "multi_thread")]
async fn a_collection_made_before_stays_the_plugins() {
    let server = Server::start().await;
    let options = ferrofin_traits::collections::CollectionCreationOptions {
        name: "Best".to_owned(),
        ..Default::default()
    };
    let made = server.cx().collections.create_collection(&options).await;
    let set = made.unwrap().id.to_lowercase();
    let earlier = serde_json::to_vec(&[&set, &server.a.to_string()]).unwrap();
    ferrofin_wasm::capabilities::set_state(
        Some(&server.state()),
        "host:collections",
        Some(earlier),
    )
    .unwrap();
    let (a, b, id) = (server.a, server.b, set.clone());
    let update = move |host: &mut HostState| host.update_collection(id, ids(&[b]), Vec::new());
    server.task(update).await.unwrap();
    assert_eq!(server.members(&set).await, [b]);

    // Only a collection is one.
    let movie = server.a.to_string();
    let id = movie.clone();
    let gone = server.task(move |host| host.update_collection(id, Vec::new(), Vec::new()));
    assert!(gone.await.unwrap_err().starts_with("gone"));
    // Nor is what a user makes under its id once the plugin was told.
    let collection = r#"UPDATE "BaseItems" SET "Type" = 'MediaBrowser.Controller.Entities.Movies.BoxSet' WHERE "Id" = ?1"#;
    server.set(collection, &movie).await;
    let gone = server.task(move |host| host.delete_own_list(movie));
    gone.await.unwrap();
    assert!(server.row(&a.to_string()).await.is_some());

    // The first call recorded its date, so one made again is somebody else's.
    let made = server.row(&set).await.unwrap().date_created;
    let another = r#"UPDATE "BaseItems" SET "DateCreated" = '2030-01-02 03:04:05' WHERE "Id" = ?1"#;
    server.set(another, &set).await;
    assert_ne!(server.row(&set).await.unwrap().date_created, made);
    let id = set.clone();
    let update = move |host: &mut HostState| host.update_collection(id, ids(&[a]), Vec::new());
    assert!(server.task(update).await.unwrap_err().starts_with("gone"));
    assert_eq!(server.members(&set).await, [b]);
}

/// A state over a limit that was lowered finds its lists, and lets them and
/// its tags go. One that is only full takes the tags it has once more.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_state_lets_go_of_a_list() {
    let server = Server::start().await;
    let a = server.a;
    let make = move |host: &mut HostState| {
        host.set_own_tags(vec![item_tags(a, &["4K"])]).unwrap();
        host.create_collection("Best".to_owned(), ids(&[a]))
    };
    let set = server.task(make).await.unwrap();
    let state = std::fs::read(server.state()).unwrap();
    let state: std::collections::BTreeMap<String, String> = serde_json::from_slice(&state).unwrap();
    let full = state.iter().map(|(k, v)| k.len() + v.len() / 2).sum();
    let tag = move |host: &mut HostState| {
        host.state_total_cap = full;
        host.set_own_tags(vec![item_tags(a, &["HDR"])]).unwrap_err();
        host.set_own_tags(vec![item_tags(a, &["4k"])]).unwrap();
        host.state_total_cap = 32;
        host.set_own_tags(vec![item_tags(a, &[])])
    };
    assert_eq!(server.task(tag).await, Ok(1));
    assert_eq!(server.tags(a).await, None);
    let id = set.clone();
    let end = move |host: &mut HostState| {
        host.state_total_cap = 32;
        host.create_collection("More".to_owned(), Vec::new())
            .unwrap_err();
        host.delete_own_list(id)
    };
    server.task(end).await.unwrap();
    assert!(server.row(&set).await.is_none());
}

/// Also not in the background, where nobody's access is checked.
#[tokio::test(flavor = "multi_thread")]
async fn a_collection_of_an_unknown_item_is_not_made() {
    let server = Server::start().await;
    let items = ids(&[server.a, Uuid::new_v4()]);
    let make = move |host: &mut HostState| host.create_collection("Best".to_owned(), items);
    let refused = server.task(make).await.unwrap_err();
    assert!(refused.contains("no such library item"), "{refused}");
    let make = |host: &mut HostState| host.create_collection("A\nB".to_owned(), Vec::new());
    assert!(server.task(make).await.unwrap_err().contains("one line"));
    assert_eq!(server.lists().await, 0);
    assert!(!server.state().exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_takes_away_only_tags_it_added() {
    let server = Server::start().await;
    let (a, b) = (server.a, server.b);
    let heist = r#"UPDATE "BaseItems" SET "Tags" = 'Heist|HDR' WHERE "Id" = ?1"#;
    server.set(heist, &a.to_string()).await;

    assert_eq!(tag(&server, a, &["4K", "hdr", "4k"]).await, Ok(1));
    assert_eq!(server.tags(a).await.as_deref(), Some("Heist|HDR|4K"));
    // The HDR one was there before.
    assert_eq!(tag(&server, a, &["Dolby"]).await, Ok(1));
    assert_eq!(server.tags(a).await.as_deref(), Some("Heist|HDR|Dolby"));
    assert_eq!(tag(&server, a, &[]).await, Ok(1));
    assert_eq!(server.tags(a).await.as_deref(), Some("Heist|HDR"));

    // One that is gone is passed over, as is one whose tags are locked.
    let library = &server.cx().library;
    let locked = [MetadataField::Tags.json_value()];
    library.update_item_locked_fields(a, &locked).await.unwrap();
    let items = vec![
        item_tags(Uuid::new_v4(), &["4K"]),
        item_tags(a, &["4K"]),
        item_tags(b, &["4K"]),
    ];
    let tagged = server.task(move |host| host.set_own_tags(items)).await;
    assert_eq!(tagged, Ok(3));
    assert_eq!(server.tags(a).await.as_deref(), Some("Heist|HDR"));
    assert_eq!(server.tags(b).await.as_deref(), Some("4K"));

    // A tag that decides what somebody may see is not for a plugin.
    server
        .set_policy(server.viewer, |policy| {
            policy.blocked_tags = vec!["4K".to_owned()];
        })
        .await;
    let refused = tag(&server, a, &["4k"]).await.unwrap_err();
    assert!(refused.contains("parental controls"), "{refused}");
    assert_eq!(tag(&server, b, &[]).await, Ok(1));
    assert_eq!(server.tags(b).await.as_deref(), Some("4K"));
    server
        .set_policy(server.viewer, |policy| policy.blocked_tags.clear())
        .await;
    assert_eq!(tag(&server, b, &[]).await, Ok(1));
    assert_eq!(server.tags(b).await, None);

    let items = vec![item_tags(b, &["4K"])];
    let by_user = Caller::User(server.viewer);
    let refused = server
        .call(by_user, move |host| host.set_own_tags(items))
        .await;
    assert_eq!(refused.unwrap_err(), "the user may not edit tags");
    let many = vec![item_tags(b, &["4K"]); 1001];
    let refused = server.task(move |host| host.set_own_tags(many)).await;
    assert!(refused.unwrap_err().contains("at most 1000 items"));
    assert_eq!(server.tags(b).await, None);
}

/// A record without room for a list or a tag refuses it before it is made:
/// the plugin could not take it back.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_made_that_cannot_be_recorded() {
    let server = Server::start().await;
    let (a, owner) = (server.a, server.viewer.to_string());
    let refused = server
        .task(move |host| {
            host.state_total_cap = 32;
            [
                host.create_playlist(owner, "Next".to_owned(), ids(&[a]), false),
                host.create_collection("Best".to_owned(), ids(&[a])),
                host.set_own_tags(vec![item_tags(a, &["4K"])])
                    .map(|n| n.to_string()),
            ]
        })
        .await;
    for refused in refused {
        assert!(refused.unwrap_err().contains("would exceed 32 bytes"));
    }
    assert_eq!(server.tags(a).await, None);
    assert_eq!(server.lists().await, 0);
    assert!(!server.state().exists());
}

/// Without time left the plugin is told how far it came: nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn tagging_stops_before_the_call_runs_out() {
    let server = Server::start().await;
    let (a, b) = (server.a, server.b);
    let done = server
        .task(move |host| {
            let items = vec![item_tags(a, &["4K"]), item_tags(b, &["4K"])];
            host.call_deadline = std::time::Instant::now();
            host.set_own_tags(items)
        })
        .await;
    assert_eq!(
        done,
        Err(ferrofin_wasm::capabilities::OUT_OF_TIME.to_owned())
    );
    assert_eq!(server.tags(a).await, None);
}

/// An item a refresh holds for longer than the call may take ends it, with
/// what came before done and recorded.
#[tokio::test(flavor = "multi_thread")]
async fn tagging_stops_at_an_item_that_is_busy() {
    let server = Server::start().await;
    let (a, b) = (server.a, server.b);
    let busy = server.cx().providers.lock_item_metadata(b).await;
    let tag = move |host: &mut HostState| {
        host.call_deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let done = host.set_own_tags(vec![item_tags(a, &["4K"]), item_tags(b, &["4K"])]);
        // With time left for the plugin to act on the answer.
        assert!(std::time::Instant::now() < host.call_deadline);
        done
    };
    assert_eq!(server.task(tag).await, Ok(1));
    assert_eq!(server.tags(a).await.unwrap(), "4K");
    assert_eq!(server.tags(b).await, None);
    drop(busy);
    let untag = move |host: &mut HostState| host.set_own_tags(vec![item_tags(a, &[])]);
    assert_eq!(server.task(untag).await, Ok(1));
    assert_eq!(server.tags(a).await, None);
}

/// A plugin's tags are saved beside the film only in a library that saves its
/// metadata there.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread")]
async fn a_media_folder_is_written_only_when_its_library_says_so(
    #[values(false, true)] save: bool,
) {
    let server = Server::start_with(save).await;
    let (a, media) = (server.a, server.media());
    server
        .task(move |host| {
            let set = host
                .create_collection("Best".to_owned(), ids(&[a]))
                .unwrap();
            let changes = CollectionChanges {
                image: Some(png()),
                ..NOTHING
            };
            host.update_own_collection(set, changes).unwrap();
            host.set_own_tags(vec![item_tags(a, &["4K"])]).unwrap();
        })
        .await;
    let mut files: Vec<_> = std::fs::read_dir(media)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    let films = ["A.mkv", "B.mkv", "C.mkv"];
    let with_saved = ["A.mkv", "B.mkv", "C.mkv", "movie.nfo"];
    assert_eq!(files, if save { &with_saved[..] } else { &films[..] });
}
