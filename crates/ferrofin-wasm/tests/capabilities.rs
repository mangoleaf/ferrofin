//! Unit-level tests for the E2 host capabilities (`http-fetch`,
//! `query-items`, `write-media-segments`) — driven directly against the
//! capability functions with stub managers and a loopback HTTP listener.
//! No wasm involved: the guest-visible plumbing is covered by the fixture
//! and guest tests; these pin down the host-side semantics (caps, scheme
//! and type validation, provider-scoped replacement).

use std::sync::{Arc, Mutex};

use uuid::Uuid;

use ferrofin_model::data::UnratedItem;
use ferrofin_model::media_segments::MediaSegmentType;
use ferrofin_model::users::UserPolicy;
use ferrofin_traits::library::LibraryManager;
use ferrofin_traits::media_segments::MediaSegmentManager;
use ferrofin_wasm::access::{Caller, Group};
use ferrofin_wasm::bindings::HostState;
use ferrofin_wasm::bindings::host::Host as _;
use ferrofin_wasm::bindings::types::{
    self, HttpRequest, ItemQuery, ItemScope, MediaSegment, MessageTarget,
};
use ferrofin_wasm::capabilities::{
    Collaborators, MAX_FILTER_VALUES, MAX_QUERY_ROWS, http_fetch, query_items, set_state,
    write_media_segments,
};

mod common;
use common::{EnabledStub, OneMovieLibrary, RecordingSegments, base_item_query, one_shot_http};

/// A guest-call deadline no test here reaches.
fn far_deadline() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(600)
}

fn client() -> ferrofin_wasm::capabilities::GuestHttp {
    client_reaching("")
}

/// The clients of a plugin the admin listed the private destinations `listed`
/// for.
fn client_reaching(listed: &str) -> ferrofin_wasm::capabilities::GuestHttp {
    ferrofin_wasm::capabilities::GuestHttp::new(
        std::time::Duration::from_secs(5),
        ferrofin_providers::destination::PrivateAllowList::parse(listed).0,
    )
    .unwrap()
}

#[test]
fn http_fetch_round_trips_method_headers_and_body() {
    let (url, server) = one_shot_http("200 OK", b"pong");
    let response = http_fetch(
        &client(),
        "test-plugin",
        1024 * 1024,
        true, // loopback listener — this test exercises transport, not policy
        &ferrofin_wasm::capabilities::EgressPolicy::parse(&["*".to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "POST".to_owned(),
            url,
            headers: vec![("x-plugin".to_owned(), "hello".to_owned())],
            body: Some(b"ping".to_vec()),
        },
    )
    .expect("fetch succeeds");

    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"pong");
    assert!(
        response
            .headers
            .iter()
            .any(|(n, v)| n == "x-demo" && v == "yes"),
        "response headers surface to the guest"
    );
    let raw = String::from_utf8_lossy(&server.join().unwrap()).into_owned();
    assert!(raw.starts_with("POST /hook"), "method+path sent: {raw}");
    assert!(raw.contains("x-plugin: hello"), "request header sent");
    assert!(raw.ends_with("ping"), "request body sent");
}

#[test]
fn http_fetch_rejects_non_http_schemes_and_oversized_bodies() {
    let err = http_fetch(
        &client(),
        "test-plugin",
        1024,
        true,
        &ferrofin_wasm::capabilities::EgressPolicy::parse(&["*".to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url: "file:///etc/passwd".to_owned(),
            headers: Vec::new(),
            body: None,
        },
    )
    .unwrap_err();
    assert!(err.contains("not allowed"), "scheme rejected: {err}");

    // A 64-byte body against an 8-byte cap is refused, not truncated.
    let (url, _server) = one_shot_http("200 OK", &[0x41; 64]);
    let err = http_fetch(
        &client(),
        "test-plugin",
        8,
        true,
        &ferrofin_wasm::capabilities::EgressPolicy::parse(&["*".to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url,
            headers: Vec::new(),
            body: None,
        },
    )
    .unwrap_err();
    assert!(err.contains("exceeds"), "oversized body refused: {err}");
}

fn collaborators(
    library: Arc<dyn LibraryManager>,
    segments: Arc<dyn MediaSegmentManager>,
) -> Collaborators {
    Collaborators {
        lyrics: std::sync::Arc::new(common::StubLyrics::default()),
        subtitles: std::sync::Arc::new(common::StubSubtitles::default()),
        collections: std::sync::Arc::new(common::StubCollections::default()),

        media_streams: std::sync::Arc::new(common::StubStreams),
        extractor: std::sync::Arc::new(common::StubExtractor::default()),
        analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),

        handle: tokio::runtime::Handle::current(),
        library,
        media_segments: segments,
        plugins: Arc::new(EnabledStub(b"{}".to_vec())),
        users: std::sync::Arc::new(common::StubUsers),
        user_data: std::sync::Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: std::sync::Arc::new(common::StubTv),
        ..common::armed(tokio::runtime::Handle::current())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn query_items_maps_filters_in_and_the_projection_out() {
    let library = Arc::new(OneMovieLibrary {
        seen: Mutex::new(None),
    });
    let cx = collaborators(library.clone(), Arc::new(RecordingSegments::default()));

    // Run on a plain thread like the real plugin runtime (block_on inside).
    let rows = tokio::task::spawn_blocking(move || {
        query_items(
            &cx,
            far_deadline(),
            &ItemQuery {
                kinds: vec!["Movie".to_owned()],
                search_term: Some("bunny".to_owned()),
                limit: Some(9999), // above the cap → clamped
                ..base_item_query()
            },
        )
    })
    .await
    .unwrap()
    .expect("query succeeds")
    .items;

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01");
    assert_eq!(rows[0].name, "Big Buck Bunny");
    assert_eq!(rows[0].kind, "Movie");
    assert_eq!(rows[0].path.as_deref(), Some("/media/movies/bbb.mkv"));
    assert_eq!(rows[0].run_time_ticks, Some(5_000_000_000));
    assert_eq!(
        rows[0].provider_ids,
        [("Imdb", "tt1"), ("Tmdb", "12345")].map(|(name, id)| (name.to_owned(), id.to_owned()))
    );

    let seen = library
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("query recorded");
    assert_eq!(
        seen.include_item_types,
        vec![ferrofin_model::data::BaseItemKind::Movie]
    );
    assert_eq!(seen.search_term.as_deref(), Some("bunny"));
    assert_eq!(seen.limit, Some(i32::try_from(MAX_QUERY_ROWS).unwrap()));
}

#[tokio::test(flavor = "multi_thread")]
async fn query_items_rejects_unknown_kinds() {
    let cx = collaborators(
        Arc::new(OneMovieLibrary {
            seen: Mutex::new(None),
        }),
        Arc::new(RecordingSegments::default()),
    );
    let err = tokio::task::spawn_blocking(move || {
        query_items(
            &cx,
            far_deadline(),
            &ItemQuery {
                kinds: vec!["Blockbuster".to_owned()],
                ..base_item_query()
            },
        )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("unknown item kind"), "got: {err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_writes_at_most_10_000_segments_for_an_item() {
    let segments = Arc::new(RecordingSegments::default());
    let library = OneMovieLibrary {
        seen: Mutex::new(None),
    };
    let cx = collaborators(Arc::new(library), segments.clone());
    tokio::task::spawn_blocking(move || {
        let write = |count: usize| {
            let segment = MediaSegment {
                segment_type: "Intro".to_owned(),
                start_ticks: 0,
                end_ticks: 100,
            };
            let item = Uuid::from_u128(0xF00D).to_string();
            write_media_segments(&cx, "wasm:p", &item, &vec![segment; count])
        };
        assert!(write(10_000).is_ok());
        let refused = write(10_001).unwrap_err();
        assert_eq!(refused, "at most 10000 segments for an item");
    })
    .await
    .unwrap();
    // The refused list replaced nothing.
    assert_eq!(segments.deleted.lock().unwrap().len(), 1);
    assert_eq!(segments.created.lock().unwrap().len(), 10_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn write_media_segments_replaces_only_this_providers_rows() {
    let segments = Arc::new(RecordingSegments::default());
    let cx = collaborators(
        Arc::new(OneMovieLibrary {
            seen: Mutex::new(None),
        }),
        segments.clone(),
    );
    let item = Uuid::from_u128(0xF00D);

    tokio::task::spawn_blocking(move || {
        write_media_segments(
            &cx,
            "wasm:test-plugin",
            &item.to_string(),
            &[
                MediaSegment {
                    segment_type: "Intro".to_owned(),
                    start_ticks: 0,
                    end_ticks: 100,
                },
                MediaSegment {
                    segment_type: "Outro".to_owned(),
                    start_ticks: 500,
                    end_ticks: 900,
                },
            ],
        )
    })
    .await
    .unwrap()
    .expect("write succeeds");

    let deleted = segments.deleted.lock().unwrap();
    assert_eq!(
        deleted.as_slice(),
        &[(item, "wasm:test-plugin".to_owned())],
        "delete is scoped to the plugin's provider id"
    );
    let created = segments.created.lock().unwrap();
    assert_eq!(created.len(), 2);
    assert_eq!(created[0].0.type_, MediaSegmentType::Intro);
    assert_eq!(created[0].1, "wasm:test-plugin");
    assert_eq!(created[1].0.type_, MediaSegmentType::Outro);
}

#[tokio::test(flavor = "multi_thread")]
async fn write_media_segments_validates_types_and_ranges() {
    let cx = collaborators(
        Arc::new(OneMovieLibrary {
            seen: Mutex::new(None),
        }),
        Arc::new(RecordingSegments::default()),
    );
    let cx2 = collaborators(
        Arc::new(OneMovieLibrary {
            seen: Mutex::new(None),
        }),
        Arc::new(RecordingSegments::default()),
    );
    let item = Uuid::from_u128(0xF00D).to_string();
    let item2 = item.clone();

    let err = tokio::task::spawn_blocking(move || {
        write_media_segments(
            &cx,
            "wasm:p",
            &item,
            &[MediaSegment {
                segment_type: "Advertisement".to_owned(),
                start_ticks: 0,
                end_ticks: 1,
            }],
        )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("unknown segment-type"), "got: {err}");

    let err = tokio::task::spawn_blocking(move || {
        write_media_segments(
            &cx2,
            "wasm:p",
            &item2,
            &[MediaSegment {
                segment_type: "Intro".to_owned(),
                start_ticks: 100,
                end_ticks: 100, // empty range
            }],
        )
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("invalid segment range"), "got: {err}");
}

#[test]
fn http_fetch_denies_private_destinations_unless_allowlisted() {
    // Which addresses are private is `ferrofin_providers::destination`'s
    // (`is_private_address`, tested there); this is the host applying it.
    // A non-allowlisted plugin cannot reach the loopback listener; the
    // denial names the address class and the knob that grants access.
    let (url, _server) = one_shot_http("200 OK", b"nope");
    let err = http_fetch(
        &client(),
        "untrusted-plugin",
        1024,
        false,
        &ferrofin_wasm::capabilities::EgressPolicy::parse(&["*".to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url,
            headers: Vec::new(),
            body: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("private/loopback") && err.contains("FERROFIN_WASM_PRIVATE_HTTP_ALLOW"),
        "got: {err}"
    );
}

/// `GET url` for a plugin that declares only `declared` and whose admin
/// listed the private destinations `listed` for it.
fn listed_fetch(listed: &str, declared: &str, url: String) -> Result<Vec<u8>, String> {
    http_fetch(
        &client_reaching(listed),
        "some-plugin",
        1024,
        false,
        &ferrofin_wasm::capabilities::EgressPolicy::parse(&[declared.to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url,
            headers: Vec::new(),
            body: None,
        },
    )
    .map(|response| response.body)
}

/// A private destination the admin listed for a plugin is reached without the
/// plugin declaring it, by address and by name.
#[rstest::rstest]
#[case::address("127.0.0.1", "127.0.0.1")]
#[case::network("127.0.0.0/8", "127.0.0.1")]
#[case::name("localhost", "localhost")]
fn a_listed_private_destination_is_reached(#[case] listed: &str, #[case] host: &str) {
    let (url, _server) = one_shot_http("200 OK", b"in");
    let body = listed_fetch(listed, "", url.replace("127.0.0.1", host));
    assert_eq!(body.as_deref(), Ok(b"in".as_slice()));
}

/// Listing one destination opens no other: not another private address, by
/// literal or by name, and not a public host the plugin did not declare. The
/// last is refused before any lookup, though the network listed would hold
/// whatever address it has.
#[rstest::rstest]
#[case::another_address("192.168.1.20", "*", "127.0.0.1", "=127.0.0.1`")]
#[case::a_name_at_another_address("192.168.1.20", "*", "localhost", "private/loopback")]
#[case::an_address_spelled_as_ipv6("192.168.1.20", "*", "[::ffff:127.0.0.1]", "=127.0.0.1`")]
#[case::an_undeclared_host("nas.lan", "", "example.com", "declared egress")]
#[case::an_undeclared_public_address("0.0.0.0/0", "", "203.0.113.9", "declared egress")]
#[case::an_undeclared_name_in_a_listed_network("0.0.0.0/0", "", "localhost", "declared egress")]
fn a_listed_destination_opens_nothing_else(
    #[case] listed: &str,
    #[case] declared: &str,
    #[case] host: &str,
    #[case] refusal: &str,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let err = listed_fetch(listed, declared, format!("http://{host}:{port}/x")).unwrap_err();
    assert!(err.contains(refusal), "got: {err}");
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "no connection was opened"
    );
}

/// A HOSTNAME that resolves to a private address is refused by the vetted
/// client's resolver, before any connection: the address vetted is the
/// address that would be connected (the DNS-rebinding guard). The guest
/// sees the same message as for a private IP literal, and an unresolvable
/// name still says so.
#[test]
fn a_hostname_resolving_to_a_private_address_is_refused_before_connecting() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let err = http_fetch(
        &client(),
        "untrusted-plugin",
        1024,
        false,
        &ferrofin_wasm::capabilities::EgressPolicy::parse(&["localhost".to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url: format!("http://localhost:{port}/x"),
            headers: Vec::new(),
            body: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("destination `localhost` resolves to the private/loopback address")
            && err.contains("`untrusted-plugin`")
            && err.contains("FERROFIN_WASM_PRIVATE_HTTP_ALLOW"),
        "got: {err}"
    );
    assert!(
        matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "no connection was opened"
    );

    let err = http_fetch(
        &client(),
        "untrusted-plugin",
        1024,
        false,
        &ferrofin_wasm::capabilities::EgressPolicy::parse(&["*".to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url: "http://nothing-here.invalid/x".to_owned(),
            headers: Vec::new(),
            body: None,
        },
    )
    .unwrap_err();
    assert!(
        err.starts_with("could not resolve `nothing-here.invalid`"),
        "got: {err}"
    );
}

#[test]
fn state_kv_round_trips_caps_and_deletes() {
    use ferrofin_wasm::capabilities::{get_state, set_state};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.state.json");

    // Unset key → None; no path → clean error.
    assert_eq!(get_state(Some(&path), "missing"), None);
    assert!(
        set_state(None, "k", Some(b"v".to_vec()))
            .unwrap_err()
            .contains("not available")
    );

    // Round trip + overwrite + delete.
    set_state(Some(&path), "cursor", Some(b"42".to_vec())).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"42".to_vec()));
    set_state(Some(&path), "cursor", Some(b"43".to_vec())).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"43".to_vec()));
    set_state(Some(&path), "cursor", None).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), None);

    // Caps: oversized key / value / total are refused, state intact.
    let big_key = "k".repeat(257);
    assert!(
        set_state(Some(&path), &big_key, Some(b"v".to_vec()))
            .unwrap_err()
            .contains("key")
    );
    assert!(
        set_state(Some(&path), "big", Some(vec![0u8; 1024 * 1024 + 1]))
            .unwrap_err()
            .contains("value")
    );
    for i in 0..7 {
        set_state(
            Some(&path),
            &format!("blob{i}"),
            Some(vec![0u8; 1024 * 1024]),
        )
        .unwrap();
    }
    // The 8th megabyte (plus key bytes) crosses the 8 MiB total cap.
    assert!(
        set_state(Some(&path), "blob7", Some(vec![0u8; 1024 * 1024]))
            .unwrap_err()
            .contains("total")
    );
    // A corrupt file reads as empty rather than erroring.
    std::fs::write(&path, b"not json").unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), None);
}

/// Sets the state file's modified time, as a rewrite inside one coarse
/// timestamp tick would leave it.
fn set_modified(path: &std::path::Path, modified: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

/// Rewrites the state file in place (same inode) with `from` replaced by
/// `to`, and puts its modified time back: a change its stamp cannot show.
fn swap_unseen(path: &std::path::Path, from: &str, to: &str) {
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.contains(from), "{from} is not in {text}");
    std::fs::write(path, text.replace(from, to)).unwrap();
    set_modified(path, modified);
}

/// A `get-state` keeps the parsed map while the file's stamp is unchanged,
/// instead of reading and parsing the whole file again per call: with the
/// contents swapped behind the same length, modified time and inode, the
/// value last read or written is what comes back, for a map read from the
/// file (as after a restart) and for one a write just made.
#[test]
fn get_state_keeps_the_parsed_map_while_the_file_is_unchanged() {
    use ferrofin_wasm::capabilities::{get_state, set_state};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.state.json");
    set_state(Some(&path), "cursor", Some(b"1".to_vec())).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"1".to_vec()));
    swap_unseen(&path, "31", "32");
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"1".to_vec()));

    set_state(Some(&path), "cursor", Some(b"3".to_vec())).unwrap();
    swap_unseen(&path, "33", "34");
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"3".to_vec()));

    // Read from the file, not written here: kept all the same.
    std::fs::write(&path, br#"{"cursor":"3535"}"#).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"55".to_vec()));
    swap_unseen(&path, "3535", "3636");
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"55".to_vec()));
}

