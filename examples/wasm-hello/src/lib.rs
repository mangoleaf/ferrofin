//! The reference Ferrofin WASM plugin: greets via the host log on its task,
//! and counts the events it sees. Exists to (a) prove the `ferrofin:plugin`
//! world end-to-end with a real `cargo`-built component, (b) anchor the WIT
//! contract in CI, and (c) be the template plugin authors copy.

wit_bindgen::generate!({
    // The single source of truth for the contract — the host's WIT file.
    path: "../../crates/ferrofin-wasm/wit",
    // Every plugin has the `plugin` world. The others are optional: `identify`
    // answers the Identify dialog, and the next three are sources of subtitles,
    // lyrics and similar titles. A plugin without any sets `world: "plugin"`
    // alone.
    inline: "
        package hello:ferrofin;
        world hello {
            include ferrofin:plugin/plugin@0.6.0;
            include ferrofin:plugin/identify@0.6.0;
            include ferrofin:plugin/subtitles@0.6.0;
            include ferrofin:plugin/lyrics@0.6.0;
            include ferrofin:plugin/similar@0.6.0;
        }
    ",
    world: "hello:ferrofin/hello",
    generate_all,
});

use ferrofin::plugin::host;
use ferrofin::plugin::types::{
    Badge, BadgeCorner, CollectionChanges, CreditedPerson, HiddenDetails, HideRule, ItemBadges,
    ItemDetail, ItemQuery, ItemScope, ItemStream, ItemTags, LikeChange, LogLevel, MessageTarget,
    PageAccess, TaskContinuation, TaskTrigger, UserDataUpdate, Weekday, WeeklyTime,
};
use std::sync::atomic::{AtomicU64, Ordering};
// PluginDescriptor/TaskDescriptor/ItemSummary/MetadataRequest/MetadataResult are hoisted to
// the crate root by `generate!` (the world `use`s them), so no import.

/// Events observed since load (the host delivers only while enabled).
static EVENTS_SEEN: AtomicU64 = AtomicU64::new(0);

struct HelloPlugin;

