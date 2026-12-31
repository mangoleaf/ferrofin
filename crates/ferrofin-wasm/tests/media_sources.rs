//! A WASM plugin as a source of subtitles, lyrics and similar titles, end to
//! end: a real `ferrofin:plugin` component with the three optional worlds (an
//! inline WAT fixture), asked through the providers the server's managers hold.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::lyrics::LyricSearchRequest;
use ferrofin_traits::library::{RemoteSimilarItemsProvider, SimilarItemsQuery};
use ferrofin_traits::plugins::PluginManager;
use ferrofin_traits::subtitles::{SubtitleMediaType, SubtitleSearchRequest};
use ferrofin_wasm::{WasmPluginHost, WasmSettings};
use uuid::Uuid;

mod common;
use common::{DisabledStub, EnabledStub, LookupAnswer, metadata_provider_fixture};

/// The plugin's advertised provider name.
const WATDB: &str = "WatDb";

/// The plugin's file name for its subtitle, which holds markup: clients escape
/// a name, but not an id.
const MARKUP: &str = "<b>";

/// The core functions of the three worlds. What they are asked goes back out:
///
/// - `subtitle-search` finds two subtitles. The first has [`MARKUP`] as its id,
///   the title as its name, the format `SRT`, the file name as its author and
///   the file's hash as its comment; the second the format `htm`.
/// - `subtitle-download` answers with the id as the file's text, in the format
///   `srt`, or `htm` for an id of one character.
/// - `lyric-search` finds one set of lyrics: the id is the album, the artist the
///   first artist, the text the file name.
/// - `lyric-download` answers with the id as the text, or nothing for an id of
///   one character.
/// - Both give lyrics as `txt`, but in the format `/../other.lrc` those with an
///   id of two characters.
/// - `similar-lookup` names as many titles as it was called times, each by the
///   title asked about, scored 7. For `slow` it works for a while first.
///
/// Every one of them answers an error to `down`, traps on `trap` and never ends
/// on `spin`, by the title or the id.
const CORE: &str = r#"
    (data (i32.const 2048) "down<b>SRTsrthtmengtxtTmdb/../other.lrc")
    (global $similar (mut i32) (i32.const 0))
    ;; Whether the text is an error to report; traps or hangs when it says so.
    (func $misbehaves (param $at i32) (param $len i32) (result i32)
      (if (i32.ne (local.get $len) (i32.const 4)) (then (return (i32.const 0))))
      (if (i32.eq (i32.load (local.get $at)) (i32.const 0x70617274)) (then unreachable)) ;; trap
      (if (i32.eq (i32.load (local.get $at)) (i32.const 0x6e697073)) (then (loop $l (br $l)))) ;; spin
      (i32.eq (i32.load (local.get $at)) (i32.const 0x6e776f64))) ;; down
    ;; Stores a string at an address.
    (func $text (param $to i32) (param $at i32) (param $len i32)
      (i32.store (local.get $to) (local.get $at))
      (i32.store offset=4 (local.get $to) (local.get $len)))
    ;; Stores a `some` string at an address.
    (func $some (param $to i32) (param $at i32) (param $len i32)
      (i32.store (local.get $to) (i32.const 1))
      (call $text (i32.add (local.get $to) (i32.const 4)) (local.get $at) (local.get $len)))
    ;; The answer at 2112: an error, or a list of $n at 2128.
    (func $err (result i32)
      (i32.store (i32.const 2112) (i32.const 1))
      (call $text (i32.const 2116) (i32.const 2048) (i32.const 4))
      i32.const 2112)
    (func $list (param $n i32) (result i32)
      (i32.store (i32.const 2112) (i32.const 0))
      (call $text (i32.const 2116) (i32.const 2128) (local.get $n))
      i32.const 2112)

    (func (export "subtitle-search") (param $r i32) (result i32)
      (if (call $misbehaves (i32.load offset=28 (local.get $r)) (i32.load offset=32 (local.get $r)))
        (then (return (call $err))))
      (memory.fill (i32.const 2128) (i32.const 0) (i32.const 160))
      (call $text (i32.const 2128) (i32.const 2052) (i32.const 3))
      (call $text (i32.const 2136) (i32.load offset=28 (local.get $r)) (i32.load offset=32 (local.get $r)))
      (call $text (i32.const 2144) (i32.const 2055) (i32.const 3))
      (memory.copy (i32.const 2152) (i32.add (local.get $r) (i32.const 104)) (i32.const 12))
      (memory.copy (i32.const 2164) (i32.add (local.get $r) (i32.const 136)) (i32.const 12))
      (i32.store8 (i32.const 2200) (i32.load8_u offset=148 (local.get $r)))
      (call $text (i32.const 2208) (i32.const 2052) (i32.const 3))
      (call $text (i32.const 2224) (i32.const 2061) (i32.const 3))
      (call $list (i32.const 2)))
    (func (export "subtitle-download") (param $id i32) (param $len i32) (result i32)
      (if (call $misbehaves (local.get $id) (local.get $len)) (then (return (call $err))))
      (memory.fill (i32.const 2112) (i32.const 0) (i32.const 32))
      (call $text (i32.const 2116) (i32.const 2064) (i32.const 3))
      (call $text (i32.const 2124)
        (select (i32.const 2061) (i32.const 2058) (i32.eq (local.get $len) (i32.const 1))) (i32.const 3))
      (call $text (i32.const 2136) (local.get $id) (local.get $len))
      i32.const 2112)

    ;; Stores the format of the lyrics with an id of $len.
    (func $lyric-format (param $to i32) (param $len i32)
      (if (i32.eq (local.get $len) (i32.const 2))
        (then (call $text (local.get $to) (i32.const 2074) (i32.const 13)))
        (else (call $text (local.get $to) (i32.const 2067) (i32.const 3)))))
    (func (export "lyric-search")
      (param $name i32) (param $name-len i32) (param $artists i32) (param i32)
      (param i32) (param $album i32) (param $album-len i32) (param i32) (param i32)
      (param i32) (param i64) (param i32) (param i32)
      (param i32) (param $file i32) (param $file-len i32) (result i32)
      (if (call $misbehaves (local.get $name) (local.get $name-len)) (then (return (call $err))))
      (memory.fill (i32.const 2128) (i32.const 0) (i32.const 88))
      (call $text (i32.const 2128) (local.get $album) (local.get $album-len))
      (call $some (i32.const 2148) (i32.load (local.get $artists)) (i32.load offset=4 (local.get $artists)))
      (call $lyric-format (i32.const 2196) (local.get $album-len))
      (call $text (i32.const 2204) (local.get $file) (local.get $file-len))
      (call $list (i32.const 1)))
    (func (export "lyric-download") (param $id i32) (param $len i32) (result i32)
      (if (call $misbehaves (local.get $id) (local.get $len)) (then (return (call $err))))
      (memory.fill (i32.const 2112) (i32.const 0) (i32.const 24))
      (if (i32.ne (local.get $len) (i32.const 1)) (then
        (i32.store (i32.const 2116) (i32.const 1))
        (call $lyric-format (i32.const 2120) (local.get $len))
        (call $text (i32.const 2128) (local.get $id) (local.get $len))))
      i32.const 2112)

    (func (export "similar-lookup")
      (param i32) (param i32) (param $name i32) (param $len i32)
      (param i32) (param i32) (param i32) (param i32) (result i32)
      (local $n i32)
      (if (call $misbehaves (local.get $name) (local.get $len)) (then (return (call $err))))
      (if (i32.eq (local.get $len) (i32.const 4)) (then
        (if (i32.eq (i32.load (local.get $name)) (i32.const 0x776f6c73)) (then ;; slow
          (local.set $n (i32.const 100000000))
          (loop $l (br_if $l (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))))))
      (global.set $similar (i32.add (global.get $similar) (i32.const 1)))
      (loop $l
        (call $text (i32.add (i32.const 2128) (i32.mul (local.get $n) (i32.const 24)))
          (i32.const 2070) (i32.const 4))
        (call $text (i32.add (i32.const 2136) (i32.mul (local.get $n) (i32.const 24)))
          (local.get $name) (local.get $len))
        (i32.store (i32.add (i32.const 2144) (i32.mul (local.get $n) (i32.const 24))) (i32.const 1))
        (f32.store (i32.add (i32.const 2148) (i32.mul (local.get $n) (i32.const 24))) (f32.const 7))
        (br_if $l (i32.lt_u
          (local.tee $n (i32.add (local.get $n) (i32.const 1)))
          (global.get $similar))))
      (call $list (local.get $n)))

"#;

/// The records of the three worlds, by the names the contract gives them.
const TYPES: &str = r#"
  (type $ids (list (tuple string string)))
  (type $subreq0 (record (field "language" string) (field "two-letter-language" (option string))
    (field "kind" string) (field "name" string) (field "series-name" (option string))
    (field "production-year" (option s32)) (field "index-number" (option s32))
    (field "index-number-end" (option s32)) (field "parent-index-number" (option s32))
    (field "provider-ids" $ids) (field "run-time-ticks" (option s64))
    (field "file-name" (option string)) (field "file-size" (option u64))
    (field "file-hash" (option string)) (field "is-perfect-match" bool)))
  (export $subreq "subtitle-request" (type $subreq0))
  (type $subres0 (record (field "id" string) (field "name" string) (field "format" string)
    (field "author" (option string)) (field "comment" (option string))
    (field "community-rating" (option f32)) (field "download-count" (option u32))
    (field "frame-rate" (option f32)) (field "is-hash-match" bool) (field "is-forced" bool)
    (field "is-hearing-impaired" bool) (field "is-ai-translated" bool)
    (field "is-machine-translated" bool)))
  (export $subres "subtitle-result" (type $subres0))
  (type $subfile0 (record (field "language" string) (field "format" string)
    (field "is-forced" bool) (field "is-hearing-impaired" bool) (field "content" (list u8))))
  (export $subfile "subtitle-file" (type $subfile0))
  (type $lyrreq0 (record (field "name" string) (field "artists" (list string))
    (field "album" (option string)) (field "album-artists" (list string))
    (field "run-time-ticks" (option s64)) (field "provider-ids" $ids)
    (field "file-name" (option string))))
  (export $lyrreq "lyric-request" (type $lyrreq0))
  (type $lyrfile0 (record (field "format" string) (field "text" string)))
  (export $lyrfile "lyric-file" (type $lyrfile0))
  (type $lyrres0 (record (field "id" string) (field "title" (option string))
    (field "artist" (option string)) (field "album" (option string))
    (field "run-time-ticks" (option s64)) (field "is-synced" bool) (field "lyrics" $lyrfile)))
  (export $lyrres "lyric-result" (type $lyrres0))
  (type $simreq0 (record (field "kind" string) (field "name" string)
    (field "production-year" (option s32)) (field "provider-ids" $ids)))
  (export $simreq "similar-request" (type $simreq0))
  (type $simres0 (record (field "provider" string) (field "id" string)
    (field "score" (option f32))))
  (export $simres "similar-result" (type $simres0))
"#;

/// A plugin that is a named provider of movies and has the three worlds.
fn plugin() -> String {
    let fixture = metadata_provider_fixture(
        "88888888-8888-8888-8888-888888888888",
        WATDB,
        "Movie",
        LookupAnswer::Metadata,
    );
    let mut types = TYPES.to_owned();
    for (name, param, answer) in [
        ("subtitle-search", "\"request\" $subreq", "(list $subres)"),
        ("subtitle-download", "\"id\" string", "$subfile"),
        ("lyric-search", "\"request\" $lyrreq", "(list $lyrres)"),
        ("lyric-download", "\"id\" string", "(option $lyrfile)"),
        ("similar-lookup", "\"request\" $simreq", "(list $simres)"),
    ] {
        write!(
            types,
            "  (func ${name} (param {param}) (result (result {answer} (error string)))
    (canon lift (core func $i \"{name}\") (memory (core memory $i \"memory\"))
      (realloc (core func $i \"realloc\")) string-encoding=utf8))
  (export \"{name}\" (func ${name}))
"
        )
        .unwrap();
    }
    let mut out = fixture;
    for (before, addition) in [
        ("    ;; declared-access: ()", CORE),
        (
            "  (export \"descriptor\" (func $descriptor))",
            types.as_str(),
        ),
    ] {
        assert_eq!(out.matches(before).count(), 1, "{before}");
        out = out.replace(before, &format!("{addition}{before}"));
    }
    out
}

/// A host with the plugin `wat`.
async fn host(
    wat: &str,
    plugins: Arc<dyn PluginManager>,
    settings: WasmSettings,
) -> WasmPluginHost {
    let dir = tempfile::tempdir().expect("tmp");
    let component = wat::parse_str(wat).expect("the fixture WAT compiles");
    std::fs::write(dir.path().join("watdb.wasm"), component).expect("write the component");
    let path = dir.path().to_path_buf();
    let host = tokio::task::spawn_blocking(move || WasmPluginHost::load(&path, &settings))
        .await
        .expect("load task")
        .expect("load the plugins");
    assert_eq!(host.plugins().len(), 1, "the fixture plugin loads");
    host.set_runtime_collaborators(ferrofin_wasm::capabilities::Collaborators {
        plugins,
        ..common::armed(tokio::runtime::Handle::current())
    });
    host
}

fn enabled() -> Arc<dyn PluginManager> {
    Arc::new(EnabledStub(b"{}".to_vec()))
}

/// A search for English subtitles of the movie `name` in the file at `path`.
fn subtitles_of(name: &str, path: Option<&str>) -> SubtitleSearchRequest {
    SubtitleSearchRequest {
        item_id: Uuid::from_u128(1),
        language: "eng".to_owned(),
        two_letter_iso_language_name: Some("en".to_owned()),
        is_perfect_match: Some(true),
        is_automated: false,
        search_all_providers: None,
        content_type: SubtitleMediaType::Movie,
        name: Some(name.to_owned()),
        series_name: None,
        production_year: Some(1999),
        parent_index_number: None,
        index_number: None,
        index_number_end: None,
        provider_ids: HashMap::from([("Imdb".to_owned(), "tt1".to_owned())]),
        runtime_ticks: Some(1),
        media_path: path.map(str::to_owned),
        imdb_id: None,
        disabled_subtitle_fetchers: Vec::new(),
        subtitle_fetcher_order: Vec::new(),
    }
}

/// The plugin is told of the file but not where it is, what it finds comes under
/// its name, and an id leads back to the plugin's own. The web client writes an
/// id, a format and a provider name into its page as they are, so none of them
/// is the plugin's text.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_subtitles_are_found_and_downloaded() {
    let host = host(&plugin(), enabled(), WasmSettings::default()).await;
    let providers = host.subtitle_providers();
    assert_eq!(providers.len(), 1);
    let provider = &providers[0];
    assert_eq!(provider.name(), WATDB);
    assert!(provider.is_enabled().await);

    let media = tempfile::tempdir().expect("tmp");
    let file = media.path().join("The Film.mkv");
    std::fs::write(&file, vec![0_u8; 65_536]).expect("the media file");
    let request = subtitles_of("The Film", file.to_str());
    let found = provider.search(&request).await.expect("finds");
    assert_eq!(found.len(), 1, "`htm` is no subtitle format");
    let subtitle = &found[0];
    assert_eq!(subtitle.name.as_deref(), Some("The Film"));
    assert_eq!(subtitle.format.as_deref(), Some("srt"));
    assert_eq!(subtitle.provider_name.as_deref(), Some(WATDB));
    assert_eq!(
        subtitle.three_letter_iso_language_name.as_deref(),
        Some("eng")
    );
    assert_eq!(subtitle.author.as_deref(), Some("The Film.mkv"));
    // 65,536 zero bytes hash to their size.
    assert_eq!(subtitle.comment.as_deref(), Some("0000000000010000"));
    assert_eq!(subtitle.is_hash_match, Some(true), "is-perfect-match");

    let id = subtitle.id.as_deref().expect("an id");
    assert!(!id.contains(['<', '>', '_', '/']), "{id}");
    let file = provider.get_subtitles(id).await.expect("downloads");
    assert_eq!(file.content, MARKUP.as_bytes(), "the plugin's own id");
    assert_eq!(
        (file.language.as_str(), file.format.as_str()),
        ("eng", "srt")
    );

    // An address may hold a secret, and a file that is gone has no size.
    for path in [
        None,
        Some("https://host.example/film.mkv?key=1"),
        Some("/gone.mkv"),
    ] {
        let found = provider
            .search(&subtitles_of("x", path))
            .await
            .expect("finds");
        let name = path
            .filter(|path| path.starts_with('/'))
            .map(|_| "gone.mkv");
        assert_eq!(found[0].author.as_deref(), name);
        assert_eq!(found[0].comment, None);
    }
}

/// Only what a client may be served, and only for an id the plugin gave out.
#[tokio::test(flavor = "multi_thread")]
async fn a_subtitle_download_is_checked() {
    let settings = WasmSettings {
        write_content_mb: 0,
        ..WasmSettings::default()
    };
    let capped = host(&plugin(), enabled(), settings).await;
    let error = |provider: Arc<dyn ferrofin_traits::subtitles::SubtitleProvider>,
                 id: &'static str| async move {
        provider
            .get_subtitles(id)
            .await
            .expect_err("refused")
            .to_string()
    };
    // "PGI-" is `<b>`.
    let refused = error(capped.subtitle_providers().remove(0), "PGI-").await;
    assert!(refused.contains("0-byte cap"), "{refused}");

    let host = host(&plugin(), enabled(), WasmSettings::default()).await;
    // "eA" is `x`, whose file is `htm`.
    let refused = error(host.subtitle_providers().remove(0), "eA").await;
    assert!(refused.contains("no subtitle format"), "{refused}");
    for not_an_id in ["", "<b>", "eA==", "_w"] {
        let refused = error(host.subtitle_providers().remove(0), not_an_id).await;
        assert!(refused.contains("no such id"), "{not_an_id}: {refused}");
    }
}

fn track(name: &str, album: &str) -> LyricSearchRequest {
    LyricSearchRequest {
        song_name: Some(name.to_owned()),
        artist_names: Some(vec!["The Artist".to_owned()]),
        album_name: Some(album.to_owned()),
        media_path: Some("/music/secret folder/01.flac".to_owned()),
        ..LyricSearchRequest::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_lyrics_are_found_and_downloaded() {
    let host = host(&plugin(), enabled(), WasmSettings::default()).await;
    let providers = host.lyric_providers();
    assert_eq!(providers.len(), 1);
    let provider = &providers[0];
    assert_eq!(provider.name(), WATDB);
    assert!(provider.is_enabled().await);

    let found = provider
        .search(&track("Song", MARKUP))
        .await
        .expect("finds");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].provider_name, WATDB);
    assert_eq!(found[0].metadata.artist.as_deref(), Some("The Artist"));
    assert_eq!(found[0].metadata.is_synced, Some(false));
    assert_eq!(found[0].lyrics.text, "01.flac", "the file, not its folder");
    assert_eq!(found[0].lyrics.format, "txt");
    assert!(!found[0].id.contains(['<', '>', '_']), "{}", found[0].id);
    let lyrics = provider.get_lyrics(&found[0].id).await.expect("downloads");
    assert_eq!(lyrics.expect("lyrics").text, MARKUP, "the plugin's own id");

    // One the plugin does not have, and one it never gave out: a miss.
    for id in ["eA", "<b>"] {
        assert!(provider.get_lyrics(id).await.expect("answers").is_none());
    }
    // Nothing to download by, or named to be saved as another file: left out.
    for id in ["", "xy"] {
        let found = provider.search(&track("Song", id)).await.expect("finds");
        assert!(found.is_empty(), "{found:?}");
    }
    let refused = provider.get_lyrics("eHk").await.expect_err("refused");
    assert!(
        refused.to_string().contains("no lyrics format"),
        "{refused}"
    );
}

/// The lyrics a search shows are held to one file's size, and so is a download.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugins_lyrics_have_a_size_limit() {
    let settings = WasmSettings {
        write_content_mb: 0,
        ..WasmSettings::default()
    };
    let host = host(&plugin(), enabled(), settings).await;
    let provider = host.lyric_providers().remove(0);
    let found = provider.search(&track("Song", "one")).await.expect("finds");
    assert!(found.is_empty(), "{found:?}");
    let refused = provider.get_lyrics("PGI-").await.expect_err("refused");
    assert!(refused.to_string().contains("0-byte cap"), "{refused}");
}

/// The movie `name`.
fn seed(id: u128, name: &str) -> BaseItemEntity {
    common::item_row(Uuid::from_u128(id), name, BaseItemKind::Movie)
}

/// What [`similar_to`] gives when no title was named.
const NOTHING: [&str; 0] = [];

/// The ids of the titles named for `seed`.
async fn similar_to(
    provider: &Arc<dyn RemoteSimilarItemsProvider>,
    seed: &BaseItemEntity,
) -> Vec<String> {
    let page = provider
        .similar_items_page(seed, &HashMap::new(), &SimilarItemsQuery::default(), 1)
        .await;
    assert_eq!(page.total_pages, 1);
    for reference in &page.references {
        assert_eq!(reference.provider_name, "Tmdb");
        assert_eq!(reference.score, Some(1.0), "7 is held to 1");
    }
    page.references.into_iter().map(|r| r.provider_id).collect()
}

/// The fixture names one title more at each call, so the number tells how often
/// it was asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_view_does_not_ask_the_plugin_again() {
    let host = host(&plugin(), enabled(), WasmSettings::default()).await;
    let providers = host.similar_providers();
    assert_eq!(providers.len(), 1);
    let provider = &providers[0];
    assert_eq!(provider.name(), WATDB);
    assert!(provider.supports(BaseItemKind::Movie));
    assert!(!provider.supports(BaseItemKind::Series));
    assert!(provider.is_enabled().await);
    assert!(provider.cache_duration().await > Some(Duration::from_hours(1)));

    for _ in 0..3 {
        assert_eq!(similar_to(provider, &seed(1, "A")).await, ["A"]);
    }
    assert_eq!(similar_to(provider, &seed(2, "B")).await, ["B", "B"]);

    // Nor one whose lookup failed.
    assert_eq!(similar_to(provider, &seed(3, "down")).await, NOTHING);
    assert_eq!(similar_to(provider, &seed(3, "C")).await, NOTHING);
    assert_eq!(similar_to(provider, &seed(4, "D")).await.len(), 3);
    // Ids no server has are not kept.
    let long = "x".repeat(513);
    assert_eq!(similar_to(provider, &seed(5, &long)).await, NOTHING);
}

/// A page goes on without a slow plugin's titles, and has them the next time;
/// until they are there, no other page waits for the plugin. The clock is
/// paused, so the wait passes at once while the plugin works.
#[tokio::test(start_paused = true)]
async fn a_late_answer_is_shown_at_the_next_view() {
    let host = host(&plugin(), enabled(), WasmSettings::default()).await;
    let provider = host.similar_providers().remove(0);
    let slow = seed(1, "slow");
    assert_eq!(similar_to(&provider, &slow).await, NOTHING, "too late");
    assert_eq!(similar_to(&provider, &seed(2, "B")).await, NOTHING, "busy");

    let started = Instant::now();
    while similar_to(&provider, &slow).await != ["slow"] {
        assert!(started.elapsed() < Duration::from_secs(60), "never came");
        std::thread::sleep(Duration::from_millis(20));
        tokio::task::yield_now().await;
    }
}

/// Whatever keeps the plugin from answering is an error of its own or no result,
/// never another source's trouble, and it is back for the next search.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_plugin_fails_alone() {
    let settings = WasmSettings {
        call_timeout_secs: 1,
        ..WasmSettings::default()
    };
    let host = host(&plugin(), enabled(), settings).await;
    let subtitles = host.subtitle_providers().remove(0);
    let lyrics = host.lyric_providers().remove(0);
    let similar = host.similar_providers().remove(0);
    // Alternating with answers: three failures in a row disable a plugin.
    for (n, fault) in [(1, "down"), (2, "trap"), (3, "spin")] {
        assert!(subtitles.search(&subtitles_of(fault, None)).await.is_err());
        assert_eq!(
            subtitles
                .search(&subtitles_of("x", None))
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(lyrics.search(&track(fault, "one")).await.is_err());
        assert_eq!(lyrics.search(&track("x", "one")).await.unwrap().len(), 1);
        assert_eq!(similar_to(&similar, &seed(n, fault)).await, NOTHING);
        assert_eq!(similar_to(&similar, &seed(n + 10, "x")).await, ["x"]);
    }
}

/// A disabled plugin takes no part and is not asked. One without the worlds, and
/// one that names no provider, is no source.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_enabled_source_is_asked() {
    let off = host(
        &plugin(),
        Arc::new(DisabledStub(b"{}".to_vec())),
        WasmSettings::default(),
    )
    .await;
    let subtitles = off.subtitle_providers().remove(0);
    assert!(!subtitles.is_enabled().await);
    let found = subtitles.search(&subtitles_of("x", None)).await.unwrap();
    assert_eq!(found, []);
    assert!(subtitles.get_subtitles("PGI-").await.is_err());
    let lyrics = off.lyric_providers().remove(0);
    assert!(!lyrics.is_enabled().await);
    assert_eq!(lyrics.search(&track("x", "one")).await.unwrap(), []);
    assert!(lyrics.get_lyrics("PGI-").await.unwrap().is_none());
    let similar = off.similar_providers().remove(0);
    assert!(!similar.is_enabled().await);
    assert_eq!(similar_to(&similar, &seed(1, "x")).await, NOTHING);

    let named = metadata_provider_fixture(
        "88888888-8888-8888-8888-888888888888",
        WATDB,
        "Movie",
        LookupAnswer::Metadata,
    );
    let nameless = plugin().replace(
        "(i32.store (i32.const 1184) (i32.const 1))",
        "(i32.store (i32.const 1184) (i32.const 0))",
    );
    for wat in [named, nameless] {
        let host = host(&wat, enabled(), WasmSettings::default()).await;
        assert!(host.subtitle_providers().is_empty());
        assert!(host.lyric_providers().is_empty());
        assert!(host.similar_providers().is_empty());
    }
}