/// Every change made elsewhere to the state file reaches `get-state`: a
/// rewrite (a backup restore), a file renamed over it (another server's
/// `set-state` during a rolling update), and its removal (an uninstall).
#[test]
fn get_state_sees_every_change_to_the_file() {
    use ferrofin_wasm::capabilities::{get_state, set_state};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.state.json");
    set_state(Some(&path), "cursor", Some(b"1".to_vec())).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"1".to_vec()));
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();

    // Rewritten elsewhere: a new length, then the same length at a new time.
    std::fs::write(&path, br#"{"cursor":"3333"}"#).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"33".to_vec()));
    std::fs::write(&path, br#"{"cursor":"3434"}"#).unwrap();
    set_modified(&path, modified + std::time::Duration::from_secs(1));
    assert_eq!(get_state(Some(&path), "cursor"), Some(b"44".to_vec()));

    // Renamed over it elsewhere: same length, same modified time, new file.
    #[cfg(unix)]
    {
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let other = dir.path().join("other.state.json");
        std::fs::write(&other, br#"{"cursor":"3535"}"#).unwrap();
        set_modified(&other, modified);
        std::fs::rename(&other, &path).unwrap();
        assert_eq!(get_state(Some(&path), "cursor"), Some(b"55".to_vec()));
    }

    // Removed: unset, and the next write starts from an empty map.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), None);
    set_state(Some(&path), "other", Some(b"x".to_vec())).unwrap();
    assert_eq!(get_state(Some(&path), "cursor"), None);
    assert_eq!(get_state(Some(&path), "other"), Some(b"x".to_vec()));
}

/// A `set-state` builds on what the file holds, not on the map `get-state`
/// kept behind an unchanged stamp: a change the stamp cannot show is
/// written back, not undone, and a file corrupted behind an unchanged stamp
/// is still refused.
#[test]
fn set_state_sees_a_change_the_stamp_cannot_show() {
    use ferrofin_wasm::capabilities::{get_state, set_state};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.state.json");
    set_state(Some(&path), "a", Some(b"1".to_vec())).unwrap();
    swap_unseen(&path, "31", "32");
    assert_eq!(get_state(Some(&path), "a"), Some(b"1".to_vec()));
    set_state(Some(&path), "b", Some(b"x".to_vec())).unwrap();
    assert_eq!(get_state(Some(&path), "a"), Some(b"2".to_vec()));

    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let garbage = vec![b'!'; std::fs::read(&path).unwrap().len()];
    std::fs::write(&path, &garbage).unwrap();
    set_modified(&path, modified);
    assert_eq!(get_state(Some(&path), "a"), Some(b"2".to_vec()));
    let err = set_state(Some(&path), "c", Some(b"y".to_vec())).unwrap_err();
    assert!(err.contains("corrupt"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), garbage);
}

// The artwork download runs the plugin's declared-egress gate host-side: an
// undeclared host and a declared but private one are never connected to. A 403,
// a 404 or an empty body is no image, a redirect is refused, and any other
// error status is a failure.
#[test]
fn download_image_tells_no_image_from_no_answer() {
    use ferrofin_wasm::capabilities::{EgressPolicy, FetchError, download_image};
    const CAP: usize = 16;
    let download = |private: bool, egress: &[&str], url: &str| {
        let hosts: Vec<String> = egress.iter().map(|host| (*host).to_owned()).collect();
        download_image(
            &client(),
            "p",
            private,
            &EgressPolicy::parse(&hosts),
            CAP,
            std::time::Duration::from_secs(30),
            url,
        )
    };

    // Refused before any connection: nothing listens there.
    let closed = "http://127.0.0.1:9/x";
    for (egress, setting) in [
        ("cdn.example.com", "declared egress allowlist"),
        ("127.0.0.1", "FERROFIN_WASM_PRIVATE_HTTP_ALLOW"),
    ] {
        let refused = download(false, &[egress], closed).unwrap_err();
        assert!(
            matches!(&refused, FetchError::Refused(why) if why.contains(setting)),
            "{refused:?}"
        );
    }
    // Reachable, but there is no answer. The log gets no address: it may hold
    // a key.
    let failed = download(true, &[], "http://127.0.0.1:9/x?key=secret").unwrap_err();
    assert!(
        matches!(&failed, FetchError::Failed(why)
            if why.contains("request failed") && !why.contains("secret")),
        "{failed:?}"
    );

    for (status, body, expected) in [
        (
            "200 OK",
            b"IMAGEBYTES".as_slice(),
            Ok(Some(b"IMAGEBYTES".to_vec())),
        ),
        ("200 OK", b"", Ok(None)),
        ("200 OK", b"more than 16 bytes", Err("16 bytes")),
        ("404 Not Found", b"nope", Ok(None)),
        ("403 Forbidden", b"nope", Ok(None)),
        ("302 Found", b"elsewhere", Err("HTTP 302")),
        ("401 Unauthorized", b"no key", Err("HTTP 401")),
        ("429 Too Many Requests", b"later", Err("HTTP 429")),
        ("503 Service Unavailable", b"later", Err("HTTP 503")),
    ] {
        let (url, server) = one_shot_http(status, body);
        match (download(true, &[], &url), expected) {
            (Ok(answer), Ok(expected)) => assert_eq!(answer, expected, "{status}"),
            (Err(FetchError::TooLarge(cap)), Err(_)) => {
                assert_eq!((status, cap), ("200 OK", CAP));
            }
            (Err(FetchError::Refused(why)), Err(text @ "HTTP 302"))
            | (Err(FetchError::Failed(why)), Err(text)) => {
                assert!(why.contains(text), "{why}");
            }
            (answer, _) => panic!("{status}: {answer:?}"),
        }
        let request = server.join().unwrap();
        assert!(request.starts_with(b"GET "), "artwork fetch must be a GET");
    }
}

#[test]
fn egress_policy_matching_rules() {
    use ferrofin_wasm::capabilities::EgressPolicy;
    let p = EgressPolicy::parse(&[
        "API.TheMovieDB.org".to_owned(),
        "*.fanart.tv".to_owned(),
        "203.0.113.7".to_owned(),
        "  ".to_owned(),
    ]);
    assert!(p.allows("api.themoviedb.org"), "exact, case-insensitive");
    assert!(p.allows("ASSETS.FANART.TV"), "subdomain wildcard");
    assert!(p.allows("203.0.113.7"), "declared IP literal");
    assert!(!p.allows("fanart.tv"), "wildcard does not match the apex");
    assert!(!p.allows("evil.com"));
    assert!(
        !p.allows("api.themoviedb.org.evil.com"),
        "no suffix confusion"
    );
    assert!(
        !EgressPolicy::default().allows("example.com"),
        "deny by default"
    );
    assert!(EgressPolicy::parse(&["*".to_owned()]).allows("anything.example"));
}

#[test]
fn undeclared_destination_is_refused_before_dns() {
    use ferrofin_wasm::capabilities::EgressPolicy;
    // `.invalid` never resolves — if the deny happened after DNS this would
    // be a resolution error, not the allowlist message.
    let err = http_fetch(
        &client(),
        "test-plugin",
        1024,
        false,
        &EgressPolicy::parse(&["api.example.com".to_owned()]),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url: "https://undeclared.invalid/x".to_owned(),
            headers: Vec::new(),
            body: None,
        },
    )
    .unwrap_err();
    assert!(
        err.contains("declared egress allowlist"),
        "denied pre-DNS by the allowlist, got: {err}"
    );

    // The admin's private grant supersedes the declared list (it is the
    // larger explicit trust): loopback fetch works with an EMPTY policy.
    let (url, _server) = one_shot_http("200 OK", b"ok");
    let response = http_fetch(
        &client(),
        "trusted-plugin",
        1024,
        true,
        &EgressPolicy::default(),
        std::time::Duration::from_secs(5),
        &HttpRequest {
            method: "GET".to_owned(),
            url,
            headers: Vec::new(),
            body: None,
        },
    )
    .expect("private-granted plugin exempt from the declared list");
    assert_eq!(response.status, 200);
}

fn recorded_query_rig() -> (Collaborators, std::sync::Arc<common::OneMovieLibrary>) {
    let library = std::sync::Arc::new(common::OneMovieLibrary {
        seen: std::sync::Mutex::new(None),
    });
    (
        Collaborators {
            lyrics: std::sync::Arc::new(common::StubLyrics::default()),
            subtitles: std::sync::Arc::new(common::StubSubtitles::default()),
            collections: std::sync::Arc::new(common::StubCollections::default()),

            media_streams: std::sync::Arc::new(common::StubStreams),
            extractor: std::sync::Arc::new(common::StubExtractor::default()),
            analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),

            users: std::sync::Arc::new(common::StubUsers),
            user_data: std::sync::Arc::new(common::StubUserData),
            dto: std::sync::Arc::new(common::StubDto::default()),
            tv: std::sync::Arc::new(common::StubTv),
            handle: tokio::runtime::Handle::current(),
            library: library.clone(),
            media_segments: std::sync::Arc::new(common::RecordingSegments::default()),
            plugins: std::sync::Arc::new(common::EnabledStub(b"{}".to_vec())),
            ..common::armed(tokio::runtime::Handle::current())
        },
        library,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn user_scoped_query_applies_user_and_enriches_summaries() {
    let (cx, library) = recorded_query_rig();
    let user = uuid::Uuid::from_u128(0x1234);
    let mut query = base_item_query();
    query.scope = ItemScope::User(user.to_string());
    query.is_played = Some(true);
    query.is_favorite = Some(false);
    query.sort_by = Some("DatePlayed".to_owned());
    query.sort_descending = true;
    let items = tokio::task::spawn_blocking(move || {
        ferrofin_wasm::capabilities::query_items(&cx, far_deadline(), &query)
    })
    .await
    .unwrap()
    .expect("user-scoped query")
    .items;

    // Per-user enrichment came from the batch read.
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].played, Some(true));
    assert_eq!(items[0].is_favorite, Some(true));
    assert_eq!(items[0].playback_position_ticks, Some(1230));
    // The internal query carried the user (parental limits) + filters + sort.
    let seen = library
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("query recorded");
    assert!(seen.user.is_some(), "user entity set on the internal query");
    assert_eq!(seen.is_played, Some(true));
    assert_eq!(seen.is_favorite, Some(false));
    assert_eq!(seen.order_by.len(), 1);

    // An unknown sort key is a clean guest error.
    let (cx, _) = recorded_query_rig();
    let mut bad = base_item_query();
    bad.sort_by = Some("Bogus".to_owned());
    let err = tokio::task::spawn_blocking(move || {
        ferrofin_wasm::capabilities::query_items(&cx, far_deadline(), &bad)
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("sort-by"), "{err}");
}

/// A server with the libraries `Shown` and `Hidden`, each holding movies, and
/// a user who may open only the first and nothing rated R. `Restricted` is an
/// R-rated movie in `Shown`; the box set `Mixed` holds the hidden movies, then
/// the shown ones, and `Secret` only a hidden one; the playlist `Own` is the
/// user's and `Private` another user's; `Both`, the user's too, holds the twins
/// and what comes between them by name. The twins are two versions of one title,
/// which a user's query that reaches both lists once, as the hidden one. Every
/// movie and `Secret` have the studio `Acme`, the tag `heist`, the genre `Crime`
/// and the TMDB id 949, and `Kristen Wiig` in them.
struct TwoLibraries {
    cx: Arc<std::sync::OnceLock<Collaborators>>,
    user: String,
    ids: ItemIds,
}

impl TwoLibraries {
    #[allow(clippy::too_many_lines)] // the whole server, in one place
    async fn new() -> Self {
        use ferrofin_db::entities::base_items::BaseItemEntity;
        use ferrofin_db::store::guid_to_db;
        use ferrofin_model::data::BaseItemKind;
        use ferrofin_traits::library::UserManager;
        use ferrofin_traits::persistence::{
            ItemPersistenceService, LinkedChildrenService, PeopleRepository,
        };

        let db = ferrofin_db::test_support::test_db().await;
        let names = [
            "root",
            "Media Folders",
            "Shown",
            "Hidden",
            "A hidden movie",
            "B hidden movie",
            "Restricted",
            "Visible",
            "Hidden twin",
            "Shown twin",
            "Mixed",
            "Secret",
            "Own",
            "Private",
            "Both",
            "Open",
        ];
        let ids: std::collections::HashMap<&str, Uuid> = names
            .into_iter()
            .map(|name| (name, Uuid::new_v4()))
            .collect();
        let users = Arc::new(ferrofin_core::FerrofinUserManager::new(db.clone()));
        let mut user = users.create_user("viewer").await.unwrap();
        user.max_parental_rating_score = Some(10);
        users.update_user(&user).await.unwrap();
        ferrofin_core::user_entity_ext::set_preference(
            &db,
            &user.id,
            ferrofin_db::enums::PreferenceKind::BlockedMediaFolders,
            &[guid_to_db(ids["Hidden"])],
        )
        .await
        .unwrap();

        let row = |name: &str, kind, parent: Option<&str>| BaseItemEntity {
            id: guid_to_db(ids[name]),
            type_: ferrofin_core::item_type_lookup::stored_type_name(kind)
                .unwrap()
                .to_owned(),
            name: Some(name.to_owned()),
            sort_name: Some(name.to_lowercase()),
            is_folder: kind != BaseItemKind::Movie,
            parent_id: parent.map(|parent| guid_to_db(ids[parent])),
            ..Default::default()
        };
        let movie = |name: &str, library: &str| BaseItemEntity {
            top_parent_id: Some(guid_to_db(ids[library])),
            path: Some(format!("/media/{library}/{name}.mkv")),
            official_rating: Some(if name == "Restricted" { "R" } else { "G" }.to_owned()),
            inherited_parental_rating_value: Some(if name == "Restricted" { 17 } else { 0 }),
            ..row(name, BaseItemKind::Movie, Some(library))
        };
        let playlist = |name: &str, owner: &str| BaseItemEntity {
            path: Some(format!("/data/playlists/{name}")),
            data: Some(format!(r#"{{"OwnerUserId":"{owner}"}}"#)),
            ..row(name, BaseItemKind::Playlist, Some("Media Folders"))
        };
        let rows = vec![
            row("root", BaseItemKind::AggregateFolder, None),
            row("Media Folders", BaseItemKind::UserRootFolder, None),
            row(
                "Shown",
                BaseItemKind::CollectionFolder,
                Some("Media Folders"),
            ),
            row(
                "Hidden",
                BaseItemKind::CollectionFolder,
                Some("Media Folders"),
            ),
            movie("A hidden movie", "Hidden"),
            movie("B hidden movie", "Hidden"),
            movie("Restricted", "Shown"),
            movie("Visible", "Shown"),
            movie("Hidden twin", "Hidden"),
            movie("Shown twin", "Shown"),
            row("Mixed", BaseItemKind::BoxSet, Some("Media Folders")),
            row("Secret", BaseItemKind::BoxSet, Some("Media Folders")),
            playlist("Own", &user.id),
            playlist("Private", &Uuid::new_v4().to_string()),
            playlist("Both", &user.id),
            BaseItemEntity {
                data: Some(r#"{"OwnerUserId":null,"OpenAccess":true}"#.to_owned()),
                ..playlist("Open", "")
            },
        ];
        let roots = ferrofin_core::RootFolderIds {
            user_root: ids["Media Folders"],
            aggregate: ids["root"],
        };
        let library = common::persisted_library(&db, &rows, Some(roots)).await;
        let items = ferrofin_core::FerrofinItemPersistenceService::new(db.clone());
        items
            .set_primary_version_id(ids["Shown twin"], Some(ids["Hidden twin"]))
            .await
            .unwrap();
        for name in &names[4..10] {
            let library = if name.contains(['h', 'H']) && *name != "Shown twin" {
                "Hidden"
            } else {
                "Shown"
            };
            let above = [ids[library], ids["root"]];
            items.set_ancestors(ids[*name], &above).await.unwrap();
        }
        let person = ferrofin_db::entities::base_items::PeopleEntity {
            name: "Kristen Wiig".to_owned(),
            person_type: Some("Actor".to_owned()),
            ..Default::default()
        };
        let people = ferrofin_core::FerrofinPeopleRepository::new(db.clone());
        for id in names[4..10].iter().chain(&["Secret"]).map(|name| ids[name]) {
            use ferrofin_db::enums::ItemValueType::{Genre, Studios, Tags};
            let values = [(Studios, "Acme"), (Tags, "heist"), (Genre, "Crime")];
            let values = values.map(|(kind, value)| (i32::from(kind), value.to_owned()));
            items.save_item_values(id, &values).await.unwrap();
            let tmdb = [("Tmdb".to_owned(), "949".to_owned())];
            items.replace_provider_ids(id, &tmdb).await.unwrap();
            let people = people.update_people(id, std::slice::from_ref(&person));
            people.await.unwrap();
        }
        let links = ferrofin_core::FerrofinLinkedChildrenService::new(db.clone());
        for (container, member) in [
            ("Mixed", "A hidden movie"),
            ("Mixed", "B hidden movie"),
            ("Mixed", "Restricted"),
            ("Mixed", "Visible"),
            ("Secret", "A hidden movie"),
            ("Own", "A hidden movie"),
            ("Own", "Visible"),
            ("Private", "Visible"),
            ("Both", "Hidden twin"),
            ("Both", "Shown twin"),
            ("Both", "Mixed"),
            ("Both", "Visible"),
            ("Open", "Visible"),
            ("Open", "A hidden movie"),
            ("Open", "Shown twin"),
        ] {
            links
                .upsert_linked_child(ids[container], ids[member], 0)
                .await
                .unwrap();
        }
        // A playlist may hold an item twice.
        ferrofin_db::sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, 3, ?2, 0)"#,
        )
        .bind(guid_to_db(ids["Open"]))
        .bind(guid_to_db(ids["Visible"]))
        .execute(db.writer())
        .await
        .unwrap();

        let mut cx = collaborators(library, Arc::new(RecordingSegments::default()));
        cx.users = users;
        let config = common::server_configuration().await;
        cx.user_data = Arc::new(ferrofin_core::FerrofinUserDataManager::new(
            db.clone(),
            config,
        ));
        cx.linked_children = Arc::new(links);
        let items = ferrofin_core::FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ferrofin_core::ItemTypeLookup::new()),
        );
        cx.similar_items = Arc::new(ferrofin_core::FerrofinSimilarItemsManager::new(
            db,
            Arc::new(items.with_root_ids(roots)),
        ));
        Self {
            cx: Arc::new(std::sync::OnceLock::from(cx)),
            user: user.id,
            ids: ids
                .into_iter()
                .map(|(name, id)| (name, id.to_string()))
                .collect(),
        }
    }

    /// The names `query` answers, in order.
    async fn names(&self, query: ItemQuery) -> Result<Vec<String>, String> {
        Ok(self.page(query).await?.0)
    }

    /// The names on the page `query` asks for, and its total.
    async fn page(&self, query: ItemQuery) -> Result<(Vec<String>, Option<u32>), String> {
        let cx = Arc::clone(&self.cx);
        tokio::task::spawn_blocking(move || query_items(cx.get().unwrap(), far_deadline(), &query))
            .await
            .unwrap()
            .map(|page| {
                let names = page.items.into_iter().map(|item| item.name);
                (names.collect(), page.total)
            })
    }

    /// `ids` and `parent-id` by name, sorted by name.
    fn query(&self, ids: &[&str], parent: Option<&str>) -> ItemQuery {
        ItemQuery {
            ids: ids.iter().map(|name| self.ids[name].clone()).collect(),
            parent_id: parent.map(|name| self.ids[name].clone()),
            sort_by: Some("SortName".to_owned()),
            ..base_item_query()
        }
    }

    /// What `calls` answers in a guest call acting for `caller`, by the host
    /// functions a guest reaches. The plugin owns the collection `Mixed`.
    async fn acting_for<T: Send + 'static>(
        &self,
        caller: Caller,
        calls: impl FnOnce(&mut HostState, &ItemIds, &str) -> T + Send + 'static,
    ) -> T {
        let (cx, ids, user) = (Arc::clone(&self.cx), self.ids.clone(), self.user.clone());
        // Off the runtime, as on a plugin's thread: the calls block on it.
        tokio::task::spawn_blocking(move || {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join("p.state.json");
            let owned = serde_json::to_vec(&[&ids["Mixed"], &ids["Secret"]]).unwrap();
            set_state(Some(&state), "host:collections", Some(owned)).unwrap();
            let mut host = common::host_state(cx);
            host.state_path = Some(state);
            host.caller = caller;
            calls(&mut host, &ids, &user)
        })
        .await
        .unwrap()
    }

    /// The caller of a web request by the user.
    fn as_user(&self) -> Caller {
        Caller::User(self.user.parse().unwrap())
    }

    /// Changes the user's policy.
    async fn set_policy(&self, change: impl FnOnce(&mut UserPolicy)) {
        let users = &self.cx.get().unwrap().users;
        let id = self.user.parse().unwrap();
        let user = users.get_user_by_id(id).await.unwrap().unwrap();
        let dto = users.get_user_dto(&user, None).await.unwrap();
        let mut policy = dto.policy.unwrap();
        change(&mut policy);
        users.update_policy(id, &policy).await.unwrap();
    }

    /// Lets the user manage lyrics, subtitles and collections.
    async fn allow_shared_writes(&self) {
        self.set_policy(|policy| {
            policy.enable_lyric_management = true;
            policy.enable_subtitle_management = true;
            policy.enable_collection_management = true;
        })
        .await;
    }
}