impl Guest for HelloPlugin {
    fn descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: "3f9a2f60-88f1-4f52-b3f4-6f3a1c2d9e01".to_owned(),
            name: "Hello Ferrofin".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            description: "Reference WASM plugin: logs a greeting and counts server events."
                .to_owned(),
        }
    }

    fn default_config() -> String {
        r#"{"Greeting":"Hello from WASM","ReportUrl":""}"#.to_owned()
    }

    fn config_pages() -> Vec<ConfigPage> {
        // A real authored settings page: the canonical jellyfin-web plugin
        // page shape (data-role="page" root + inline script against the
        // ApiClient/Dashboard globals). It loads the config with
        // getPluginConfiguration, lets the admin edit the greeting, and
        // saves with updatePluginConfiguration — the full round trip.
        let id = "3f9a2f60-88f1-4f52-b3f4-6f3a1c2d9e01";
        let html = format!(
            r#"<div id="helloFerrofinConfig" data-role="page" class="page type-interior pluginConfigurationPage">
  <div data-role="content"><div class="content-primary">
    <form class="helloFerrofinForm">
      <h1>Hello Ferrofin</h1>
      <div class="inputContainer">
        <label class="inputLabel" for="helloGreeting">Greeting</label>
        <input is="emby-input" id="helloGreeting" type="text" />
        <div class="fieldDescription">Logged by the "Say hello" task.</div>
      </div>
      <div class="inputContainer">
        <label class="inputLabel" for="helloReportUrl">Report URL</label>
        <input is="emby-input" id="helloReportUrl" type="text" />
        <div class="fieldDescription">Optional endpoint the "Analyze library" task reports to.</div>
      </div>
      <button is="emby-button" type="submit" class="raised button-submit block"><span>Save</span></button>
    </form>
  </div></div>
  <script type="text/javascript">
  (function () {{
    var pluginId = '{id}';
    var page = document.querySelector('#helloFerrofinConfig');
    page.addEventListener('pageshow', function () {{
      Dashboard.showLoadingMsg();
      ApiClient.getPluginConfiguration(pluginId).then(function (config) {{
        page.querySelector('#helloGreeting').value = config.Greeting || '';
        page.querySelector('#helloReportUrl').value = config.ReportUrl || '';
        Dashboard.hideLoadingMsg();
      }}).catch(Dashboard.processErrorResponse);
    }});
    page.querySelector('.helloFerrofinForm').addEventListener('submit', function (e) {{
      e.preventDefault();
      Dashboard.showLoadingMsg();
      ApiClient.getPluginConfiguration(pluginId).then(function (config) {{
        config.Greeting = page.querySelector('#helloGreeting').value;
        config.ReportUrl = page.querySelector('#helloReportUrl').value;
        ApiClient.updatePluginConfiguration(pluginId, config).then(
          Dashboard.processPluginConfigurationUpdateResult
        ).catch(Dashboard.processErrorResponse);
      }}).catch(Dashboard.processErrorResponse);
      return false;
    }});
  }})();
  </script>
</div>
"#
        );
        vec![ConfigPage {
            name: "hello-ferrofin".to_owned(),
            content: html.into_bytes(),
            enable_in_main_menu: false,
        }]
    }

    fn declared_egress() -> Vec<String> {
        // The analyze task POSTs to a USER-CONFIGURED ReportUrl, so the
        // destination cannot be named in advance — `*` is the honest
        // declaration (the host logs it loudly at load). A plugin with
        // fixed API endpoints should list them exactly instead.
        vec!["*".to_owned()]
    }

    fn declared_access() -> Vec<String> {
        // All the host lets this plugin do beyond what every plugin may: the
        // analyze task reads the library, writes a segment and puts a link on
        // item pages, the `/hide` page hides titles there, the picks task
        // keeps a collection and tags, the `/around` page reads a poster, the
        // `/people` page lists users and what they play, the `/seen` page
        // writes a watch state and sends a message, and the `/playlist` page
        // keeps a playlist. The pages need no group for the rest, as they read
        // for whoever asks.
        [
            "library-background",
            "media-content",
            "users",
            "now-playing",
            "page-rules",
            "watch-state-write",
            "messages",
            "own-lists",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn web_access() -> Vec<WebAccessRule> {
        // The host refuses everyone else before `handle_request` runs.
        vec![WebAccessRule {
            path_prefix: "/count/reset".to_owned(),
            access: PageAccess::Administrator,
        }]
    }

    fn provider_info() -> Option<ProviderDescriptor> {
        // The reference plugin IS a (tiny) named provider: its
        // metadata_lookup recognizes one demo title, and this name is what
        // the dashboard's library-options fetcher list shows and what the
        // admin ranks among the built-in providers there.
        Some(ProviderDescriptor {
            name: "HelloDb".to_owned(),
            supported_kinds: vec!["Movie".to_owned()],
            // What remote_images offers. Without these the plugin would be in
            // no library's image fetcher list and never asked for an image.
            image_types: ["Primary", "Logo", "Banner"].map(str::to_owned).to_vec(),
        })
    }

    fn scan_targets() -> Vec<String> {
        // Not an analyzer. An analysis plugin returns the kinds it wants
        // offered ("Episode", "Audio", ...) and does its work in scan_media
        // via media_info / extract_audio / extract_frames — the host
        // decodes, the guest analyzes.
        Vec::new()
    }

    fn scan_media(_item: ItemSummary) -> Result<(), String> {
        Ok(())
    }

    fn web_transforms() -> Vec<WebTransform> {
        // The reference plugin injects nothing — client-side injection is
        // the largest trust grant a plugin has; see the WIT trust note. A
        // real UI plugin would return e.g. an index.html <script> insertion.
        Vec::new()
    }

    fn handle_request(request: PluginRequest) -> PluginResponse {
        // The plugin's own URL space (/Plugins/{id}/web/…). Reachable
        // ANONYMOUSLY, except for the pages `web_access` names.
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/hello") => {
                let greeting =
                    config_value("Greeting").unwrap_or_else(|| "Hello from WASM".to_owned());
                json_response(200, &format!("{{\"greeting\":\"{greeting}\"}}"))
            }
            // A visit counter demonstrating the KV state store.
            ("POST", "/count") => {
                let count = host::get_state("visits")
                    .and_then(|b| String::from_utf8(b).ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
                    + 1;
                if let Err(e) = host::set_state("visits", Some(count.to_string().as_bytes())) {
                    host::log(LogLevel::Warn, &format!("state write failed: {e}"));
                }
                json_response(200, &format!("{{\"visits\":{count}}}"))
            }
            // For administrators, by the rule in `web_access`.
            ("POST", "/count/reset") => {
                let _ = host::set_state("visits", None);
                json_response(204, "")
            }
            // The ids of the movies the caller may open. No check of who is
            // asking: the host holds the query to them, and refuses it when
            // nobody is signed in.
            ("GET", "/movies") => {
                match host::query_items(&ItemQuery {
                    kinds: vec!["Movie".to_owned()],
                    sort_by: Some("SortName".to_owned()),
                    ..everything()
                }) {
                    // A UUID needs no JSON escaping.
                    Ok(page) => {
                        let ids: Vec<_> =
                            page.items.iter().map(|m| format!("\"{}\"", m.id)).collect();
                        json_response(200, &format!("[{}]", ids.join(",")))
                    }
                    Err(refusal) => {
                        host::log(LogLevel::Debug, &format!("movies refused: {refusal}"));
                        json_response(403, "{\"error\":\"no access to the library\"}")
                    }
                }
            }
            // Everything the host tells about one item (`?id=…`), as text: its
            // summary, then its cast, images, chapters and file versions.
            ("GET", "/item") => {
                let id = request.query.trim_start_matches("id=").to_owned();
                match describe_item(id) {
                    Ok(text) => text_response(text),
                    Err(refusal) => {
                        host::log(LogLevel::Debug, &format!("item refused: {refusal}"));
                        json_response(404, "{\"error\":\"no such item\"}")
                    }
                }
            }
            // What surrounds one item (`?id=…`), as text.
            ("GET", "/around") => {
                let id = request.query.trim_start_matches("id=").to_owned();
                match describe_surroundings(&id) {
                    Ok(text) => text_response(text),
                    Err(refusal) => {
                        host::log(LogLevel::Debug, &format!("item refused: {refusal}"));
                        json_response(404, "{\"error\":\"no such item\"}")
                    }
                }
            }
            // Who is on the server, as text: an administrator sees everybody, a
            // user themselves.
            ("GET", "/people") => match describe_people() {
                Ok(text) => text_response(text),
                Err(refusal) => {
                    host::log(LogLevel::Debug, &format!("people refused: {refusal}"));
                    json_response(403, "{\"error\":\"sign in first\"}")
                }
            },
            // A series' episodes (`?series=…`), as text: how many the caller may
            // open, then each with its season and episode number.
            ("GET", "/episodes") => {
                let series = request.query.trim_start_matches("series=").to_owned();
                match list_episodes(series) {
                    Ok(text) => text_response(text),
                    Err(refusal) => {
                        host::log(LogLevel::Debug, &format!("episodes refused: {refusal}"));
                        json_response(403, "{\"error\":\"no access to the library\"}")
                    }
                }
            }
            // Records that the caller watched and liked an item
            // (`?id=…&on=2025-03-01`), and tells them so on their devices. The
            // host refuses an item they may not open and a day still to come.
            ("POST", "/seen") => match record_seen(&request) {
                Ok(devices) => json_response(200, &format!("{{\"devices\":{devices}}}")),
                Err(refusal) => {
                    host::log(LogLevel::Debug, &format!("not recorded: {refusal}"));
                    json_response(403, "{\"error\":\"not recorded\"}")
                }
            },
            // Hides the titles and descriptions of what the caller has not
            // watched yet of one series or film (`?id=…`), in every client they
            // use; without an id, shows it all again. The host keeps the rule
            // and applies it, so this runs once and not when they browse.
            ("POST", "/hide") => match hide_from_caller(&request) {
                Ok(()) => json_response(204, ""),
                Err(refusal) => {
                    host::log(LogLevel::Debug, &format!("not hidden: {refusal}"));
                    json_response(403, "{\"error\":\"not hidden\"}")
                }
            },
            // Keeps a playlist for the caller with the items they name
            // (`?ids=…,…`, in order). It belongs to them: they can rename, share
            // or delete it.
            ("POST", "/playlist") => match keep_playlist(&request) {
                Ok(id) => json_response(200, &format!("{{\"playlist\":\"{id}\"}}")),
                Err(refusal) => {
                    host::log(LogLevel::Debug, &format!("no playlist: {refusal}"));
                    json_response(403, "{\"error\":\"no playlist\"}")
                }
            },
            // Takes it away again, never the films in it.
            ("DELETE", "/playlist") => match drop_playlist(&request) {
                Ok(()) => json_response(204, ""),
                Err(refusal) => {
                    host::log(LogLevel::Debug, &format!("not deleted: {refusal}"));
                    json_response(403, "{\"error\":\"not deleted\"}")
                }
            },
            _ => json_response(404, "{\"error\":\"not found\"}"),
        }
    }

    fn tasks() -> Vec<TaskDescriptor> {
        vec![
            TaskDescriptor {
                id: "greet".to_owned(),
                name: "Say hello".to_owned(),
                description: "Logs the configured greeting plus the events seen so far."
                    .to_owned(),
                category: "Examples".to_owned(),
                // Once a day, until an administrator saves another schedule.
                default_triggers: vec![TaskTrigger::Interval(24 * 60)],
            },
            TaskDescriptor {
                id: "analyze".to_owned(),
                name: "Analyze library".to_owned(),
                description: "Queries movies, writes a demo intro segment on the first one, \
                              and pings the configured ReportUrl."
                    .to_owned(),
                category: "Examples".to_owned(),
                // Runs only when an administrator starts it.
                default_triggers: vec![],
            },
            TaskDescriptor {
                id: "count".to_owned(),
                name: "Count library".to_owned(),
                description: "Counts the library in steps, one kind of item each.".to_owned(),
                category: "Examples".to_owned(),
                default_triggers: vec![TaskTrigger::Weekly(WeeklyTime {
                    day: Weekday::Sunday,
                    minute: 4 * 60,
                })],
            },
            TaskDescriptor {
                id: "picks".to_owned(),
                name: "Keep the picks".to_owned(),
                description: "Keeps a collection of the three newest movies, tagged.".to_owned(),
                category: "Examples".to_owned(),
                default_triggers: vec![],
            },
        ]
    }

    fn run_task(task_id: String, cursor: Option<String>) -> Result<TaskStep, String> {
        match task_id.as_str() {
            "greet" => run_greet().map(|()| TaskStep::Done),
            "analyze" => run_analyze().map(|()| TaskStep::Done),
            "count" => run_count(cursor.as_deref()),
            "picks" => run_picks().map(|()| TaskStep::Done),
            other => Err(format!("unknown task `{other}`")),
        }
    }

    fn on_event(event_name: String, event_json: String) {
        EVENTS_SEEN.fetch_add(1, Ordering::Relaxed);
        host::log(LogLevel::Debug, &format!("saw event {event_name}"));
        // What a user did, for the end-to-end test to read back. A real sync
        // plugin would send it to its service, and catch up in a task on what
        // it missed.
        if event_name == "UserDataSaved" {
            if let Err(err) = host::set_state("last-user-data", Some(event_json.as_bytes())) {
                host::log(LogLevel::Warn, &format!("set-state failed: {err}"));
            }
        }
        // What `get-config` answers inside an event, which the end-to-end
        // test reads back.
        if let Err(err) = host::set_state("event-config", Some(host::get_config().as_bytes())) {
            host::log(LogLevel::Warn, &format!("set-state failed: {err}"));
        }
    }

    fn remote_images(request: MetadataRequest) -> Result<Vec<ImageCandidate>, String> {
        // The reference artwork source for the demo title, the best image of
        // each type first. The HOST picks by the library's settings and
        // downloads the URL (through this plugin's declared egress) — the
        // guest never touches image bytes. A real source would pick by
        // `request.language` too: a logo has text on it.
        if request.item.kind != "Movie" || !request.item.name.contains("Bunny") {
            return Ok(Vec::new());
        }
        let image = |kind: &str, file: &str, width, height| ImageCandidate {
            kind: kind.to_owned(),
            url: format!("https://peach.blender.org/wp-content/uploads/{file}"),
            width: Some(width),
            height: Some(height),
            language: None,
        };
        Ok(vec![
            image("Primary", "bbb-splash.png", 1920, 1080),
            image("Logo", "title_anouncement.jpg", 1920, 960),
            image("Banner", "title_anouncement.jpg", 1920, 960),
        ])
    }

    /// The same film for the Identify dialog. Picking the result gives the
    /// item its id, which `metadata_lookup` is then asked by.
    fn remote_search(request: SearchRequest) -> Result<Vec<SearchResult>, String> {
        let known = request
            .provider_ids
            .iter()
            .any(|(name, id)| name == "HelloDb" && id == "bbb-1");
        if !known && !request.name.to_lowercase().contains("bunny") {
            return Ok(Vec::new());
        }
        Ok(vec![SearchResult {
            name: "Big Buck Bunny".to_owned(),
            production_year: Some(2008),
            overview: Some("A big rabbit deals with three tiny bullies.".to_owned()),
            premiere_date: Some("2008-04-10".to_owned()),
            // The administrator's browser loads this, from a host
            // `declared-egress` names.
            image_url: Some(
                "https://peach.blender.org/wp-content/uploads/bbb-splash.png".to_owned(),
            ),
            provider_ids: vec![("HelloDb".to_owned(), "bbb-1".to_owned())],
        }])
    }

    /// Subtitles for the demo film, in whatever language is asked for: the id
    /// carries it to the download.
    fn subtitle_search(request: SubtitleRequest) -> Result<Vec<SubtitleResult>, String> {
        if !request.name.contains("Bunny") {
            return Ok(Vec::new());
        }
        Ok(vec![SubtitleResult {
            id: format!("bbb-1/{}", request.language),
            name: "Big Buck Bunny (2008)".to_owned(),
            format: "srt".to_owned(),
            author: Some("Hello Ferrofin".to_owned()),
            comment: request.file_name.map(|file| format!("For {file}")),
            community_rating: None,
            download_count: None,
            frame_rate: None,
            is_hash_match: false,
            is_forced: false,
            is_hearing_impaired: false,
            is_ai_translated: false,
            is_machine_translated: false,
        }])
    }

    fn subtitle_download(id: String) -> Result<SubtitleFile, String> {
        // A client sends the id back: take nothing in it for granted.
        let language = id.strip_prefix("bbb-1/").ok_or("no such subtitle")?;
        Ok(SubtitleFile {
            language: language.to_owned(),
            format: "srt".to_owned(),
            is_forced: false,
            is_hearing_impaired: false,
            content: b"1\n00:00:01,000 --> 00:00:04,000\nHello from a plugin\n".to_vec(),
        })
    }

    fn lyric_search(request: LyricRequest) -> Result<Vec<LyricResult>, String> {
        if !request.name.contains("Bunny") {
            return Ok(Vec::new());
        }
        Ok(vec![LyricResult {
            id: "bunny-song".to_owned(),
            title: Some("Bunny Song".to_owned()),
            artist: request.artists.into_iter().next(),
            album: request.album,
            run_time_ticks: request.run_time_ticks,
            is_synced: true,
            lyrics: bunny_song(),
        }])
    }

    fn lyric_download(id: String) -> Result<Option<LyricFile>, String> {
        Ok((id == "bunny-song").then(bunny_song))
    }

    /// Two films like the demo one. The host shows those the library has.
    fn similar_lookup(request: SimilarRequest) -> Result<Vec<SimilarResult>, String> {
        host::log(
            LogLevel::Info,
            &format!("asked for titles like {}", request.name),
        );
        if !request.name.contains("Bunny") {
            return Ok(Vec::new());
        }
        let title = |id: &str, score| SimilarResult {
            provider: "Tmdb".to_owned(),
            id: id.to_owned(),
            score: Some(score),
        };
        // Sintel, Tears of Steel.
        Ok(vec![title("45745", 0.9), title("133701", 0.7)])
    }

    fn metadata_lookup(
        request: MetadataRequest,
    ) -> Result<Option<MetadataResult>, String> {
        let item = request.item;
        // The reference "metadata source": recognizes one demo title, or the
        // id it gave the film before, whatever a user has named it since. Real
        // plugins would consult their database (via http-fetch) here.
        let known = item
            .provider_ids
            .iter()
            .any(|(name, id)| name == "HelloDb" && id == "bbb-1");
        if item.kind == "Movie" && (known || item.name.contains("Bunny")) {
            return Ok(Some(MetadataResult {
                overview: Some("A big rabbit deals with three tiny bullies. (Metadata \
                                contributed by the Hello Ferrofin WASM plugin.)"
                    .to_owned()),
                production_year: Some(2008),
                community_rating: Some(7.9),
                genres: vec!["Animation".to_owned(), "Short".to_owned()],
                provider_ids: vec![("HelloDb".to_owned(), "bbb-1".to_owned())],
                // The scan folds this answer at HelloDb's rank in the
                // library's fetcher order: ranked first it wins these fields,
                // ranked after TheMovieDb it fills its gaps. Text is best
                // given in the library's language.
                tagline: Some(match request.language.as_str() {
                    "de" => "Ein großer Hase, drei Rüpel.".to_owned(),
                    _ => "A big bunny, three bullies.".to_owned(),
                }),
                studios: vec!["Blender Foundation".to_owned()],
                tags: vec![],
                official_rating: None,
                end_date: None,
                name: Some("Big Buck Bunny".to_owned()),
                original_title: Some("Project Peach".to_owned()),
                sort_name: None,
                premiere_date: Some("2008-04-10".to_owned()),
                critic_rating: None,
                people: vec![
                    CreditedPerson {
                        name: "Sacha Goedegebure".to_owned(),
                        role: None,
                        kind: "Director".to_owned(),
                        provider_ids: vec![("HelloDb".to_owned(), "sacha".to_owned())],
                        image_url: None,
                    },
                    CreditedPerson {
                        name: "The Bunny".to_owned(),
                        role: Some("Big Buck Bunny".to_owned()),
                        kind: "Actor".to_owned(),
                        provider_ids: vec![],
                        // The server downloads this itself, and only from a host
                        // `declared-egress` names.
                        image_url: Some(
                            "https://peach.blender.org/wp-content/uploads/bbb-splash.png"
                                .to_owned(),
                        ),
                    },
                ],
            }));
        }
        Ok(None)
    }
}