/// The ids of a [`TwoLibraries`]' items, by name.
type ItemIds = std::collections::HashMap<&'static str, String>;

/// One host function, called on an item (the last argument) for a user.
type HostCall = fn(&mut HostState, &ItemIds, &str, String) -> Result<(), String>;

/// Every host function that names an item, and what a user needs for it over
/// the HTTP API beyond a sign-in.
const ITEM_CALLS: [(&str, Needs, HostCall); 19] = [
    ("item-details", Needs::Nothing, |host, _, _, item| {
        host.item_details(vec![item]).map(drop)
    }),
    ("media-info", Needs::Nothing, |host, _, _, item| {
        host.media_info(item).map(drop)
    }),
    ("item-segments", Needs::Nothing, |host, _, _, item| {
        host.item_segments(item).map(drop)
    }),
    ("item-lyrics", Needs::Nothing, |host, _, _, item| {
        host.item_lyrics(item).map(drop)
    }),
    ("item-containers", Needs::Nothing, |host, _, _, item| {
        host.item_containers(item, ItemScope::Server, 0, 5)
            .map(drop)
    }),
    ("container-items", Needs::Nothing, |host, _, _, item| {
        host.container_items(item, ItemScope::Server, 0, 5)
            .map(drop)
    }),
    ("similar-items", Needs::Nothing, |host, _, _, item| {
        host.similar_items(item, ItemScope::Server, 5).map(drop)
    }),
    (
        "item-image",
        Needs::Nothing,
        |host, _, _, item| match host.item_image(item, "Primary".to_owned(), 0, 300) {
            Err(refusal) if refusal.contains("has no stored image") => Ok(()),
            answer => answer.map(drop),
        },
    ),
    ("extract-audio", Needs::Nothing, |host, _, _, item_id| {
        host.extract_audio(types::AudioWindow {
            item_id,
            start_ticks: 0,
            duration_ticks: 10_000_000,
            spec: types::AudioSpec {
                sample_rate: 8_000,
                channels: 1,
            },
        })
        .map(drop)
    }),
    ("extract-frames", Needs::Nothing, |host, _, _, item_id| {
        host.extract_frames(types::FrameRequest {
            item_id,
            timestamps_ticks: vec![0],
            max_dimension: 64,
            format: types::FrameFormat::Jpeg,
        })
        .map(drop)
    }),
    (
        "extract-subtitle-track",
        Needs::Nothing,
        |host, _, _, item| host.extract_subtitle_track(item, 0).map(drop),
    ),
    ("set-user-data", Needs::Nothing, |host, _, user, item| {
        let update = common::watched();
        host.set_user_data(user.to_owned(), item, update)
    }),
    ("write-lyrics", Needs::Permission, |host, _, _, item| {
        host.write_lyrics(item, "lrc".to_owned(), b"[00:01.00] hi".to_vec())
    }),
    ("write-subtitles", Needs::Permission, |host, _, _, item| {
        host.write_subtitles(item, "eng".to_owned(), "srt".to_owned(), b"1".to_vec())
    }),
    (
        "create-collection",
        Needs::Permission,
        |host, _, _, item| {
            host.create_collection("Best".to_owned(), vec![item])
                .map(drop)
        },
    ),
    (
        "update-collection, adding",
        Needs::Permission,
        |host, ids, _, item| host.update_collection(ids["Mixed"].clone(), vec![item], vec![]),
    ),
    (
        "update-collection, removing",
        Needs::Permission,
        |host, ids, _, item| host.update_collection(ids["Mixed"].clone(), vec![], vec![item]),
    ),
    (
        "update-collection, of a collection",
        Needs::Permission,
        |host, _, _, item| match host.update_collection(item, vec![], vec![]) {
            Err(refusal) if refusal.contains("not owned") => Ok(()),
            answer => answer,
        },
    ),
    (
        "write-media-segments",
        Needs::Administrator,
        |host, _, _, item| host.write_media_segments(item, vec![]),
    ),
];

/// What a user needs for a host function's work over the HTTP API.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Needs {
    Nothing,
    Permission,
    Administrator,
}

/// The host functions that name no item but reach the library or its users.
const LIBRARY_READS: [(&str, HostCall); 6] = [
    ("query-items", |host, _, _, item| {
        let query = ItemQuery {
            ids: vec![item],
            ..base_item_query()
        };
        host.query_items(query).map(drop)
    }),
    ("next-up", |host, _, user, _| {
        host.next_up(user.to_owned(), 5).map(drop)
    }),
    ("libraries", |host, _, _, _| {
        host.libraries(ItemScope::Server).map(drop)
    }),
    ("users", |host, _, _, _| host.users().map(drop)),
    ("now-playing", |host, _, _, _| host.now_playing().map(drop)),
    ("send-message", |host, _, user, _| {
        let to = MessageTarget::User(user.to_owned());
        host.send_message(to, String::new(), "hi".to_owned(), 5)
            .map(drop)
    }),
];

/// The access group a function of the tables above needs.
fn group_for(function: &str) -> Group {
    match function.split(',').next().unwrap() {
        "query-items" | "next-up" | "item-details" | "media-info" | "item-segments"
        | "item-lyrics" | "item-containers" | "container-items" | "similar-items" | "libraries" => {
            Group::LibraryBackground
        }
        "users" => Group::Users,
        "now-playing" => Group::NowPlaying,
        "set-user-data" => Group::WatchStateWrite,
        "send-message" => Group::Messages,
        "create-collection" | "update-collection" => Group::OwnLists,
        _ => Group::MediaContent,
    }
}

/// A call outside what the plugin declared is refused with the name of the
/// group it lacks, whoever it acts for, and needs no other group. Reading the
/// library for the person asking needs none.
#[rstest::rstest]
#[case::background(|_: &TwoLibraries| Caller::Background)]
#[case::administrator(|_: &TwoLibraries| Caller::Administrator(None))]
#[case::user(TwoLibraries::as_user)]
#[tokio::test(flavor = "multi_thread")]
async fn a_call_needs_its_declared_group_and_no_other(#[case] of: fn(&TwoLibraries) -> Caller) {
    let server = TwoLibraries::new().await;
    let caller = of(&server);
    let wrong = server
        .acting_for(caller, move |host, ids, user| {
            let calls = ITEM_CALLS.map(|(name, _, call)| (name, call));
            let mut wrong = Vec::new();
            for (name, call) in calls.into_iter().chain(LIBRARY_READS) {
                let group = group_for(name);
                let function = name.split(',').next().unwrap();
                let refusal = format!(
                    "{function} needs the access group `{}`, which this plugin does not declare",
                    group.name()
                );
                let free = group == Group::LibraryBackground && caller != Caller::Background;
                let without = if free { Ok(()) } else { Err(refusal) };
                let others = Group::ALL.into_iter().filter(|other| *other != group);
                let checks = [(others.collect(), without), ([group].into(), Ok(()))];
                // A user also needs permissions, which have their own test.
                let checks_made = if matches!(caller, Caller::User(_)) {
                    1
                } else {
                    2
                };
                for (declared, want) in checks.into_iter().take(checks_made) {
                    host.groups = declared;
                    let got = call(host, ids, user, ids["Visible"].clone());
                    if got != want {
                        wrong.push(format!("{name} with {:?}: {got:?}", host.groups));
                    }
                }
            }
            wrong
        })
        .await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// While a plugin answers a user's request, an item the user may not open
/// answers as one that does not exist, in every host function that names one.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_request_opens_only_what_the_user_may() {
    let server = TwoLibraries::new().await;
    server.allow_shared_writes().await;
    let answers = server
        .acting_for(server.as_user(), |host, ids, user| {
            let missing = Uuid::from_u128(0xdead).to_string();
            let mut answers = Vec::new();
            for (name, needs, call) in ITEM_CALLS {
                if needs == Needs::Administrator {
                    continue;
                }
                for (item, id) in [
                    ("Visible", &ids["Visible"]),
                    ("A hidden movie", &ids["A hidden movie"]),
                    ("Restricted", &ids["Restricted"]),
                    ("Secret", &ids["Secret"]),
                    ("missing", &missing),
                ] {
                    let want = match item {
                        "Visible" => Ok(()),
                        // The plugin's own, which is there: only not for them.
                        "Secret" => Err(format!("no such library item {id}")),
                        _ if name.ends_with("of a collection") => Err("gone".to_owned()),
                        _ => Err(format!("no such library item {id}")),
                    };
                    let got = call(host, ids, user, id.clone()).map_err(|refusal| {
                        let gone = refusal.starts_with("gone: ").then(|| "gone".to_owned());
                        gone.unwrap_or(refusal)
                    });
                    if got != want {
                        answers.push(format!("{name} on {item}: {got:?}"));
                    }
                }
            }
            answers
        })
        .await;
    assert!(answers.is_empty(), "{answers:#?}");
}