fn run_greet() -> Result<(), String> {
    // The admin-edited config arrives as JSON; read the greeting without
    // pulling a JSON dependency into the reference plugin.
    let greeting = config_value("Greeting").unwrap_or_else(|| "Hello from WASM".to_owned());
    host::log(
        LogLevel::Info,
        &format!(
            "{greeting} (events seen since load: {})",
            EVENTS_SEEN.load(Ordering::Relaxed)
        ),
    );
    Ok(())
}

/// A task in steps: each has the time of one call, the dashboard shows how far
/// it is and can stop it in between. A real one would do a page of items, or
/// one download, per step. The cursor holds the kinds counted and the items so
/// far, as `2 140`.
fn run_count(cursor: Option<&str>) -> Result<TaskStep, String> {
    const KINDS: [&str; 4] = ["Movie", "Series", "Episode", "Audio"];
    let (counted, items) = match cursor {
        None => (0, 0),
        Some(cursor) => cursor
            .split_once(' ')
            .and_then(|(kinds, items)| Some((kinds.parse().ok()?, items.parse().ok()?)))
            .ok_or("not a cursor of this task")?,
    };
    let Some(kind) = KINDS.get(counted) else {
        host::log(LogLevel::Info, &format!("counted {items} item(s)"));
        host::set_state("item-count", Some(items.to_string().as_bytes()))?;
        return Ok(TaskStep::Done);
    };
    let page = host::query_items(&ItemQuery {
        kinds: vec![(*kind).to_owned()],
        limit: Some(1),
        count_total: true,
        ..everything()
    })?;
    let items = items + page.total.unwrap_or_default();
    let counted = counted + 1;
    Ok(TaskStep::More(TaskContinuation {
        percent: counted as f32 / KINDS.len() as f32 * 100.0,
        cursor: format!("{counted} {items}"),
    }))
}