/// A watch state is written only for an item its user may open, whoever the
/// plugin acts for, and keeps what the write does not name.
#[tokio::test(flavor = "multi_thread")]
async fn a_watch_state_is_written_for_what_its_user_may_open() {
    let server = TwoLibraries::new().await;
    let viewer: Uuid = server.user.parse().unwrap();
    let item: Uuid = server.ids["Visible"].parse().unwrap();
    let stored = async || {
        let user_data = &server.cx.get().unwrap().user_data;
        let stored = user_data.get_user_data_dto(item, viewer).await.unwrap();
        let stored = stored.unwrap();
        let date = stored.last_played_date.map(|date| date.to_rfc3339());
        (stored.played, stored.play_count, date, stored.likes)
    };
    for caller in [
        server.as_user(),
        Caller::Administrator(None),
        Caller::Background,
    ] {
        server
            .acting_for(caller, move |host, ids, user| {
                let mut write = |item: &str, change: fn(&mut types::UserDataUpdate)| {
                    let mut update = common::watched();
                    change(&mut update);
                    host.set_user_data(user.to_owned(), ids[item].clone(), update)
                };
                for hidden in ["A hidden movie", "Restricted", "Secret"] {
                    let refusal = format!("no such library item {}", ids[hidden]);
                    assert_eq!(write(hidden, |_| {}), Err(refusal), "{caller:?}");
                }
                let set = |update: &mut types::UserDataUpdate| {
                    update.last_played_date = Some("2025-03-01T20:15:00+02:00".to_owned());
                    update.play_count = Some(3);
                    update.likes = Some(types::LikeChange::Like);
                };
                assert_eq!(write("Visible", set), Ok(()));
                for (bad, refusal) in [
                    ("2999-01-01T00:00:00Z", "last-played-date is in the future"),
                    ("yesterday", "last-played-date is not an ISO-8601 date"),
                    ("0000-01-01", "last-played-date is not an ISO-8601 date"),
                ] {
                    let mut update = common::watched();
                    update.last_played_date = Some(bad.to_owned());
                    let item = ids["Visible"].clone();
                    let answer = host.set_user_data(user.to_owned(), item, update);
                    assert_eq!(answer, Err(refusal.to_owned()));
                }
                let mut update = common::watched();
                update.play_count = Some(u32::MAX);
                let item = ids["Visible"].clone();
                let answer = host.set_user_data(user.to_owned(), item, update);
                assert_eq!(answer, Err("play-count is too large".to_owned()));
                assert_eq!(host.user_data_writes, 1);
            })
            .await;
        let date = Some("2025-03-01T18:15:00+00:00".to_owned());
        assert_eq!(stored().await, (true, 3, date.clone(), Some(true)));

        for (likes, then) in [
            (Some(types::LikeChange::Dislike), Some(false)),
            (None, Some(false)),
            (Some(types::LikeChange::Clear), None),
        ] {
            server
                .acting_for(caller, move |host, ids, user| {
                    let update = types::UserDataUpdate {
                        played: Some(false),
                        likes,
                        ..common::watched()
                    };
                    host.set_user_data(user.to_owned(), ids["Visible"].clone(), update)
                })
                .await
                .unwrap();
            assert_eq!(stored().await, (false, 3, date.clone(), then));
        }
    }
}

/// `item-details` answers one entry per id, in the order asked, and nothing for
/// no ids. One bad id, or one too many, fails the call.
#[tokio::test(flavor = "multi_thread")]
async fn item_details_answers_the_ids_asked_in_their_order() {
    let server = TwoLibraries::new().await;
    server
        .acting_for(Caller::Background, |host, ids, _| {
            let mut ask = |ids: Vec<String>| {
                host.item_details(ids)
                    .map(|items| items.into_iter().map(|item| item.id).collect::<Vec<_>>())
            };
            let (a, b) = (ids["Visible"].clone(), ids["A hidden movie"].clone());
            assert_eq!(ask(vec![]), Ok(vec![]));
            let order = vec![b.clone(), a.clone(), b];
            assert_eq!(ask(order.clone()), Ok(order));
            let missing = Uuid::from_u128(0xdead).to_string();
            assert_eq!(
                ask(vec![a.clone(), missing.clone()]),
                Err(format!("no such library item {missing}"))
            );
            assert_eq!(
                ask(vec!["Visible".to_owned()]),
                Err("item-id `Visible` is not a valid UUID".to_owned())
            );
            assert_eq!(ask(vec![a.clone(); 100]).map(|all| all.len()), Ok(100));
            assert_eq!(
                ask(vec![a; 101]),
                Err("at most 100 items per call".to_owned())
            );
        })
        .await;
}

/// The versions and credits of an item are the ones the person asking may see:
/// the projection is told who that is, and nobody for a call of the plugin's
/// own or an administrator's.
#[tokio::test(flavor = "multi_thread")]
async fn item_details_are_projected_for_the_person_asking() {
    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    let dto = Arc::new(common::StubDto::default());
    cx.dto = dto.clone();
    let cx = Arc::new(std::sync::OnceLock::from(cx));
    let server = TwoLibraries { cx, user, ids };
    for caller in [
        server.as_user(),
        Caller::Administrator(None),
        Caller::Background,
    ] {
        let read = |host: &mut HostState, ids: &ItemIds, _: &str| {
            host.item_details(vec![ids["Visible"].clone()]).unwrap()
        };
        let details = server.acting_for(caller, read).await;
        let person = &details[0].people[0];
        assert_eq!(
            (person.name.as_str(), person.kind.as_str()),
            ("Kristen Wiig", "Actor")
        );
        assert_eq!(person.role, None, "an empty role is none");
    }
    assert_eq!(
        *dto.users.lock().unwrap(),
        [Some(server.user.clone()), None, None]
    );
}

/// A write everyone sees needs the permission the user would need for it over
/// the HTTP API, and no other opens it.
#[rstest::rstest]
#[case::none(|_: &mut UserPolicy| {}, "")]
#[case::lyrics(|policy: &mut UserPolicy| policy.enable_lyric_management = true, "write-lyrics")]
#[case::subtitles(|policy: &mut UserPolicy| policy.enable_subtitle_management = true, "write-subtitles")]
#[case::collections(|policy: &mut UserPolicy| policy.enable_collection_management = true, "-collection")]
#[tokio::test(flavor = "multi_thread")]
async fn a_users_request_writes_for_everyone_only_with_the_permission(
    #[case] grant: fn(&mut UserPolicy),
    #[case] opened: &'static str,
) {
    let server = TwoLibraries::new().await;
    server.set_policy(grant).await;
    server
        .acting_for(server.as_user(), move |host, ids, user| {
            for (name, needs, call) in ITEM_CALLS {
                let refused = call(host, ids, user, ids["Visible"].clone())
                    .is_err_and(|refusal| refusal.starts_with("the user may not "));
                let allowed = match needs {
                    Needs::Nothing => true,
                    Needs::Permission => !opened.is_empty() && name.contains(opened),
                    Needs::Administrator => false,
                };
                assert_eq!(refused, !allowed, "{name}");
            }
        })
        .await;
}

/// A user every library is open to, without parental limits, reaches every
/// item, and is still not an administrator.
#[tokio::test(flavor = "multi_thread")]
async fn an_unrestricted_users_request_opens_every_item() {
    let mut server = TwoLibraries::new().await;
    let users = &server.cx.get().unwrap().users;
    server.user = users.create_user("anyone").await.unwrap().id;
    server.allow_shared_writes().await;
    server
        .acting_for(server.as_user(), |host, ids, user| {
            for (name, needs, call) in ITEM_CALLS {
                for item in ["Visible", "A hidden movie", "Restricted"] {
                    let want = match needs {
                        Needs::Administrator => {
                            Err("the user may not write media segments".to_owned())
                        }
                        _ => Ok(()),
                    };
                    let answer = call(host, ids, user, ids[item].clone());
                    assert_eq!(answer, want, "{name} on {item}");
                }
            }
        })
        .await;
}

/// During a user's request another user's id is refused, and a query without
/// one is the user's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_request_acts_only_for_that_user() {
    let server = TwoLibraries::new().await;
    server
        .acting_for(server.as_user(), |host, ids, user| {
            const REFUSED: &str = "a web request acts only for the user who made it";
            let other = Uuid::new_v4().to_string();
            let movies = |scope| types::ItemQuery {
                kinds: vec!["Movie".to_owned()],
                scope,
                sort_by: Some("SortName".to_owned()),
                ..base_item_query()
            };
            let names = |page: types::ItemPage| {
                let names = page.items.into_iter().map(|item| item.name);
                names.collect::<Vec<_>>()
            };

            let own = movies(ItemScope::User(user.to_owned()));
            let own = names(host.query_items(own).unwrap());
            assert_eq!(own, ["Shown twin", "Visible"]);
            let unnamed = host.query_items(movies(ItemScope::Server)).unwrap();
            assert_eq!(names(unnamed), own);
            let others = movies(ItemScope::User(other.clone()));
            assert_eq!(host.query_items(others).unwrap_err(), REFUSED);

            host.next_up(user.to_owned(), 5).unwrap();
            assert_eq!(host.next_up(other.clone(), 5).unwrap_err(), REFUSED);

            let item = ids["Visible"].clone();
            let others = ItemScope::User(other.clone());
            let refusals = [
                host.item_containers(item.clone(), others.clone(), 0, 5)
                    .unwrap_err(),
                host.container_items(ids["Open"].clone(), others.clone(), 0, 5)
                    .unwrap_err(),
                host.similar_items(item, others.clone(), 5).unwrap_err(),
                host.libraries(others).unwrap_err(),
            ];
            assert_eq!(refusals, [REFUSED; 4]);

            let update = common::watched();
            let item = ids["Visible"].clone();
            assert_eq!(
                host.set_user_data(other, item, update).unwrap_err(),
                REFUSED
            );
            assert_eq!(host.user_data_writes, 0);
        })
        .await;
}

/// A plugin built for 0.5.0 that names a user, in the background too, gets that
/// user's view, and without one the server's.
#[tokio::test(flavor = "multi_thread")]
async fn a_0_5_0_query_for_a_user_is_held_to_them() {
    use ferrofin_wasm::bindings::v0_5::{host::Host as OldHost, types::ItemQuery};
    let server = TwoLibraries::new().await;
    server
        .acting_for(Caller::Background, |host, _, user| {
            let mut names = |user_id: Option<&str>| {
                let query = ItemQuery {
                    kinds: vec!["Movie".to_owned()],
                    parent_id: None,
                    search_term: None,
                    limit: None,
                    user_id: user_id.map(str::to_owned),
                    is_played: None,
                    is_favorite: None,
                    is_resumable: None,
                    genres: Vec::new(),
                    sort_by: Some("SortName".to_owned()),
                    sort_descending: false,
                    ids: Vec::new(),
                };
                let items = OldHost::query_items(host, query).unwrap();
                items.into_iter().map(|item| item.name).collect::<Vec<_>>()
            };
            assert_eq!(names(Some(user)), ["Shown twin", "Visible"]);
            assert_eq!(names(None).len(), 6);
        })
        .await;
}

/// An administrator's request, and the server's own calls, reach everything. A
/// watch state is the exception: its user must be able to open the item.
#[rstest::rstest]
#[case::an_administrator(Caller::Administrator(None))]
#[case::in_the_background(Caller::Background)]
#[tokio::test(flavor = "multi_thread")]
async fn an_administrator_and_the_background_reach_everything(#[case] caller: Caller) {
    let server = TwoLibraries::new().await;
    server
        .acting_for(caller, |host, ids, user| {
            for (name, _, call) in ITEM_CALLS {
                for item in ["Visible", "A hidden movie", "Restricted"] {
                    let answer = call(host, ids, user, ids[item].clone());
                    let want = match (name, item) {
                        ("set-user-data", "A hidden movie" | "Restricted") => {
                            Err(format!("no such library item {}", ids[item]))
                        }
                        _ => Ok(()),
                    };
                    assert_eq!(answer, want, "{name} on {item}");
                }
            }
            let mut query = |scope| {
                let query = types::ItemQuery {
                    ids: vec![ids["A hidden movie"].clone()],
                    scope,
                    ..base_item_query()
                };
                host.query_items(query).unwrap().items
            };
            assert_eq!(query(ItemScope::Server).len(), 1);
            // For any user, and then as that user sees the library.
            let as_user = query(ItemScope::User(user.to_owned()));
            assert!(as_user.is_empty(), "{as_user:?}");
            host.next_up(user.to_owned(), 5).unwrap();
        })
        .await;
}

/// A request by a user who has been deleted since reaches nothing, whether the
/// plugin names that user or nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_users_request_reaches_nothing() {
    let server = TwoLibraries::new().await;
    let gone = Uuid::new_v4();
    server
        .acting_for(Caller::User(gone), move |host, ids, _| {
            let gone = gone.to_string();
            let refusal = format!("no such user {gone}");
            for (name, _, call) in ITEM_CALLS {
                let answer = call(host, ids, &gone, ids["Visible"].clone());
                assert_eq!(answer.unwrap_err(), refusal, "{name}");
            }
            for scope in [ItemScope::Server, ItemScope::User(gone.clone())] {
                let query = types::ItemQuery {
                    scope,
                    ..base_item_query()
                };
                assert_eq!(host.query_items(query).unwrap_err(), refusal);
            }
            for (name, call) in LIBRARY_READS {
                let answer = call(host, ids, &gone, ids["Visible"].clone());
                assert_eq!(answer.unwrap_err(), refusal, "{name}");
            }
            assert_eq!(host.caller_limits().unwrap_err(), refusal);
        })
        .await;
}

/// An anonymous request, or a call that acts for nobody, reaches no item and
/// no user.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_reaches_no_item_and_no_user() {
    let server = TwoLibraries::new().await;
    server
        .acting_for(Caller::Nobody, |host, ids, user| {
            let refused = |answer: Result<(), String>, name: &str| {
                let refusal = answer.expect_err(name);
                assert!(
                    refusal.contains("needs a signed-in user"),
                    "{name}: {refusal}"
                );
            };
            let calls = ITEM_CALLS.map(|(name, _, call)| (name, call));
            for (name, call) in calls.into_iter().chain(LIBRARY_READS) {
                refused(call(host, ids, user, ids["Visible"].clone()), name);
            }
            refused(host.caller_limits().map(drop), "caller-limits");
        })
        .await;
}

/// A user's scope keeps an answer to what they may open, whatever else filters
/// it: the ids asked for, the parent, both, the kinds, or a container whose
/// members are in another library.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_scoped_query_answers_only_what_the_user_may_open() {
    let server = TwoLibraries::new().await;
    let movies = ["A hidden movie", "B hidden movie", "Restricted", "Visible"];
    let twins = ["Hidden twin", "Shown twin"];
    let every_movie = ItemQuery {
        kinds: vec!["Movie".to_owned()],
        ..server.query(&[], None)
    };
    for (query, everyone, user) in [
        (server.query(&movies, None), &movies[..], &["Visible"][..]),
        (server.query(&movies[..3], None), &movies[..3], &[]),
        (server.query(&twins, None), &twins, &["Shown twin"]),
        (
            server.query(&["Hidden", "Secret", "Private"], None),
            &["Hidden", "Private", "Secret"],
            &[],
        ),
        (
            server.query(&[], Some("Hidden")),
            &["A hidden movie", "B hidden movie", "Hidden twin"],
            &[],
        ),
        (
            server.query(&[], Some("Shown")),
            &["Restricted", "Shown twin", "Visible"],
            &["Shown twin", "Visible"],
        ),
        (server.query(&[], Some("Mixed")), &movies, &["Visible"]),
        (server.query(&[], Some("Secret")), &movies[..1], &[]),
        (
            server.query(&[], Some("Own")),
            &["A hidden movie", "Visible"],
            &["Visible"],
        ),
        (server.query(&[], Some("Private")), &["Visible"], &[]),
        (
            server.query(&[], Some("Media Folders")),
            &[
                "Both", "Hidden", "Mixed", "Open", "Own", "Private", "Secret", "Shown",
            ],
            &["Both", "Mixed", "Open", "Own", "Shown"],
        ),
        (server.query(&movies, Some("Mixed")), &movies, &["Visible"]),
        (server.query(&movies[..2], Some("Mixed")), &movies[..2], &[]),
        (
            server.query(&movies[..1], Some("Hidden")),
            &movies[..1],
            &[],
        ),
        (
            every_movie,
            &[
                "A hidden movie",
                "B hidden movie",
                "Hidden twin",
                "Restricted",
                "Shown twin",
                "Visible",
            ],
            &["Shown twin", "Visible"],
        ),
    ] {
        let scoped = ItemQuery {
            scope: ItemScope::User(server.user.clone()),
            ..query.clone()
        };
        let asked = format!("{query:?}");
        assert_eq!(
            server.names(query).await.unwrap(),
            everyone,
            "no user, {asked}"
        );
        assert_eq!(
            server.names(scoped).await.unwrap(),
            user,
            "the user, {asked}"
        );
    }
}