/// The E2 capability demo: read the library (query-items), persist a result
/// (write-media-segments), and report out (http-fetch).
fn run_analyze() -> Result<(), String> {
    use ferrofin::plugin::types::{HttpRequest, ItemLink, MediaSegment};

    // A link on the page of every movie with this plugin's own id. The host
    // saves it and fills the id in, so once is enough: setting it here again
    // only replaces it with the same.
    host::set_item_links(&[ItemLink {
        name: "HelloDb".to_owned(),
        item_kinds: vec!["Movie".to_owned()],
        provider: "HelloDb".to_owned(),
        template: "https://peach.blender.org/?s={id}".to_owned(),
    }])?;

    let movies = host::query_items(&ItemQuery {
        kinds: vec!["Movie".to_owned()],
        limit: Some(10),
        sort_by: Some("DateCreated".to_owned()),
        sort_descending: true,
        ..everything()
    })?
    .items;
    host::log(LogLevel::Info, &format!("found {} movie(s)", movies.len()));

    // "Analysis": write a demo intro segment (first 30 s) on the first movie.
    if let Some(first) = movies.first() {
        host::write_media_segments(
            &first.id,
            &[MediaSegment {
                segment_type: "Intro".to_owned(),
                start_ticks: 0,
                end_ticks: 30 * 10_000_000, // 30 s in 100 ns ticks
            }],
        )?;
        host::log(
            LogLevel::Info,
            &format!("wrote a demo intro segment on `{}`", first.name),
        );
    }

    // What their files are, on their posters. The host saves these too, and
    // draws them itself. A movie in neither 4K nor HDR loses its badges.
    let ids: Vec<String> = movies.iter().map(|movie| movie.id.clone()).collect();
    let badges = host::item_details(&ids)?.into_iter().map(quality_badges);
    host::set_badges(&badges.collect::<Vec<_>>())?;

    // Report the run to the configured endpoint, when one is set.
    if let Some(url) = config_value("ReportUrl").filter(|u| !u.is_empty()) {
        let response = host::http_fetch(&HttpRequest {
            method: "POST".to_owned(),
            url,
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: Some(format!("analyzed {} movie(s)", movies.len()).into_bytes()),
        })?;
        host::log(
            LogLevel::Info,
            &format!("report delivered (status {})", response.status),
        );
    }
    Ok(())
}

/// The badges of a movie: whether any version of it is 4K, and in HDR.
fn quality_badges(movie: ItemDetail) -> ItemBadges {
    let streams = || movie.versions.iter().flat_map(|version| &version.streams);
    let has = |is: fn(&ItemStream) -> bool| streams().any(|s| s.kind == "Video" && is(s));
    let uhd = has(|video| video.width.is_some_and(|width| width >= 3800));
    let hdr = has(|video| video.video_range.as_ref().is_some_and(|range| range != "SDR"));
    // Where the web client puts no indicator.
    let badge = |text: &str| Badge { text: text.to_owned(), corner: BadgeCorner::BottomLeft };
    ItemBadges {
        badges: uhd.then(|| badge("4K")).into_iter().chain(hdr.then(|| badge("HDR"))).collect(),
        item_id: movie.id,
    }
}

/// Keeps a collection of the plugin's own, newest movie first, and a tag on the
/// movies in it. Whoever deletes the collection has said no to it, so it is not
/// made again.
fn run_picks() -> Result<(), String> {
    const SORTED_FIRST: &str = "0 Hello picks";
    // A plain orange PNG.
    const POSTER: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x02\x00\x00\x00\x03\x08\x02\x00\x00\
    \x006\x88I\xd6\x00\x00\x00\x10IDATx\xdac\xf8\xbf\x94\x01\x88\x18P(\x00mk\x09\xd9(\
    \xf8\\\xd9\x00\x00\x00\x00IEND\xaeB`\x82";
    let newest = host::query_items(&ItemQuery {
        kinds: vec!["Movie".to_owned()],
        limit: Some(3),
        sort_by: Some("DateCreated".to_owned()),
        sort_descending: true,
        ..everything()
    })?;
    let picks: Vec<String> = newest.items.into_iter().map(|movie| movie.id).collect();

    // Empty once a user deleted the collection: it is not made again.
    let kept = host::get_state("picks").and_then(|id| String::from_utf8(id).ok());
    let created = kept.is_none() && !picks.is_empty();
    let mut tagged: Vec<String> = host::get_state("tagged")
        .and_then(|ids| String::from_utf8(ids).ok())
        .map(|ids| ids.lines().map(str::to_owned).collect())
        .unwrap_or_default();
    let collection = match kept {
        None if created => Some(host::create_collection("Hello picks", &[])?),
        kept => kept.filter(|id| !id.is_empty()),
    };
    let picks = if let Some(collection) = collection {
        host::set_state("picks", Some(collection.as_bytes()))?;
        let changes = CollectionChanges {
            name: None,
            sort_name: Some(SORTED_FIRST.to_owned()),
            overview: Some("The newest movies.".to_owned()),
            item_ids: Some(picks.clone()),
            // Once: whoever gives it another poster keeps that.
            image: created.then(|| POSTER.to_vec()),
        };
        match host::update_own_collection(&collection, &changes) {
            // Nothing to show: it goes, and comes back with the next movie.
            Ok(()) if picks.is_empty() => {
                host::delete_own_list(&collection)?;
                host::set_state("picks", None)?;
                picks
            }
            Ok(()) => picks,
            Err(gone) if gone.starts_with("gone") => {
                host::delete_own_list(&collection)?;
                host::set_state("picks", Some(b""))?;
                Vec::new()
            }
            Err(refusal) => return Err(refusal),
        }
    } else {
        Vec::new()
    };

    // The tag goes on the new picks and off the former ones: one the plugin did
    // not add stays.
    for pick in &picks {
        if !tagged.contains(pick) {
            tagged.push(pick.clone());
        }
    }
    host::set_state("tagged", Some(tagged.join("\n").as_bytes()))?;
    let wanted: Vec<ItemTags> = tagged
        .iter()
        .map(|id| ItemTags {
            item_id: id.clone(),
            tags: if picks.contains(id) { vec!["Hello pick".to_owned()] } else { Vec::new() },
        })
        .collect();
    if (host::set_own_tags(&wanted)? as usize) < wanted.len() {
        return Err("no time left for every tag: the next run goes on".to_owned());
    }
    host::set_state("tagged", Some(picks.join("\n").as_bytes()))?;

    if created {
        for pick in &picks {
            // Only so many an hour, and nothing here waits for one.
            if let Err(refusal) = host::refresh_item(pick) {
                host::log(LogLevel::Warn, &format!("no refresh: {refusal}"));
            }
        }
        host::log_activity("Made a collection", "Hello picks holds the newest movies.")?;
    }
    Ok(())
}

/// Builds a JSON `plugin-response` (the host caps body sizes).
fn json_response(status: u16, body: &str) -> PluginResponse {
    PluginResponse {
        status,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.as_bytes().to_vec(),
    }
}

/// A plain text `plugin-response`.
fn text_response(text: String) -> PluginResponse {
    PluginResponse {
        status: 200,
        headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
        body: text.into_bytes(),
    }
}

/// One item's summary and details. No check of who is asking: an item the
/// caller may not open answers as one that does not exist.
fn describe_item(id: String) -> Result<String, String> {
    let details = host::item_details(std::slice::from_ref(&id))?;
    let summaries = host::query_items(&ItemQuery {
        ids: vec![id],
        ..everything()
    })?
    .items;
    Ok(format!("{summaries:#?}\n{details:#?}"))
}

/// An item's segments and lyrics, the collections and playlists it is in with
/// what they hold, what is similar to it, its poster's size and the libraries:
/// all as whoever asks may see them.
fn describe_surroundings(id: &str) -> Result<String, String> {
    let names = |items: &[ItemSummary]| {
        let names: Vec<_> = items.iter().map(|item| item.name.as_str()).collect();
        names.join(", ")
    };
    let everyone = ItemScope::Server;
    let mut text = String::new();
    for segment in host::item_segments(id)? {
        let (from, to) = (segment.start_ticks, segment.end_ticks);
        text.push_str(&format!("{} {from}-{to}\n", segment.segment_type));
    }
    for line in host::item_lyrics(id)? {
        text.push_str(&format!("{:?} {}\n", line.start_ticks, line.text));
    }
    let containers = host::item_containers(id, &everyone, 0, 100)?;
    text.push_str(&format!("in {:?}\n", containers.total));
    for container in containers.items {
        let held = host::container_items(&container.id, &everyone, 0, 100)?;
        let total = held.total;
        let held = names(&held.items);
        text.push_str(&format!("{} {total:?}: {held}\n", container.name));
    }
    let similar = host::similar_items(id, &everyone, 10)?;
    text.push_str(&format!("similar: {}\n", names(&similar)));
    for library in host::libraries(&everyone)? {
        let kind = library.collection_type;
        text.push_str(&format!("library {} {kind:?}\n", library.name));
    }
    match host::item_image(id, "Primary", 0, 300) {
        Ok(jpeg) => text.push_str(&format!("poster {:02x?}\n", &jpeg[..3])),
        Err(missing) => text.push_str(&format!("{missing}\n")),
    }
    Ok(text)
}

/// What the person asking may not open, the users, and what is playing. The
/// host decides who is told of whom.
fn describe_people() -> Result<String, String> {
    let limits = host::caller_limits()?;
    let mut text = format!(
        "limits: libraries {}, rating {:?}, sub-rating {:?}, unrated {:?}, tags {}\n",
        limits.libraries_limited,
        limits.max_parental_rating,
        limits.max_parental_sub_rating,
        limits.blocks_unrated,
        limits.tags_limited
    );
    for user in host::users()? {
        let (admin, disabled) = (user.is_administrator, user.is_disabled);
        text.push_str(&format!("user {} admin {admin} disabled {disabled}\n", user.name));
    }
    for playing in host::now_playing()? {
        let nobody = String::new();
        text.push_str(&format!(
            "{} plays {} on {} at {:?} paused {} converted {}\n",
            playing.user_name.as_ref().unwrap_or(&nobody),
            playing.item_name.as_deref().unwrap_or("something else"),
            playing.client,
            playing.position_ticks,
            playing.is_paused,
            playing.is_transcoding
        ));
    }
    Ok(text)
}

/// Records a watched item for whoever asks, and returns how many of their
/// devices were told.
fn record_seen(request: &PluginRequest) -> Result<u32, String> {
    let user = request.user_id.clone().ok_or("no user asks")?;
    let field = |name: &str| {
        let mut pairs = request.query.split('&').filter_map(|pair| pair.split_once('='));
        pairs.find(|(key, _)| *key == name).map(|(_, value)| value.to_owned())
    };
    let item = field("id").ok_or("no id")?;
    // Nothing is worked out from `played`: the date and the count go with it.
    let update = UserDataUpdate {
        played: Some(true),
        favorite: None,
        playback_position_ticks: Some(0),
        last_played_date: field("on"),
        play_count: Some(1),
        likes: Some(LikeChange::Like),
    };
    host::set_user_data(&user, &item, &update)?;
    host::send_message(&MessageTarget::User(user), "Recorded", "It is marked as watched", 5)
}

/// Hides what the query names from whoever asks. A plugin has one list of rules
/// per person, and each call replaces it.
fn hide_from_caller(request: &PluginRequest) -> Result<(), String> {
    let user = request.user_id.as_deref().ok_or("no user asks")?;
    let named = request.query.strip_prefix("id=").map(|id| HideRule {
        item_id: id.to_owned(),
        hide: HiddenDetails::all(),
    });
    host::set_hidden_details(user, named.as_slice())
}

/// Keeps one playlist per person: made at first, then given the new items.
fn keep_playlist(request: &PluginRequest) -> Result<String, String> {
    let user = request.user_id.as_deref().ok_or("no user asks")?;
    let ids = request.query.strip_prefix("ids=").ok_or("no ids")?;
    let ids: Vec<String> = ids.split(',').map(str::to_owned).collect();
    let key = format!("playlist-{user}");
    if let Some(kept) = host::get_state(&key).and_then(|id| String::from_utf8(id).ok()) {
        match host::update_playlist(&kept, None, Some(&ids)) {
            Ok(()) => return Ok(kept),
            // They deleted it, and now ask for it again.
            Err(gone) if gone.starts_with("gone") => host::delete_own_list(&kept)?,
            Err(refusal) => return Err(refusal),
        }
    }
    let made = host::create_playlist(user, "Hello list", &ids, false)?;
    host::set_state(&key, Some(made.as_bytes()))?;
    Ok(made)
}

/// Deletes the playlist [`keep_playlist`] made for whoever asks.
fn drop_playlist(request: &PluginRequest) -> Result<(), String> {
    let user = request.user_id.as_deref().ok_or("no user asks")?;
    let key = format!("playlist-{user}");
    let kept = host::get_state(&key).and_then(|id| String::from_utf8(id).ok());
    host::delete_own_list(&kept.ok_or("no playlist")?)?;
    host::set_state(&key, None)
}

/// A series' episodes, read page by page. The host answers and counts only
/// those the caller may open.
fn list_episodes(series: String) -> Result<String, String> {
    const PAGE: u32 = 100;
    let mut query = ItemQuery {
        kinds: vec!["Episode".to_owned()],
        parent_id: Some(series),
        recursive: true,
        sort_by: Some("SortName".to_owned()),
        limit: Some(PAGE),
        count_total: true,
        ..everything()
    };
    let mut page = host::query_items(&query)?;
    let mut text = format!("{} episodes\n", page.total.unwrap_or(0));
    // Counting checks every episode, so only the first page asks for it.
    query.count_total = false;
    while !page.items.is_empty() {
        for episode in &page.items {
            let season = episode.parent_index_number.unwrap_or(0);
            let number = episode.index_number.unwrap_or(0);
            text.push_str(&format!("S{season}E{number} {}\n", episode.name));
        }
        query.start_index += PAGE;
        page = host::query_items(&query)?;
    }
    Ok(text)
}

/// A query for everything the call may reach: in a web request, what the user
/// asking may open.
fn everything() -> ItemQuery {
    ItemQuery {
        scope: ItemScope::Server,
        kinds: vec![],
        parent_id: None,
        recursive: false,
        search_term: None,
        name: None,
        provider_ids: vec![],
        studios: vec![],
        tags: vec![],
        person: None,
        limit: None,
        start_index: 0,
        count_total: false,
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        genres: vec![],
        sort_by: None,
        sort_descending: false,
        ids: vec![],
    }
}

/// The one song this plugin knows.
fn bunny_song() -> LyricFile {
    LyricFile {
        format: "lrc".to_owned(),
        text: "[00:01.00]Hop, hop\n[00:03.00]hello from a plugin\n".to_owned(),
    }
}

/// Reads a top-level string value out of the config JSON without a JSON
/// dependency (the reference plugin stays a single small file).
fn config_value(key: &str) -> Option<String> {
    let config = host::get_config();
    let marker = format!("\"{key}\":\"");
    config
        .split_once(marker.as_str())
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(v, _)| v.to_owned())
}

export!(HelloPlugin);