/// Rows left out take no place under `limit`.
#[tokio::test(flavor = "multi_thread")]
async fn the_limit_of_a_user_scoped_query_counts_what_the_user_may_open() {
    let server = TwoLibraries::new().await;
    for (limit, expected) in [(0, &[][..]), (1, &["Visible"]), (2, &["Visible"])] {
        let query = ItemQuery {
            scope: ItemScope::User(server.user.clone()),
            limit: Some(limit),
            ..server.query(&[], Some("Mixed"))
        };
        assert_eq!(
            server.names(query).await.unwrap(),
            expected,
            "limit {limit}"
        );
    }
}

/// Sets one filter of a query.
type Filter = fn(&TwoLibraries, &mut ItemQuery);

/// The filters of [`TwoLibraries`]' items, each of which lets hidden ones pass.
const FILTERS: [(&str, Filter); 16] = [
    ("movies", |_, query| query.kinds = vec!["Movie".to_owned()]),
    ("in the hidden library", |server, query| {
        query.parent_id = Some(server.ids["Hidden"].clone());
    }),
    ("in the box set", |server, query| {
        query.parent_id = Some(server.ids["Mixed"].clone());
    }),
    ("in the playlist", |server, query| {
        query.parent_id = Some(server.ids["Both"].clone());
    }),
    ("below the libraries' root", |server, query| {
        query.parent_id = Some(server.ids["Media Folders"].clone());
        query.recursive = true;
    }),
    ("below the box set", |server, query| {
        query.parent_id = Some(server.ids["Mixed"].clone());
        query.recursive = true;
    }),
    ("search", |_, query| {
        query.search_term = Some("i".to_owned());
    }),
    ("title", |_, query| {
        query.name = Some("Hidden twin".to_owned());
    }),
    ("provider id", |_, query| {
        query.provider_ids = [("Imdb", "tt1"), ("Tmdb", "949")]
            .map(|(provider, id)| (provider.to_owned(), id.to_owned()))
            .to_vec();
    }),
    ("any id of a provider", |_, query| {
        query.provider_ids = vec![("Tmdb".to_owned(), String::new())];
    }),
    ("studio", |_, query| {
        query.studios = vec!["nobody's".to_owned(), "Acme".to_owned()];
    }),
    ("tag", |_, query| {
        query.tags = vec!["Heist".to_owned(), "x".to_owned()];
    }),
    ("person", |_, query| {
        query.person = Some("Kristen Wiig".to_owned());
    }),
    ("genre", |_, query| query.genres = vec!["Crime".to_owned()]),
    ("no watch state", |_, query| {
        query.is_played = Some(false);
        query.is_favorite = Some(false);
    }),
    ("ids", |server, query| {
        let named = [
            "A hidden movie",
            "Visible",
            "Hidden twin",
            "Shown twin",
            "Secret",
            "Mixed",
        ];
        query.ids = named.map(|name| server.ids[name].clone()).to_vec();
    }),
];

/// A user's pages and their total hold what the user may open and nothing
/// else, through every filter alone and with every other one: what the server
/// finds, without the rest. A restricted title is no gap in a page either. A
/// box set is in no library, so only a query that names it answers it.
#[tokio::test(flavor = "multi_thread")]
async fn a_users_pages_and_total_hold_nothing_hidden_through_any_filter() {
    let server = TwoLibraries::new().await;
    let user = ItemScope::User(server.user.clone());
    let mut found = std::collections::BTreeSet::new();
    let pairs = FILTERS
        .iter()
        .enumerate()
        .flat_map(|(index, first)| FILTERS[index..].iter().map(move |second| (first, second)));
    for ((first, filter), (second, other)) in pairs {
        // Backwards, the hidden twin comes after what its shown one precedes.
        for sort_descending in [false, true] {
            let mut query = server.query(&[], None);
            query.sort_descending = sort_descending;
            filter(&server, &mut query);
            other(&server, &mut query);
            query.count_total = true;
            let asked = format!("{first} and {second}, descending: {sort_descending}");

            let everyone = ItemQuery {
                // Nobody's; the user has none, so these take nothing out.
                is_played: None,
                is_favorite: None,
                ..query.clone()
            };
            let (everyone, total) = server.page(everyone).await.unwrap();
            assert_eq!(
                total,
                Some(u32::try_from(everyone.len()).unwrap()),
                "{asked}"
            );
            // Each filter finds something, so the pairs filter what they say.
            assert!(first != second || !everyone.is_empty(), "{asked}");
            let expected: Vec<String> = everyone
                .into_iter()
                .filter(|name| ["Mixed", "Shown twin", "Visible"].contains(&name.as_str()))
                .filter(|name| {
                    let playlist = query.parent_id.as_ref() == Some(&server.ids["Both"]);
                    name != "Mixed" || !query.ids.is_empty() || playlist
                })
                .collect();

            query.scope = user.clone();
            query.limit = Some(1);
            let mut listed = Vec::new();
            loop {
                query.start_index = u32::try_from(listed.len()).unwrap();
                let (page, total) = server.page(query.clone()).await.unwrap();
                assert_eq!(
                    total,
                    Some(u32::try_from(expected.len()).unwrap()),
                    "{asked}"
                );
                // The same page when nothing is counted.
                let uncounted = ItemQuery {
                    count_total: false,
                    ..query.clone()
                };
                let uncounted = server.page(uncounted).await.unwrap();
                assert_eq!(uncounted, (page.clone(), None), "{asked}");
                if page.is_empty() {
                    break;
                }
                listed.extend(page);
            }
            assert_eq!(listed, expected, "{asked}");
            found.extend(listed);
        }
    }
    // The comparison was not of nothing with nothing.
    assert_eq!(
        found.into_iter().collect::<Vec<_>>(),
        ["Mixed", "Shown twin", "Visible"]
    );
}

/// The names and the total of a page.
fn listed(page: Result<types::ItemPage, String>) -> (Vec<String>, u32) {
    let page = page.unwrap();
    let names = page.items.into_iter().map(|item| item.name).collect();
    (names, page.total.unwrap())
}

/// No call that reads or changes an item works while a plugin is being loaded.
#[test]
fn no_item_is_reached_during_plugin_load() {
    let mut host = common::host_state(Arc::new(std::sync::OnceLock::new()));
    let id = Uuid::from_u128(2).to_string();
    let ids = ItemIds::from([("Mixed", id.clone())]);
    let limits = host.caller_limits().unwrap_err();
    assert_eq!(limits, "caller-limits is not available during plugin load");
    let calls = ITEM_CALLS.map(|(name, _, call)| (name, call));
    for (name, call) in calls.into_iter().chain(LIBRARY_READS) {
        let refusal = call(&mut host, &ids, &id, id.clone()).unwrap_err();
        let function = name.split(',').next().unwrap();
        let expected = format!("{function} is not available during plugin load");
        assert_eq!(refusal, expected);
    }
}

/// Who asks for what surrounds an item: the user, by a request of their own or
/// named by an administrator or a task, or nobody, whose view is the server's.
#[rstest::rstest]
#[case::their_request(TwoLibraries::as_user, false)]
#[case::an_administrator_for_them(|_: &TwoLibraries| Caller::Administrator(None), true)]
// They did not ask, so it does not get the playlists only they may open.
#[case::a_task_for_them(|_: &TwoLibraries| Caller::Background, true)]
#[tokio::test(flavor = "multi_thread")]
async fn a_user_finds_nothing_hidden_around_an_item(
    #[case] of: fn(&TwoLibraries) -> Caller,
    #[case] named: bool,
) {
    let server = TwoLibraries::new().await;
    let calls = move |host: &mut HostState, ids: &ItemIds, user: &str| {
        let theirs = host.caller != Caller::Background;
        let scope = || {
            if named {
                ItemScope::User(user.to_owned())
            } else {
                ItemScope::Server
            }
        };
        let around = host.item_containers(ids["Visible"].clone(), scope(), 0, 100);
        let mut expected = ["Both", "Mixed", "Open", "Own"].map(str::to_owned).to_vec();
        expected.retain(|name| theirs || ["Mixed", "Open"].contains(&name.as_str()));
        let total = u32::try_from(expected.len()).unwrap();
        assert_eq!(listed(around), (expected, total), "not Private");
        // In the playlist's order, with its repeat.
        for (container, members) in [
            ("Open", &["Visible", "Shown twin", "Visible"][..]),
            ("Mixed", &["Visible"]),
            ("Own", &["Visible"]),
        ] {
            if container == "Own" && !theirs {
                continue;
            }
            let held = host.container_items(ids[container].clone(), scope(), 0, 100);
            let total = u32::try_from(members.len()).unwrap();
            assert_eq!(listed(held).0, members, "{container}");
            let held = host.container_items(ids[container].clone(), scope(), 0, 0);
            assert_eq!(listed(held), (vec![], total), "{container}");
        }
        let similar = host.similar_items(ids["Visible"].clone(), scope(), 100);
        let similar: Vec<_> = similar.unwrap().into_iter().map(|item| item.name).collect();
        assert_eq!(similar, ["Shown twin"]);
        let libraries = host.libraries(scope()).unwrap();
        let libraries: Vec<_> = libraries.iter().map(|library| &library.name).collect();
        assert_eq!(libraries, ["Shown"]);

        let own = (!theirs).then_some("Own");
        let hidden = ["A hidden movie", "Restricted", "Secret", "Private"];
        for hidden in hidden.into_iter().chain(own) {
            let id = &ids[hidden];
            let missing = format!("no such library item {id}");
            let refusals = [
                host.item_containers(id.clone(), scope(), 0, 5).unwrap_err(),
                host.container_items(id.clone(), scope(), 0, 5).unwrap_err(),
                host.similar_items(id.clone(), scope(), 5).unwrap_err(),
            ];
            assert_eq!(refusals, [(); 3].map(|()| missing.clone()), "{hidden}");
        }
    };
    server.acting_for(of(&server), calls).await;
}

/// The server's own view leaves out only the playlists that are not open to
/// every user, whoever asks for it.
#[rstest::rstest]
#[case::an_administrator(Caller::Administrator(None))]
#[case::in_the_background(Caller::Background)]
#[tokio::test(flavor = "multi_thread")]
async fn the_servers_view_leaves_out_private_playlists(#[case] caller: Caller) {
    let server = TwoLibraries::new().await;
    server
        .acting_for(caller, |host, ids, _| {
            let scope = || ItemScope::Server;
            let around = host.item_containers(ids["Visible"].clone(), scope(), 0, 100);
            let expected = ["Mixed", "Open"].map(str::to_owned);
            assert_eq!(listed(around), (expected.to_vec(), 2));
            let around = host.item_containers(ids["Mixed"].clone(), scope(), 0, 100);
            assert_eq!(listed(around), (vec![], 0), "only in a private one");

            let held = |host: &mut HostState, start, limit| {
                listed(host.container_items(ids["Open"].clone(), scope(), start, limit))
            };
            let members = ["Visible", "A hidden movie", "Shown twin", "Visible"].map(str::to_owned);
            assert_eq!(held(host, 0, u32::MAX), (members.to_vec(), 4));
            assert_eq!(held(host, 1, 2), (members[1..3].to_vec(), 4));
            assert_eq!(held(host, 3, 2), (members[3..].to_vec(), 4));
            assert_eq!(held(host, u32::MAX, 2), (vec![], 4));

            let similar = host.similar_items(ids["Visible"].clone(), scope(), 100);
            let similar = similar.unwrap().into_iter().map(|item| item.name);
            let similar: std::collections::BTreeSet<_> = similar.collect();
            // Two versions of one film are one, by its first.
            let others = [
                "A hidden movie",
                "B hidden movie",
                "Hidden twin",
                "Restricted",
            ];
            assert_eq!(similar, others.map(str::to_owned).into());
            let similar = host.similar_items(ids["Visible"].clone(), scope(), 2);
            assert_eq!(similar.unwrap().len(), 2);

            let libraries = host.libraries(scope()).unwrap();
            let libraries = libraries.iter().map(|library| {
                let kind = library.collection_type.as_deref();
                (library.name.as_str(), &library.id, kind)
            });
            assert_eq!(
                libraries.collect::<Vec<_>>(),
                [
                    ("Hidden", &ids["Hidden"], Some("movies")),
                    ("Shown", &ids["Shown"], Some("movies")),
                ]
            );

            for private in ["Private", "Own"] {
                let id = &ids[private];
                let missing = format!("no such library item {id}");
                let refusals = [
                    host.container_items(id.clone(), scope(), 0, 5).unwrap_err(),
                    host.item_image(id.clone(), "Primary".to_owned(), 0, 300)
                        .unwrap_err(),
                ];
                assert_eq!(refusals, [missing.clone(), missing], "{private}");
            }
        })
        .await;
}

/// A page holds at most 100 items, and the next one starts where it ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_playlist_comes_in_pages_of_a_hundred() {
    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    let members = vec![ids["Visible"].parse().unwrap(); 150];
    cx.linked_children = Arc::new(common::StubRelations { members });
    let cx = Arc::new(std::sync::OnceLock::from(cx));
    let server = TwoLibraries { cx, user, ids };
    server
        .acting_for(server.as_user(), |host, ids, _| {
            for (start, expected) in [(0, 100), (100, 50), (150, 0)] {
                let open = ids["Open"].clone();
                let page = host.container_items(open, ItemScope::Server, start, u32::MAX);
                let (names, total) = listed(page);
                assert_eq!((names.len(), total), (expected, 150), "from {start}");
            }
        })
        .await;
}

/// Hidden titles take no place among the similar ones asked for.
#[tokio::test(flavor = "multi_thread")]
async fn hidden_titles_take_no_place_among_similar_ones() {
    use ferrofin_db::entities::base_items::BaseItemEntity;
    /// Every item of a library, the hidden ones first, for any user.
    struct Ranked(Vec<BaseItemEntity>, std::sync::Mutex<Vec<i32>>);
    #[async_trait::async_trait]
    impl ferrofin_traits::library::SimilarItemsManager for Ranked {
        async fn get_similar_items(
            &self,
            _: Uuid,
            _: &[Uuid],
            _: Option<Uuid>,
            _: &ferrofin_traits::options::DtoOptions,
            limit: Option<i32>,
        ) -> Result<Option<Vec<BaseItemEntity>>, ferrofin_traits::error::ServiceError> {
            let limit = limit.unwrap();
            self.1.lock().unwrap().push(limit);
            let ranked = self.0.iter().take(usize::try_from(limit).unwrap());
            Ok(Some(ranked.cloned().collect()))
        }
        async fn get_movie_recommendations(
            &self,
            _: Option<Uuid>,
            _: Uuid,
            _: i32,
            _: i32,
            _: &ferrofin_traits::options::DtoOptions,
        ) -> Result<
            Vec<ferrofin_traits::library::SimilarItemsRecommendation>,
            ferrofin_traits::error::ServiceError,
        > {
            unreachable!()
        }
    }

    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let ranked = ["A hidden movie", "Restricted", "Shown twin", "Visible"].map(|name| {
        let id = ids[name].parse().unwrap();
        common::item_row(id, name, ferrofin_model::data::BaseItemKind::Movie)
    });
    let ranked = Arc::new(Ranked(ranked.to_vec(), std::sync::Mutex::default()));
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    cx.similar_items = ranked.clone();
    let cx = Arc::new(std::sync::OnceLock::from(cx));
    let server = TwoLibraries { cx, user, ids };
    server
        .acting_for(server.as_user(), |host, ids, _| {
            let mut similar = |limit| {
                let similar = host.similar_items(ids["Visible"].clone(), ItemScope::Server, limit);
                let similar = similar.unwrap().into_iter().map(|item| item.name);
                similar.collect::<Vec<_>>()
            };
            assert_eq!(similar(0), [""; 0]);
            assert_eq!(similar(1), ["Shown twin"]);
            assert_eq!(similar(2), ["Shown twin", "Visible"]);
            assert_eq!(similar(500), ["Shown twin", "Visible"]);
        })
        .await;
    assert_eq!(*ranked.1.lock().unwrap(), [0, 1, 2, 4, 2, 4, 100]);
}

/// The segments and lyrics of an item, and none where it has no lyrics. Lyrics
/// too long to hand over are refused.
#[tokio::test(flavor = "multi_thread")]
async fn segments_and_lyrics_are_read_and_bounded() {
    use ferrofin_model::lyrics::{LyricDto, LyricLine};
    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    let found = Arc::new(RecordingSegments::default());
    cx.media_segments = found.clone();
    let lyrics = Arc::new(common::StubLyrics::default());
    cx.lyrics = lyrics.clone();
    let cx = Arc::new(std::sync::OnceLock::from(cx));
    let server = TwoLibraries { cx, user, ids };
    server
        .acting_for(server.as_user(), move |host, ids, _| {
            let item = || ids["Visible"].clone();
            let segments = host.item_segments(item()).unwrap();
            let segment = &segments[0];
            assert_eq!(
                (
                    segment.segment_type.as_str(),
                    segment.start_ticks,
                    segment.end_ticks
                ),
                ("Intro", 50_000_000, 900_000_000)
            );
            *found.more.lock().unwrap() = 9_999;
            assert_eq!(host.item_segments(item()).unwrap().len(), 10_000);
            *found.more.lock().unwrap() = 10_000;
            let too_many = format!("item {} has more than 10000 segments", item());
            assert_eq!(host.item_segments(item()).unwrap_err(), too_many);

            assert!(host.item_lyrics(item()).unwrap().is_empty());
            let line = |text: &str, start| LyricLine {
                text: text.to_owned(),
                start,
                ..LyricLine::default()
            };
            let mut store = |lines| {
                *lyrics.stored.lock().unwrap() = Some(LyricDto {
                    lyrics: lines,
                    ..LyricDto::default()
                });
                let lines = host.item_lyrics(item())?.into_iter();
                Ok::<_, String>(
                    lines
                        .map(|line| (line.text, line.start_ticks))
                        .collect::<Vec<_>>(),
                )
            };
            assert_eq!(
                store(vec![
                    line("New dawn", Some(10_000_000)),
                    line("fades", None)
                ]),
                Ok(vec![
                    ("New dawn".to_owned(), Some(10_000_000)),
                    ("fades".to_owned(), None)
                ])
            );
            let too_long = Err(format!("the lyrics of item {} are too long", item()));
            assert_eq!(store(vec![line("", None); 10_000]).unwrap().len(), 10_000);
            assert_eq!(store(vec![line("", None); 10_001]), too_long);
            let half = "a".repeat(5 * 1024 * 1024 / 2);
            assert_eq!(store(vec![line(&half, None); 2]).unwrap().len(), 2);
            assert_eq!(store(vec![line(&half, None); 3]), too_long);
        })
        .await;
}

/// `item-image` answers a JPEG no larger than asked, or than 1280 pixels, of
/// the picture of that type and place, and refuses what it cannot make one of.
#[tokio::test(flavor = "multi_thread")]
// The stored pictures, then what each must answer: splitting it would hide which
// is which.
#[allow(clippy::too_many_lines)]
async fn item_image_answers_a_bounded_jpeg() {
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::ImageType;
    use ferrofin_traits::options::ItemImageInfo;
    use ferrofin_traits::persistence::{ChapterRepository as _, ItemPersistenceService as _};

    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let picture = |name: &str, width, height| {
        let path = file(name);
        image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]))
            .save(&path)
            .unwrap();
        path
    };
    std::fs::write(file("broken.png"), b"not a picture").unwrap();
    std::fs::write(file("broken.jpg"), b"not a picture").unwrap();
    let row = |image_type, path: &str| ItemImageInfo {
        path: path.to_owned(),
        image_type,
        date_modified: chrono::DateTime::UNIX_EPOCH,
        width: 0,
        height: 0,
        blur_hash: None,
    };
    let [movie, channel] = [2, 3].map(Uuid::from_u128);
    let db = ferrofin_db::test_support::test_db().await;
    let rows = [
        common::item_row(movie, "Heat", BaseItemKind::Movie),
        common::item_row(channel, "BBC One", BaseItemKind::LiveTvChannel),
    ];
    let library = common::persisted_library(&db, &rows, None).await;
    let chapters = ferrofin_core::FerrofinChapterRepository::new(db.clone());
    let items = ferrofin_core::FerrofinItemPersistenceService::new(db);
    let poster = picture("poster.png", 2_000, 3_000);
    // A PNG by the wrong name, and a JPEG that says where it was taken.
    std::fs::copy(&poster, file("misnamed.jpg")).unwrap();
    let small = picture("small.jpg", 320, 180);
    let mut photo = std::fs::read(&small).unwrap();
    photo.splice(2..2, *b"\xFF\xE1\x00\x0Btaken at");
    std::fs::write(&small, photo).unwrap();
    let stored = [
        row(ImageType::Primary, &poster),
        ItemImageInfo {
            width: 320,
            height: 180,
            ..row(ImageType::Backdrop, &small)
        },
        row(ImageType::Backdrop, &picture("wide.jpg", 400, 100)),
        row(ImageType::Box, &file("misnamed.jpg")),
        row(ImageType::Logo, &picture("logo.gif", 50, 50)),
        row(ImageType::Thumb, "https://example.invalid/token/thumb.jpg"),
        row(ImageType::Art, &file("broken.png")),
        row(ImageType::Banner, &file("broken.jpg")),
        row(ImageType::Disc, &file("gone.jpg")),
    ];
    items.save_item_images(movie, &stored).await.unwrap();
    // The second chapter has a picture.
    let chapter = |place: i64, image_path| ferrofin_db::entities::base_items::ChapterEntity {
        item_id: ferrofin_db::store::guid_to_db(movie),
        chapter_index: place,
        image_date_modified: None,
        image_path,
        name: None,
        start_position_ticks: place * 600_000_000,
    };
    let scene = picture("scene.jpg", 640, 360);
    let stored = [chapter(0, None), chapter(1, Some(scene))];
    chapters.save_chapters(movie, &stored).await.unwrap();
    let logo = [row(ImageType::Primary, &poster)];
    items.save_item_images(channel, &logo).await.unwrap();

    let mut cx = collaborators(library, Arc::new(RecordingSegments::default()));
    cx.images = common::image_processor(&dir.path().join("cache"));
    tokio::task::spawn_blocking(move || {
        let mut host = common::host_state(Arc::new(std::sync::OnceLock::from(cx)));
        host.caller = Caller::Background;
        let mut size = |item: Uuid, kind: &str, index, longest| {
            let jpeg = host.item_image(item.to_string(), kind.to_owned(), index, longest)?;
            let format = image::guess_format(&jpeg).unwrap();
            assert_eq!(format, image::ImageFormat::Jpeg, "{kind} {index}");
            let place = jpeg.windows(8).any(|bytes| bytes == b"taken at");
            assert!(!place, "the stored file's metadata");
            let picture = image::load_from_memory(&jpeg).unwrap();
            Ok::<_, String>((picture.width(), picture.height()))
        };
        assert_eq!(size(movie, "Primary", 0, 300), Ok((200, 300)));
        assert_eq!(size(movie, "Primary", 0, u32::MAX), Ok((853, 1280)));
        assert_eq!(size(movie, "Primary", 0, 0), Ok((11, 16)));
        assert_eq!(size(movie, "Backdrop", 0, 1280), Ok((320, 180)));
        assert_eq!(size(movie, "Backdrop", 1, 200), Ok((200, 50)));
        assert_eq!(size(movie, "Box", 0, 300), Ok((200, 300)));
        assert_eq!(size(movie, "Chapter", 1, 320), Ok((320, 180)));

        for kind in ["primary", "", "Poster"] {
            let refusal = size(movie, kind, 0, 300).unwrap_err();
            assert_eq!(refusal, format!("unknown image type `{kind}`"));
        }
        for (item, kind, index) in [
            (movie, "Primary", 1),
            (movie, "Backdrop", 2),
            (movie, "Backdrop", u32::MAX),
            (movie, "Chapter", 0),
            (movie, "Chapter", 2),
            (movie, "Thumb", 0),
            (channel, "Primary", 0),
        ] {
            let refusal = size(item, kind, index, 300).unwrap_err();
            let missing = format!("item {item} has no stored image {kind} {index}");
            assert_eq!(refusal, missing);
        }
        for kind in ["Logo", "Art", "Banner", "Disc"] {
            let refusal = size(movie, kind, 0, 300).unwrap_err();
            let unusable = format!("image {kind} 0 of item {movie} cannot be made into a JPEG");
            assert_eq!(refusal, unusable);
        }
    })
    .await
    .unwrap();
}

/// A list filter with an unknown name finds nothing, never everything, and one
/// that is too long is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_filter_never_becomes_no_filter() {
    type SetList = fn(&mut ItemQuery, Vec<String>);
    let server = TwoLibraries::new().await;
    let filters: [(&str, SetList); 3] = [
        ("studios", |query, names| query.studios = names),
        ("tags", |query, names| query.tags = names),
        ("provider-ids", |query, names| {
            query.provider_ids = names
                .into_iter()
                .map(|id| ("Tmdb".to_owned(), id))
                .collect();
        }),
    ];
    for (list, set) in filters {
        let mut query = server.query(&[], None);
        set(&mut query, vec!["nobody's".to_owned()]);
        assert_eq!(
            server.names(query.clone()).await.unwrap(),
            [""; 0],
            "{list}"
        );
        set(&mut query, vec!["nobody's".to_owned(); MAX_FILTER_VALUES]);
        assert_eq!(
            server.names(query.clone()).await.unwrap(),
            [""; 0],
            "{list}"
        );
        set(
            &mut query,
            vec!["nobody's".to_owned(); MAX_FILTER_VALUES + 1],
        );
        let refusal = server.names(query).await.unwrap_err();
        assert_eq!(refusal, format!("{list} takes at most 1000 entries"));
    }
}

/// However much a guest asks for, a page holds at most [`MAX_QUERY_ROWS`]
/// items and the next one starts where it ended.
#[tokio::test(flavor = "multi_thread")]
async fn pages_of_a_large_library_meet_without_a_gap() {
    let db = ferrofin_db::test_support::test_db().await;
    let rows: Vec<_> = (2..=2_501)
        .map(|n| {
            let kind = ferrofin_model::data::BaseItemKind::Movie;
            // Every one of the same title, so only the listing's order parts them.
            common::item_row(Uuid::from_u128(n), "Heat", kind)
        })
        .collect();
    let library = common::persisted_library(&db, &rows, None).await;
    let cx = collaborators(library, Arc::new(RecordingSegments::default()));
    tokio::task::spawn_blocking(move || {
        let mut seen = std::collections::HashSet::new();
        for (start_index, expected) in [(0, 1_000), (1_000, 1_000), (2_000, 500), (2_500, 0)] {
            let query = ItemQuery {
                limit: Some(9_999),
                start_index,
                count_total: true,
                ..base_item_query()
            };
            let page = query_items(&cx, far_deadline(), &query).unwrap();
            assert_eq!(page.items.len(), expected, "from {start_index}");
            assert_eq!(page.total, Some(2_500));
            seen.extend(page.items.into_iter().map(|item| item.id));
        }
        assert_eq!(seen.len(), 2_500, "an item was on two pages");
    })
    .await
    .unwrap();
}

/// Only `server` is the server's own view: an empty user id is no user's.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_user_id_is_refused() {
    let server = TwoLibraries::new().await;
    let query = ItemQuery {
        scope: ItemScope::User(String::new()),
        ..server.query(&[], None)
    };
    let err = server.names(query).await.unwrap_err();
    assert_eq!(err, "user-id `` is not a valid UUID");

    let cell = Arc::clone(&server.cx);
    let item = server.ids["Visible"].clone();
    tokio::task::spawn_blocking(move || {
        use ferrofin_wasm::capabilities::{next_up, set_user_data};
        let cx = cell.get().unwrap();
        let err = next_up(cx, far_deadline(), "", 5).unwrap_err();
        assert_eq!(err, "user-id `` is not a valid UUID");
        let update = common::watched();
        let err = set_user_data(cx, "test-plugin", "", &item, &update).unwrap_err();
        assert_eq!(err, "user-id `` is not a valid UUID");
    })
    .await
    .unwrap();
}

/// Both checks of what the user may open, the parent's and the rows', get only
/// the time left in the guest call.
#[tokio::test(flavor = "multi_thread")]
async fn a_visibility_check_is_held_to_the_time_left_in_the_call() {
    let movie = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01".to_owned();
    for parent_id in [None, Some(movie)] {
        let (cx, library) = recorded_query_rig();
        let query = ItemQuery {
            scope: ItemScope::User(common::STALLED_USER.to_string()),
            parent_id: parent_id.clone(),
            ..base_item_query()
        };
        let err = tokio::task::spawn_blocking(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
            query_items(&cx, deadline, &query)
        })
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(err, ferrofin_wasm::capabilities::OUT_OF_TIME);
        let queried = library.seen.lock().unwrap().is_some();
        assert_eq!(queried, parent_id.is_none(), "a parent is checked first");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn next_up_projects_through_the_entity_path() {
    let (cx, _library) = recorded_query_rig();
    let user = uuid::Uuid::from_u128(0x5678).to_string();
    let items = tokio::task::spawn_blocking(move || {
        ferrofin_wasm::capabilities::next_up(&cx, far_deadline(), &user, 5)
    })
    .await
    .unwrap()
    .expect("next-up");
    assert_eq!(items.len(), 1, "the stub queue's one episode came back");
    assert_eq!(items[0].name, "Big Buck Bunny");
    assert_eq!(items[0].played, Some(true), "user enrichment applied");

    // A malformed user id errors cleanly.
    let (cx, _) = recorded_query_rig();
    let err = tokio::task::spawn_blocking(move || {
        ferrofin_wasm::capabilities::next_up(&cx, far_deadline(), "not-a-uuid", 5)
    })
    .await
    .unwrap()
    .unwrap_err();
    assert!(err.contains("UUID"), "{err}");
}

#[test]
fn set_state_refuses_to_wipe_on_a_corrupt_file() {
    use ferrofin_wasm::capabilities::{get_state, set_state};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.state.json");
    set_state(Some(&path), "k", Some(b"v".to_vec())).unwrap();
    std::fs::write(&path, b"definitely not json").unwrap();
    // Reads stay lenient…
    assert_eq!(get_state(Some(&path), "k"), None);
    // …but a WRITE must not silently rebuild from empty.
    let err = set_state(Some(&path), "k2", Some(b"x".to_vec())).unwrap_err();
    assert!(err.contains("corrupt"), "{err}");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"definitely not json",
        "the damaged file was left untouched for recovery"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn analysis_capabilities_cap_resolve_and_extract() {
    use ferrofin_wasm::bindings::types::{AudioSpec, AudioWindow, FrameFormat, FrameRequest};
    use ferrofin_wasm::capabilities::{extract_audio, extract_frames, media_info};
    const ITEM: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01";
    const MEM: usize = 128 * 1024 * 1024;

    let extractor = std::sync::Arc::new(common::StubExtractor::default());
    let cx = Collaborators {
        lyrics: std::sync::Arc::new(common::StubLyrics::default()),
        subtitles: std::sync::Arc::new(common::StubSubtitles::default()),
        collections: std::sync::Arc::new(common::StubCollections::default()),

        media_streams: std::sync::Arc::new(common::StubStreams),
        extractor: extractor.clone(),
        analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        users: std::sync::Arc::new(common::StubUsers),
        user_data: std::sync::Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: std::sync::Arc::new(common::StubTv),
        handle: tokio::runtime::Handle::current(),
        library: std::sync::Arc::new(common::OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: std::sync::Arc::new(common::RecordingSegments::default()),
        plugins: std::sync::Arc::new(common::EnabledStub(b"{}".to_vec())),
        ..common::armed(tokio::runtime::Handle::current())
    };
    let window = |dur_secs: i64| AudioWindow {
        item_id: ITEM.to_owned(),
        start_ticks: 0,
        duration_ticks: dur_secs * 10_000_000,
        spec: AudioSpec {
            sample_rate: 11_025,
            channels: 1,
        },
    };

    tokio::task::spawn_blocking(move || {
        // Over the 60 s window cap.
        let err = extract_audio(&cx, far_deadline(), MEM, &window(61)).unwrap_err();
        assert!(err.contains("60"), "{err}");
        // Over the byte budget (tiny memory limit).
        let err = extract_audio(&cx, far_deadline(), 1024, &window(10)).unwrap_err();
        assert!(err.contains("budget"), "{err}");
        // Unknown item id.
        let mut w = window(10);
        w.item_id = uuid::Uuid::from_u128(0xdead).to_string();
        let err = extract_audio(&cx, far_deadline(), MEM, &w).unwrap_err();
        assert!(err.contains("no such"), "{err}");
        // Happy path: resolved via the library, decoded by the stub.
        let chunk = extract_audio(&cx, far_deadline(), MEM, &window(10)).expect("extract");
        assert!(!chunk.samples.is_empty(), "{:?}", chunk.samples);
        assert_eq!(chunk.spec.sample_rate, 11_025);

        // Frames: per-call cap, then a clamped happy path.
        let req = |n: usize, dim: u32| FrameRequest {
            item_id: ITEM.to_owned(),
            timestamps_ticks: Vec::from_fn(n, |i| i64::try_from(i).unwrap() * 10_000_000),
            max_dimension: dim,
            format: FrameFormat::Gray8,
        };
        let err = extract_frames(&cx, far_deadline(), &req(17, 128)).unwrap_err();
        assert!(err.contains("16"), "{err}");
        let frames = extract_frames(&cx, far_deadline(), &req(2, 9999)).expect("frames");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].width, 320, "dimension clamped to the cap");

        // Subtitle extraction rides the same item-addressed path.
        let srt = ferrofin_wasm::capabilities::extract_subtitle_track(
            &cx,
            far_deadline(),
            10 * 1024 * 1024,
            ITEM,
            0,
        )
        .expect("srt");
        assert!(String::from_utf8_lossy(&srt).contains("stream 0"));
        let err = ferrofin_wasm::capabilities::extract_subtitle_track(
            &cx,
            far_deadline(),
            10 * 1024 * 1024,
            &uuid::Uuid::from_u128(0xdead).to_string(),
            0,
        )
        .unwrap_err();
        assert!(err.contains("no such"), "{err}");

        // media-info: duration + streams + container.
        let info = media_info(&cx, far_deadline(), ITEM).expect("info");
        assert_eq!(info.duration_ticks, 5_000_000_000);
        assert!(info.has_audio && info.has_video);
        assert_eq!(info.container, "mkv");
        let err = media_info(&cx, far_deadline(), "junk").unwrap_err();
        assert!(err.contains("UUID"), "{err}");
    })
    .await
    .unwrap();

    // The extractor received the LIBRARY-resolved path — never guest input.
    let (path, start, dur) = extractor
        .last_audio
        .lock()
        .unwrap()
        .clone()
        .expect("called");
    assert_eq!(path, "/media/movies/bbb.mkv");
    assert!(start.abs() < f64::EPSILON && (dur - 10.0).abs() < 0.001);
}

/// A refresh and a line in the activity log are for background work and for
/// administrators, and only so many an hour.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_asks_for_refreshes_and_writes_to_the_activity_log() {
    let activity = Arc::new(common::RecordingActivity::default());
    let mut cx = common::armed(tokio::runtime::Handle::current());
    cx.activity = activity.clone();
    let cx = Arc::new(std::sync::OnceLock::from(cx));
    tokio::task::spawn_blocking(move || {
        let movie = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01";
        let mut host = common::host_state(cx);
        let line = |host: &mut HostState, name: &str, text: &str| {
            host.log_activity(name.to_owned(), text.to_owned())
        };
        for (caller, refused) in [
            (Caller::User(Uuid::from_u128(1)), "the user may not"),
            (Caller::Nobody, "needs a signed-in user"),
        ] {
            host.caller = caller;
            for refusal in [
                host.refresh_item(movie.to_owned()).unwrap_err(),
                line(&mut host, "Synced", "").unwrap_err(),
            ] {
                assert!(refusal.contains(refused), "{refusal}");
            }
        }
        // Without the group only an administrator's request does either.
        host.groups.remove(&Group::LibraryBackground);
        host.caller = Caller::Background;
        host.refresh_item(movie.to_owned()).unwrap_err();
        line(&mut host, "Synced", "").unwrap_err();
        host.caller = Caller::Administrator(None);

        for missing in ["junk", "00000000-0000-0000-0000-00000000dead"] {
            host.refresh_item(missing.to_owned()).unwrap_err();
        }
        line(&mut host, " \n", "text").unwrap_err();
        host.plugin_name = "\u{3164}".to_owned();
        line(&mut host, "Synced", "text").unwrap_err();
        host.plugin_name = "Sync".to_owned();
        // What was refused does not count.
        for _ in 0..60 {
            host.refresh_item(movie.to_owned()).unwrap();
            line(&mut host, "Synced\n12 films", " All\tof them ").unwrap();
        }
        let refusal = host.refresh_item(movie.to_owned()).unwrap_err();
        assert_eq!(refusal, "at most 60 refreshes an hour");
        let refusal = line(&mut host, "Synced", "").unwrap_err();
        assert_eq!(refusal, "at most 60 activity entries an hour");
    })
    .await
    .unwrap();
    let asked = common::QUEUED_REFRESHES.lock().unwrap();
    assert!(asked.contains(&"AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF01".to_owned()));
    let entries = activity.0.lock().unwrap();
    assert_eq!(entries.len(), 60);
    assert_eq!(entries[0].name, "Sync: Synced 12 films");
    assert_eq!(entries[0].short_overview.as_deref(), Some("All of them"));
    assert_eq!(entries[0].type_, "Plugin");
    assert_eq!((entries[0].user_id, entries[0].item_id), (None, None));
}

/// A refresh reaches what is in an item, so one of a library would scan it.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_cannot_refresh_a_library() {
    let server = TwoLibraries::new().await;
    server
        .acting_for(Caller::Background, |host, ids, _| {
            for folder in ["root", "Media Folders", "Shown"] {
                let refusal = host.refresh_item(ids[folder].clone()).unwrap_err();
                assert!(refusal.contains("is a library or folder"), "{refusal}");
            }
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_writes_of_watch_state_lyrics_and_subtitles_reach_their_managers() {
    use ferrofin_wasm::capabilities::{set_user_data, write_lyrics, write_subtitles};
    const ITEM: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01";
    const WRITE_CAP: usize = 2 * 1024 * 1024;
    const USER: &str = "00000000-0000-0000-0000-000000000001";

    let lyrics = std::sync::Arc::new(common::StubLyrics::default());
    let subtitles = std::sync::Arc::new(common::StubSubtitles::default());
    let cx = Collaborators {
        lyrics: lyrics.clone(),
        subtitles: subtitles.clone(),
        media_streams: std::sync::Arc::new(common::StubStreams),
        extractor: std::sync::Arc::new(common::StubExtractor::default()),
        analysis: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        users: std::sync::Arc::new(common::StubUsers),
        user_data: std::sync::Arc::new(common::StubUserData),
        dto: std::sync::Arc::new(common::StubDto::default()),
        tv: std::sync::Arc::new(common::StubTv),
        handle: tokio::runtime::Handle::current(),
        library: std::sync::Arc::new(common::OneMovieLibrary {
            seen: std::sync::Mutex::new(None),
        }),
        media_segments: std::sync::Arc::new(common::RecordingSegments::default()),
        plugins: std::sync::Arc::new(common::EnabledStub(b"{}".to_vec())),
        ..common::armed(tokio::runtime::Handle::current())
    };

    tokio::task::spawn_blocking(move || {
        // set-user-data: bad ids error. (StubUserData::save_user_data records
        // nothing — the proof here is the error shape; the manager plumbing
        // is covered by the trait call compiling against the real signature,
        // and the write's count by host_impl.rs.)
        let update = common::watched();
        let err = set_user_data(&cx, "p", "junk", ITEM, &update).unwrap_err();
        assert!(err.contains("user-id"), "{err}");
        let err = set_user_data(&cx, "p", USER, "junk", &update).unwrap_err();
        assert!(err.contains("item-id"), "{err}");

        // Lyrics: UTF-8 + cap + recorded write.
        let err =
            write_lyrics(&cx, WRITE_CAP, ITEM, "lrc", &vec![0u8; 2 * 1024 * 1024 + 1]).unwrap_err();
        assert!(err.contains("cap"), "{err}");
        let err = write_lyrics(&cx, WRITE_CAP, ITEM, "lrc", &[0xFF, 0xFE]).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
        write_lyrics(&cx, WRITE_CAP, ITEM, "lrc", b"[00:01.00] hi").unwrap();
        let w = lyrics.writes.lock().unwrap().clone();
        assert_eq!(w.len(), 1);
        assert!(w[0].2.starts_with("lrc:"), "{:?}", w[0]);

        // Subtitles: cap + recorded language/format/size, then the item's
        // refresh, whose probe records the stream (gl-1641).
        write_subtitles(&cx, WRITE_CAP, ITEM, "eng", "srt", b"1\n00:00:01 --> 2\nhi").unwrap();
        let w = subtitles.writes.lock().unwrap().clone();
        assert_eq!(
            w[0].2,
            format!("eng:srt:{}", b"1\n00:00:01 --> 2\nhi".len())
        );
        assert!(
            common::QUEUED_REFRESHES
                .lock()
                .unwrap()
                .iter()
                .any(|id| id == "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEFF01")
        );
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn loaded_producer_uses_display_name_library_gate_and_registered_namespace() {
    use ferrofin_traits::library::VirtualFolderManager;
    use ferrofin_traits::media_segments::media_segment_provider_id;
    let db = ferrofin_db::test_support::test_db().await;
    let item = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeff01").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let media = tmp.path().join("media");
    let library = common::persisted_movie_library(&db, &media, item).await;
    let folders = Arc::new(ferrofin_core::FerrofinVirtualFolderManager::new(
        tmp.path().join("views"),
    ));
    let mut options = ferrofin_model::configuration::LibraryOptions {
        path_infos: vec![ferrofin_model::configuration::MediaPathInfo {
            path: media.to_string_lossy().into_owned(),
        }],
        disabled_media_segment_providers: vec!["LOADED DETECTOR".to_owned()],
        ..Default::default()
    };
    folders
        .add_virtual_folder("Movies", None, &options)
        .await
        .unwrap();
    let manager = Arc::new(
        ferrofin_core::FerrofinMediaSegmentManager::new(db.clone(), library.clone())
            .with_virtual_folders(folders.clone()),
    );
    let plugin_id = Uuid::new_v4();
    let namespace = format!("wasm:{plugin_id}");
    let state = tmp.path().join(format!("{plugin_id}.state.json"));
    let output = vec![MediaSegment {
        segment_type: "Intro".to_owned(),
        start_ticks: 0,
        end_ticks: 100,
    }];
    let call = |cx, state: std::path::PathBuf, namespace: String, output: Vec<MediaSegment>| {
        tokio::task::spawn_blocking(move || {
            ferrofin_wasm::capabilities::write_media_segments_from_plugin(
                &cx,
                "Loaded Detector",
                &namespace,
                Some(&state),
                &item.to_string(),
                &output,
            )
        })
    };
    let skipped = call(
        collaborators(library.clone(), manager.clone()),
        state.clone(),
        namespace.clone(),
        output.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        skipped,
        ferrofin_wasm::capabilities::SegmentWriteOutcome::PolicySkipped
    );
    assert!(!manager.has_segments(item).await.unwrap());
    let registered_segment_providers = manager.registered_segment_providers();
    assert!(
        registered_segment_providers.is_empty(),
        "{registered_segment_providers:?}"
    );
    options.disabled_media_segment_providers.clear();
    folders
        .update_library_options("Movies", &options)
        .await
        .unwrap();
    call(
        collaborators(library.clone(), manager.clone()),
        state.clone(),
        namespace.clone(),
        output.clone(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        manager.registered_segment_providers()[0].name,
        "Loaded Detector"
    );
    assert_eq!(
        manager.registered_segment_providers()[0].id,
        media_segment_provider_id("Loaded Detector")
    );
    assert_eq!(
        manager.get_segments(item, None, true).await.unwrap().len(),
        1
    );
    assert!(
        tmp.path()
            .join(format!("{plugin_id}.segments/{item}.json"))
            .is_file()
    );
    manager
        .create_segment(
            &ferrofin_model::media_segments::MediaSegmentDto {
                item_id: item,
                type_: MediaSegmentType::Outro,
                start_ticks: 200,
                end_ticks: 300,
                ..Default::default()
            },
            "wasm:unloaded",
        )
        .await
        .unwrap();
    assert_eq!(
        manager.get_segments(item, None, true).await.unwrap().len(),
        1
    );
    assert_eq!(manager.run_segment_providers(item, true).await.unwrap(), 1);
    assert_eq!(
        manager.get_segments(item, None, true).await.unwrap()[0].end_ticks,
        100
    );
    options.disabled_media_segment_providers = vec!["loaded detector".to_owned()];
    folders
        .update_library_options("Movies", &options)
        .await
        .unwrap();
    call(
        collaborators(library.clone(), manager.clone()),
        state.clone(),
        namespace.clone(),
        Vec::new(),
    )
    .await
    .unwrap()
    .unwrap();
    let segments = manager.get_segments(item, None, true).await.unwrap();
    assert!(segments.is_empty(), "{segments:?}");
    assert_eq!(
        manager.get_segments(item, None, false).await.unwrap()[0].end_ticks,
        100,
        "disabled writes preserve previous producer output"
    );
    options.disabled_media_segment_providers.clear();
    folders
        .update_library_options("Movies", &options)
        .await
        .unwrap();
    let mut cx = collaborators(library, manager.clone());
    cx.plugins = Arc::new(common::DisabledStub(b"{}".to_vec()));
    call(cx, state, namespace, Vec::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        manager.get_segments(item, None, true).await.unwrap()[0].end_ticks,
        100,
        "global plugin disable still gates a direct host write"
    );
}

#[test]
fn concurrent_guest_and_host_state_writes_preserve_policy_pending_and_independent_keys() {
    use ferrofin_wasm::capabilities::{get_state, set_state};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.state.json");
    let pending = serde_json::to_vec(&[Uuid::new_v4()]).unwrap();
    set_state(
        Some(&path),
        "host:segment-policy-pending",
        Some(pending.clone()),
    )
    .unwrap();
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let barrier = &barrier;
            let path = &path;
            scope.spawn(move || {
                let key = if writer == 0 {
                    "host:scan-watermark".to_owned()
                } else {
                    format!("guest:{writer}")
                };
                for value in 0..30 {
                    barrier.wait();
                    set_state(Some(path), &key, Some(value.to_string().into_bytes())).unwrap();
                }
            });
        }
    });
    assert_eq!(
        get_state(Some(&path), "host:segment-policy-pending"),
        Some(pending)
    );
    assert_eq!(
        get_state(Some(&path), "host:scan-watermark"),
        Some(b"29".to_vec())
    );
    for writer in 1..4 {
        assert_eq!(
            get_state(Some(&path), &format!("guest:{writer}")),
            Some(b"29".to_vec())
        );
    }
}

/// `users` names everybody to an administrator and to background work, and to a
/// user's own request only that user.
#[tokio::test(flavor = "multi_thread")]
async fn users_are_listed_to_whoever_manages_them() {
    let server = TwoLibraries::new().await;
    let users = Arc::clone(&server.cx.get().unwrap().users);
    for (name, change) in [
        (
            "admin",
            (|policy| policy.is_administrator = true) as fn(&mut UserPolicy),
        ),
        ("Zoe", |policy| policy.is_disabled = true),
    ] {
        let user = users.create_user(name).await.unwrap();
        let mut policy = users
            .get_user_dto(&user, None)
            .await
            .unwrap()
            .policy
            .unwrap();
        change(&mut policy);
        users
            .update_policy(user.id.parse().unwrap(), &policy)
            .await
            .unwrap();
    }
    for (caller, expected) in [
        (server.as_user(), &[("viewer", false, false)][..]),
        (
            Caller::Administrator(None),
            &[
                ("Zoe", false, true),
                ("admin", true, false),
                ("viewer", false, false),
            ],
        ),
        (
            Caller::Background,
            &[
                ("Zoe", false, true),
                ("admin", true, false),
                ("viewer", false, false),
            ],
        ),
    ] {
        let listed = server
            .acting_for(caller, |host, _, _| host.users().unwrap())
            .await;
        let listed: Vec<_> = listed
            .iter()
            .map(|user| (user.name.as_str(), user.is_administrator, user.is_disabled))
            .collect();
        assert_eq!(listed, expected, "{caller:?}");
    }
    let own = server
        .acting_for(server.as_user(), |host, _, _| host.users().unwrap())
        .await;
    assert_eq!(own[0].id.parse::<Uuid>(), server.user.parse());
}

/// `now-playing` shows a user only where they are signed in, whatever the
/// session list answers, and names an item only to someone who may open it.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_playing_is_shown_to_who_may_know() {
    use ferrofin_model::dto::{BaseItemDto, SessionInfoDto};
    use ferrofin_model::session::SessionUserInfo;

    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    let viewer: Uuid = user.parse().unwrap();
    let stranger = Uuid::from_u128(0x57a9);
    let session = |user_id: Uuid, name: &str, client: &str, item: Option<Uuid>| SessionInfoDto {
        user_id,
        user_name: (!name.is_empty()).then(|| name.to_owned()),
        client: Some(client.to_owned()),
        now_playing_item: item.map(|id| BaseItemDto {
            id,
            // What a client may claim, whatever the item is.
            name: Some("<b>made up</b>".to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let item = |name: &str| Some(ids[name].parse().unwrap());
    let mut watching = session(viewer, "viewer", "tv", item("Visible"));
    watching.play_state = Some(ferrofin_model::session::PlayerStateInfo {
        position_ticks: Some(42),
        is_paused: true,
        ..Default::default()
    });
    watching.transcoding_info = Some(ferrofin_model::session::TranscodingInfo::default());
    // The viewer joined this one, so the server lists it to them as well.
    let mut joined = session(stranger, "stranger", "joined", item("Visible"));
    joined.additional_users = Some(vec![SessionUserInfo {
        user_id: viewer,
        user_name: Some("viewer".to_owned()),
    }]);
    cx.sessions = Arc::new(common::StubSessions(
        vec![
            watching,
            session(viewer, "viewer", "idle", None),
            session(viewer, "viewer", "closed since", item("A hidden movie")),
            session(viewer, "viewer", "rated", item("Restricted")),
            joined,
            session(Uuid::nil(), "", "key", item("Visible")),
            session(stranger, "stranger", "gone", Some(Uuid::from_u128(0xdead))),
        ],
        common::SentMessages::default(),
    ));
    let server = TwoLibraries {
        cx: Arc::new(std::sync::OnceLock::from(cx)),
        user,
        ids,
    };

    let title = |name: &str| Some(name.to_owned());
    let own = [
        ("tv", Some("viewer"), title("Visible")),
        ("closed since", Some("viewer"), None),
        ("rated", Some("viewer"), None),
    ];
    let everything = [
        ("tv", Some("viewer"), title("Visible")),
        ("closed since", Some("viewer"), title("A hidden movie")),
        ("rated", Some("viewer"), title("Restricted")),
        ("joined", Some("stranger"), title("Visible")),
        ("key", None, title("Visible")),
        // Nothing in the library.
        ("gone", Some("stranger"), None),
    ];
    for (caller, expected) in [
        (server.as_user(), &own[..]),
        (Caller::Administrator(None), &everything),
        (Caller::Background, &everything),
    ] {
        let playing = server
            .acting_for(caller, |host, _, _| host.now_playing().unwrap())
            .await;
        let listed: Vec<_> = playing
            .iter()
            .map(|one| {
                (
                    one.client.as_str(),
                    one.user_name.as_deref(),
                    one.item_name.clone(),
                )
            })
            .collect();
        assert_eq!(listed, expected, "{caller:?}");
        for one in &playing {
            assert_eq!(one.item_id.is_some(), one.item_name.is_some(), "{one:?}");
            assert_eq!(one.user_id.is_some(), one.user_name.is_some(), "{one:?}");
        }
        let tv = &playing[0];
        assert_eq!(tv.item_id.as_ref(), Some(&server.ids["Visible"]));
        assert_eq!(
            (tv.position_ticks, tv.is_paused, tv.is_transcoding),
            (Some(42), true, true)
        );
        assert_eq!(
            (playing[1].position_ticks, playing[1].is_transcoding),
            (None, false)
        );
    }
}

/// A message reaches the devices of the user it is for, or all that play
/// something, with the plugin's name, and in a user's web request only theirs.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_reaches_only_who_it_is_for() {
    use ferrofin_model::dto::{BaseItemDto, SessionInfoDto};
    use ferrofin_model::session::{GeneralCommandType, SessionUserInfo};

    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    let viewer: Uuid = user.parse().unwrap();
    let stranger = Uuid::from_u128(0x57a9);
    let session = |id: &str, user_id: Uuid, plays: bool| SessionInfoDto {
        id: Some(id.to_owned()),
        user_id,
        supports_remote_control: true,
        supported_commands: vec![GeneralCommandType::DisplayMessage],
        now_playing_item: plays.then(BaseItemDto::default),
        ..Default::default()
    };
    let mut joined = session("joined", stranger, false);
    joined.additional_users = Some(vec![SessionUserInfo {
        user_id: viewer,
        user_name: Some("viewer".to_owned()),
    }]);
    let sent = common::SentMessages::default();
    cx.sessions = Arc::new(common::StubSessions(
        vec![
            session("tv", viewer, true),
            session("phone", viewer, false),
            SessionInfoDto {
                supports_remote_control: false,
                ..session("closed", viewer, true)
            },
            SessionInfoDto {
                supported_commands: vec![GeneralCommandType::Mute],
                ..session("mute", viewer, true)
            },
            session("gone", viewer, true),
            joined,
            session("other", stranger, true),
            session("key", Uuid::nil(), true),
        ],
        Arc::clone(&sent),
    ));
    let server = TwoLibraries {
        cx: Arc::new(std::sync::OnceLock::from(cx)),
        user: user.clone(),
        ids,
    };

    let to = |id: &str| MessageTarget::User(id.to_owned());
    let own = Err("a web request acts only for the user who made it".to_owned());
    let only = Err("a web request sends only to the user who made it".to_owned());
    // The sessions of an API key have this one.
    let nobody = Uuid::nil().to_string();
    let unknown = format!("no such user {nobody}");
    let (all, playing) = (MessageTarget::NowPlaying, ["tv", "other", "key"]);
    let cases = [
        (server.as_user(), to(&user), Ok(2), vec!["tv", "phone"]),
        (server.as_user(), to(&stranger.to_string()), own, vec![]),
        (server.as_user(), all.clone(), only, vec![]),
        (Caller::Background, to(&user), Ok(2), vec!["tv", "phone"]),
        (Caller::Background, to(&nobody), Err(unknown), vec![]),
        (Caller::Background, all.clone(), Ok(3), playing.to_vec()),
        (Caller::Administrator(None), all, Ok(3), playing.to_vec()),
    ];
    for (caller, target, answer, reached) in cases {
        let what = format!("{caller:?} to {target:?}");
        let got = server
            .acting_for(caller, |host, _, _| {
                host.send_message(target, "Hi".to_owned(), "<b>there</b>".to_owned(), 5)
            })
            .await;
        assert_eq!(got, answer, "{what}");
        let sent = std::mem::take(&mut *sent.lock().unwrap());
        let ids: Vec<&str> = sent.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, reached, "{what}");
        for (_, message) in sent {
            assert_eq!(message.header.as_deref(), Some("host-impl-test: Hi"));
            assert_eq!(message.text, "host-impl-test: <b>there</b>");
            assert_eq!(message.timeout_ms, Some(5_000));
        }
    }

    let last = server
        .acting_for(server.as_user(), move |host, _, _| {
            let mut say = |text: &str| {
                let to = MessageTarget::User(user.clone());
                host.send_message(to, String::new(), text.to_owned(), 5)
            };
            // An empty one is not sent, so it does not count.
            say(" ").unwrap_err();
            (0..30).for_each(|_| assert_eq!(say("hi"), Ok(2)));
            say("hi")
        })
        .await;
    assert_eq!(last, Err("at most 30 messages a minute".to_owned()));
}

/// A server with more people than one call lists says so, and one with more
/// clients playing shows those active last.
#[tokio::test(flavor = "multi_thread")]
async fn lists_of_people_have_an_end() {
    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    cx.users = Arc::new(common::StubUsers);
    let playing = |n: u32| ferrofin_model::dto::SessionInfoDto {
        client: Some(n.to_string()),
        now_playing_item: Some(ferrofin_model::dto::BaseItemDto::default()),
        ..Default::default()
    };
    cx.sessions = Arc::new(common::StubSessions(
        (0..=1_000).map(playing).collect(),
        common::SentMessages::default(),
    ));
    let cx = Arc::new(std::sync::OnceLock::from(cx));
    let server = TwoLibraries { cx, user, ids };
    let (users, playing) = server
        .acting_for(Caller::Background, |host, _, _| {
            (host.users(), host.now_playing().unwrap())
        })
        .await;
    assert_eq!(users.unwrap_err(), "the server has more than 10000 users");
    assert_eq!(playing.len(), 1_000);
    assert_eq!(playing[999].client, "999");
}

/// `caller-limits` tells what the person asking may not open, by each thing
/// that can limit them, an administrator too, and needs no access group.
#[rstest::rstest]
#[case::nothing(|_: &mut UserPolicy| {}, |_: &mut types::UserLimits| {})]
#[case::libraries(|policy: &mut UserPolicy| policy.enable_all_folders = false, |limits: &mut types::UserLimits| limits.libraries_limited = true)]
#[case::a_rating(|policy: &mut UserPolicy| policy.max_parental_rating = Some(10), |limits: &mut types::UserLimits| limits.max_parental_rating = Some(10))]
#[case::a_sub_rating(
    |policy: &mut UserPolicy| {
        (policy.max_parental_rating, policy.max_parental_sub_rating) = (Some(17), Some(1));
    },
    |limits: &mut types::UserLimits| {
        (limits.max_parental_rating, limits.max_parental_sub_rating) = (Some(17), Some(1));
    }
)]
#[case::unrated(
    |policy: &mut UserPolicy| policy.block_unrated_items = vec![UnratedItem::Movie, UnratedItem::Series],
    |limits: &mut types::UserLimits| limits.blocks_unrated = vec!["Movie".to_owned(), "Series".to_owned()]
)]
#[case::blocked_tags(|policy: &mut UserPolicy| policy.blocked_tags = vec!["horror".to_owned()], |limits: &mut types::UserLimits| limits.tags_limited = true)]
#[case::allowed_tags(|policy: &mut UserPolicy| policy.allowed_tags = vec!["kids".to_owned()], |limits: &mut types::UserLimits| limits.tags_limited = true)]
#[tokio::test(flavor = "multi_thread")]
async fn a_page_learns_what_its_viewer_may_not_open(
    #[case] change: fn(&mut UserPolicy),
    #[case] limit: fn(&mut types::UserLimits),
) {
    let mut server = TwoLibraries::new().await;
    let users = Arc::clone(&server.cx.get().unwrap().users);
    server.user = users.create_user("another").await.unwrap().id;
    let free = |policy: &mut UserPolicy| policy.enable_all_folders = true;
    server.set_policy(free).await;
    server.set_policy(change).await;
    let mut expected = no_limits();
    limit(&mut expected);

    let id = server.user.parse().unwrap();
    for caller in [Caller::User(id), Caller::Administrator(Some(id))] {
        let limits = server.acting_for(caller, |host, _, _| {
            host.groups.clear();
            host.caller_limits().unwrap()
        });
        let limits = limits.await;
        assert_eq!(format!("{limits:?}"), format!("{expected:?}"), "{caller:?}");
    }
}

fn no_limits() -> types::UserLimits {
    types::UserLimits {
        libraries_limited: false,
        max_parental_rating: None,
        max_parental_sub_rating: None,
        blocks_unrated: vec![],
        tags_limited: false,
    }
}

/// A library blocked by name limits as one not allowed does. An API key is no
/// person and has no limits, and a task has no person asking.
#[tokio::test(flavor = "multi_thread")]
async fn limits_are_those_of_a_person_asking() {
    let server = TwoLibraries::new().await;
    let limits = async |caller| {
        let limits = server.acting_for(caller, |host, _, _| host.caller_limits());
        limits.await.map(|limits| format!("{limits:?}"))
    };
    // The fixture's user has one library blocked, and a limit of 10.
    let theirs = types::UserLimits {
        libraries_limited: true,
        max_parental_rating: Some(10),
        ..no_limits()
    };
    assert_eq!(limits(server.as_user()).await, Ok(format!("{theirs:?}")));
    let key = limits(Caller::Administrator(None)).await;
    assert_eq!(key, Ok(format!("{:?}", no_limits())));
    let task = limits(Caller::Background).await.unwrap_err();
    assert_eq!(task, "caller-limits answers only a web request");
}

/// A user whose permissions cannot be read is an error, never one without
/// limits.
#[tokio::test(flavor = "multi_thread")]
async fn unreadable_permissions_are_not_no_limits() {
    let TwoLibraries { cx, user, ids } = TwoLibraries::new().await;
    let mut cx = Arc::into_inner(cx).unwrap().into_inner().unwrap();
    cx.users = Arc::new(common::StubUsers);
    let cx = Arc::new(std::sync::OnceLock::from(cx));
    let server = TwoLibraries { cx, user, ids };
    let (users, limits) = server
        .acting_for(server.as_user(), |host, _, _| {
            (host.users(), host.caller_limits())
        })
        .await;
    assert!(users.unwrap_err().contains("the user has no policy"));
    assert!(limits.unwrap_err().contains("the user has no policy"));
}

/// Who a web request acts for is what the server resolved: an administrator is
/// still a person, an API key is not, and a sign-in without a user is nobody.
#[test]
fn a_request_acts_for_whoever_sent_it() {
    let id = Uuid::from_u128(7);
    for (user_id, is_admin, is_authenticated, expected) in [
        (Some(id), false, true, Caller::User(id)),
        (Some(id), true, true, Caller::Administrator(Some(id))),
        (None, true, true, Caller::Administrator(None)),
        (None, false, true, Caller::Nobody),
        (Some(id), true, false, Caller::Nobody),
    ] {
        let request = types::PluginRequest {
            method: "GET".to_owned(),
            path: "/".to_owned(),
            query: String::new(),
            headers: vec![],
            body: None,
            user_id: user_id.map(|id| id.to_string()),
            is_admin,
            is_authenticated,
        };
        assert_eq!(Caller::of(&request), expected);
    }
}
