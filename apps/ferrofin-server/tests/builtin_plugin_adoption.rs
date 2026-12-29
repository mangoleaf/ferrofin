//! The adopted settings of the plugins with a Jellyfin counterpart (gl-1574,
//! gl-1935), end to end through the composition root: a Jellyfin data
//! directory's `plugins/configurations/<assembly>.xml` is that plugin's
//! configuration once the server has wired itself.
//!
//! An integration test because the wiring lives in `build_app_state`: the
//! import's own tests pass it the paths and the plugin list, so dropping the
//! call, or handing it the wrong directory or list, would leave them all green.

use ferrofin_providers::builtin_plugins::TMDB;
use ferrofin_server::config::Config;
use ferrofin_server::state::{WiredApp, build_app_state};
use uuid::Uuid;

/// A stock Jellyfin 12.4 TMDb document, with missing episodes turned on.
const TMDB_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <TmdbApiKey />
  <ImportMissingEpisodes>true</ImportMissingEpisodes>
  <EnabledMissingEpisodeLibraries />
  <MaxCastMembers>25</MaxCastMembers>
  <SimilarItemsCacheDays>90</SimilarItemsCacheDays>
</PluginConfiguration>"#;

/// A server wired over a fresh data directory whose
/// `plugins/configurations` holds `documents`, with its configuration.
async fn boot(temp: &std::path::Path, documents: &[(&str, &str)]) -> (Config, WiredApp) {
    for d in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.join(d)).expect("dir");
    }
    let config = Config::test_stub(temp);
    let configurations = config.data_dir.join("plugins").join("configurations");
    std::fs::create_dir_all(&configurations).expect("dir");
    for (name, xml) in documents {
        std::fs::write(configurations.join(name), xml).expect("write");
    }
    let db = ferrofin_db::test_support::file_db(&config.database_path()).await;
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: std::path::PathBuf::from("ffmpeg"),
        ffprobe: std::path::PathBuf::from("ffprobe"),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .expect("wire app state");
    (config, wired)
}

/// The configuration the plugin `id` serves once wired.
async fn configuration(wired: &WiredApp, id: Uuid) -> serde_json::Value {
    serde_json::from_slice(
        &wired
            .state
            .plugins
            .get_plugin_configuration(id)
            .await
            .expect("config"),
    )
    .expect("json")
}

#[tokio::test]
async fn an_adopted_tmdb_document_is_the_plugins_configuration_at_boot() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (config, wired) = boot(temp.path(), &[(TMDB.configuration_file_name, TMDB_XML)]).await;

    let stored = configuration(&wired, TMDB.id).await;
    assert_eq!(stored["ImportMissingEpisodes"], true);
    assert_eq!(stored["MaxCastMembers"], 25);
    assert_eq!(
        stored["IncludeAdult"], false,
        "a member left out keeps its default"
    );
    assert!(
        config
            .config_dir
            .join("plugins")
            .join(TMDB.id.to_string())
            .join("config.json")
            .is_file()
    );
}

/// `IntroSkipper.xml` as Intro Skipper `db09359` writes it (trimmed): its
/// `ExclusionList`s as `<string>` entries, enums by name, a double, a
/// `CacheFingerprints` turned off, the recap chapter pattern it saved as its
/// default, a legacy `ExcludeSeries` (12.0 dropped it, `f04deaa`); and
/// `12.0`'s `ScanTimeoutSeconds`, `e29a760`'s `KeepExistingAnalysis`,
/// `PreferredAudioLanguage`, `PreferAudioStreamWithMostChannels`,
/// `UseHardwareDecoding`, `UseEmbeddedChaptersForAnalysis`,
/// `UseSettledSeasonChromaprintConsensus`,
/// `SettledSeasonChromaprintConsensusEpisodes`, `AnchorRecapToColdOpen`,
/// `EnhanceChapterCredits`, the playback settings and the subtitle detection
/// settings.
const INTRO_SKIPPER_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <ExcludeSeries>Old Show</ExcludeSeries>
  <SeriesExclusions>
    <string>Late Night, Live</string>
    <string>1999</string>
  </SeriesExclusions>
  <MovieExclusions />
  <PathExclusions>
    <string>/media/tv/kids</string>
  </PathExclusions>
  <AutoDetectIntros>false</AutoDetectIntros>
  <KeepExistingAnalysis>true</KeepExistingAnalysis>
  <UseSettledSeasonChromaprintConsensus>false</UseSettledSeasonChromaprintConsensus>
  <SettledSeasonChromaprintConsensusEpisodes>6</SettledSeasonChromaprintConsensusEpisodes>
  <CacheFingerprints>false</CacheFingerprints>
  <CacheCompressionLevel>SmallestSize</CacheCompressionLevel>
  <UseHardwareDecoding>true</UseHardwareDecoding>
  <EnhanceChapterCredits>true</EnhanceChapterCredits>
  <UseEmbeddedChaptersForAnalysis>true</UseEmbeddedChaptersForAnalysis>
  <EnableSubtitleRecapDetection>true</EnableSubtitleRecapDetection>
  <EnableSubtitlePreviewDetection>false</EnableSubtitlePreviewDetection>
  <SubtitleRecapPattern>\bpreviously\s+on|^\W*zuvor\s+bei</SubtitleRecapPattern>
  <SubtitleLanguages>ger, eng</SubtitleLanguages>
  <ChapterAnalyzerRecapPattern>(^|\s)(Re?cap|Sum{1,2}ary|Prev(ious(ly)?)?|(Last|Earlier)(\s\w+)?|Catch[ -]up)(?![\s:]+End)(\s|:|$)</ChapterAnalyzerRecapPattern>
  <MaximumIntroDuration>90</MaximumIntroDuration>
  <EndSnapThreshold>1.5</EndSnapThreshold>
  <ProcessPriority>Idle</ProcessPriority>
  <PreferredAudioLanguage>jpn</PreferredAudioLanguage>
  <PreferAudioStreamWithMostChannels>false</PreferAudioStreamWithMostChannels>
  <AnchorRecapToColdOpen>true</AnchorRecapToColdOpen>
  <CreditsEndOffset>1.5</CreditsEndOffset>
  <IncludeCreditsEndOffsetWhenSnapping>true</IncludeCreditsEndOffsetWhenSnapping>
  <IntroStartOffset>5</IntroStartOffset>
  <CreditsStartOffset>2</CreditsStartOffset>
  <IncludeIntroStartOffsetWhenSnapping>true</IncludeIntroStartOffsetWhenSnapping>
  <AutoSkipIntro>true</AutoSkipIntro>
  <AutoSkipCredits>true</AutoSkipCredits>
  <SkipButtonVisibleSeconds>10</SkipButtonVisibleSeconds>
  <ScanTimeoutSeconds>900</ScanTimeoutSeconds>
</PluginConfiguration>"#;

/// The keyframe credits analyzer's opt-out across releases (12.0 PR 907): a
/// 12.0 document's `UseLegacyBlackFrameAnalyzer` is adopted, and 10.11's
/// `UseAlternativeBlackFrameAnalyzer` is not carried over, whatever it says
/// (upstream renamed it and `0f6869b` stopped mapping it), so an install
/// adopted from 10.11 runs the keyframe analyzer, the 12.0 default.
#[tokio::test]
async fn the_intro_skipper_analyzer_choice_is_adopted_under_its_12_0_name() {
    let document = |member: &str| {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  {member}
</PluginConfiguration>"#
        )
    };
    for (member, legacy) in [
        (
            "<UseLegacyBlackFrameAnalyzer>true</UseLegacyBlackFrameAnalyzer>",
            true,
        ),
        (
            "<UseAlternativeBlackFrameAnalyzer>false</UseAlternativeBlackFrameAnalyzer>",
            false,
        ),
        (
            "<UseAlternativeBlackFrameAnalyzer>true</UseAlternativeBlackFrameAnalyzer>",
            false,
        ),
    ] {
        let temp = tempfile::tempdir().expect("temp dir");
        let xml = document(member);
        let (_config, wired) = boot(temp.path(), &[("IntroSkipper.xml", &xml)]).await;
        let intro = configuration(&wired, ferrofin_extensions::intro_skipper::EXTENSION_ID).await;
        assert_eq!(intro["UseLegacyBlackFrameAnalyzer"], legacy, "{member}");
        assert!(
            intro.get("UseAlternativeBlackFrameAnalyzer").is_none(),
            "{member}"
        );
    }
}

/// Intro Skipper's settings are `12.0`'s (gl-2131, B22), against what
/// Intro Skipper `12.0.8.0` on `jellyfin/jellyfin:12.4` serves from
/// `GET /Plugins/{id}/Configuration`: its defaults
/// (`testdata/IntroSkipper.defaults.json`), and, once every setting was saved
/// away from its default, the `IntroSkipper.xml` it wrote
/// (`testdata/IntroSkipper.xml`) adopted as what it served for it
/// (`testdata/IntroSkipper.json`). `KeepExistingAnalysis` (`c92605a`, after
/// `12.0.8.0`) keeps its default, and `FileTransformationPluginEnabled`, which
/// the plugin sets itself, is on: File Transformation is compiled in.
#[tokio::test]
async fn intro_skipper_settings_are_12_0s_defaults_and_adopt_every_12_0_setting() {
    use ferrofin_extensions::intro_skipper::EXTENSION_ID;

    // .NET writes a whole double without its fraction (`5`, Ferrofin `5.0`).
    fn numbers_as_f64(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Number(n) => n.as_f64().expect("a number").into(),
            serde_json::Value::Object(members) => members
                .into_iter()
                .map(|(k, v)| (k, numbers_as_f64(v)))
                .collect(),
            other => other,
        }
    }
    let theirs = |json: &str| {
        let mut theirs: serde_json::Value = serde_json::from_str(json).expect("json");
        theirs["FileTransformationPluginEnabled"] = true.into();
        theirs["KeepExistingAnalysis"] = false.into();
        numbers_as_f64(theirs)
    };

    let temp = tempfile::tempdir().expect("temp dir");
    let (_config, wired) = boot(temp.path(), &[]).await;
    assert_eq!(
        numbers_as_f64(configuration(&wired, EXTENSION_ID).await),
        theirs(include_str!(
            "../src/export_cmd/testdata/IntroSkipper.defaults.json"
        ))
    );

    let temp = tempfile::tempdir().expect("temp dir");
    let document = include_str!("../src/export_cmd/testdata/IntroSkipper.xml");
    let (_config, wired) = boot(temp.path(), &[("IntroSkipper.xml", document)]).await;
    assert_eq!(
        numbers_as_f64(configuration(&wired, EXTENSION_ID).await),
        theirs(include_str!("../src/export_cmd/testdata/IntroSkipper.json"))
    );
}

/// Settings Ferrofin's `10.11` port saved are served in `12.0`'s shape
/// (gl-2131): the settings `12.0` removed are left out, as `XmlSerializer`
/// skips them, every `12.0` setting the file lacks is at its default (D6: the
/// keyframe analyzer), and the saved ones are kept. The file is left as it is
/// until the next save.
#[tokio::test]
async fn intro_skipper_settings_the_10_11_port_saved_read_in_the_12_0_shape() {
    use ferrofin_extensions::intro_skipper::{EXTENSION_ID, REMOVED_SETTINGS};

    let temp = tempfile::tempdir().expect("temp dir");
    let dir = temp
        .path()
        .join("config")
        .join("plugins")
        .join(EXTENSION_ID.to_string());
    std::fs::create_dir_all(&dir).expect("dir");
    let saved = r#"{"SeriesExclusions":["Old Show"],"CacheFingerprints":false,"ExcludeSeries":"Old Show","UseAlternativeBlackFrameAnalyzer":true,"MaximumIntroDuration":90}"#;
    std::fs::write(dir.join("config.json"), saved).expect("write");

    let (_config, wired) = boot(temp.path(), &[]).await;
    let intro = configuration(&wired, EXTENSION_ID).await;

    let defaults: serde_json::Value = serde_json::from_slice(
        &ferrofin_extensions::builtin_extensions()
            .iter()
            .find(|e| e.id() == EXTENSION_ID)
            .expect("registered")
            .default_config(),
    )
    .expect("json");
    let keys = |v: &serde_json::Value| {
        v.as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(keys(&intro), keys(&defaults));
    for setting in REMOVED_SETTINGS {
        assert!(intro.get(setting).is_none(), "{setting}");
    }
    assert_eq!(intro["SeriesExclusions"], serde_json::json!(["Old Show"]));
    assert_eq!(intro["MaximumIntroDuration"], 90);
    assert_eq!(intro["UseLegacyBlackFrameAnalyzer"], false);
    assert_eq!(intro["ScanTimeoutSeconds"], 300);
    assert_eq!(intro["UseSettledSeasonChromaprintConsensus"], true);
    assert_eq!(
        std::fs::read_to_string(dir.join("config.json")).expect("read"),
        saved
    );
}

/// `Jellyfin.Plugin.MergeVersions.xml` as Merge Versions `e6f58d6` writes it.
const MERGE_VERSIONS_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <LocationsExcluded>
    <string>/media/movies/kept-apart</string>
  </LocationsExcluded>
</PluginConfiguration>"#;

/// `Jellyfin.Plugin.FileTransformation.xml` as File Transformation `f4f01c3`
/// writes it, with one transformation from its settings page.
const FILE_TRANSFORMATION_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <DebugLoggingState>Enabled</DebugLoggingState>
  <Transformations>
    <PluginDefinedTransformation>
      <Id>0f8fad5b-d9cb-469f-a165-70867728950e</Id>
      <FilenamePattern>index.html</FilenamePattern>
      <SearchText>&lt;title&gt;Jellyfin</SearchText>
      <ReplaceText>&lt;title&gt;Basement</ReplaceText>
    </PluginDefinedTransformation>
  </Transformations>
</PluginConfiguration>"#;

/// `Jellyfin.Plugin.OpenSubtitles.xml` as OpenSubtitles `23d00cb` writes it
/// after a refused sign-in. `CredentialsInvalid` is not imported (the first
/// login finds a refused account again), and Ferrofin's `ApiKey` has no
/// upstream member.
const OPENSUBTITLES_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <Username>basement</Username>
  <Password>hunter2</Password>
  <CredentialsInvalid>true</CredentialsInvalid>
</PluginConfiguration>"#;

#[tokio::test]
#[allow(clippy::too_many_lines)] // one assertion per adopted setting, plugin by plugin
async fn the_compiled_in_counterparts_documents_are_their_configuration_at_boot() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (_config, wired) = boot(
        temp.path(),
        &[
            ("IntroSkipper.xml", INTRO_SKIPPER_XML),
            ("Jellyfin.Plugin.MergeVersions.xml", MERGE_VERSIONS_XML),
            (
                "Jellyfin.Plugin.FileTransformation.xml",
                FILE_TRANSFORMATION_XML,
            ),
            ("Jellyfin.Plugin.OpenSubtitles.xml", OPENSUBTITLES_XML),
        ],
    )
    .await;

    let intro = configuration(&wired, ferrofin_extensions::intro_skipper::EXTENSION_ID).await;
    assert_eq!(
        intro["SeriesExclusions"],
        serde_json::json!(["Late Night, Live", "1999"])
    );
    assert_eq!(intro["MovieExclusions"], serde_json::json!([]));
    assert!(intro.get("ExcludeSeries").is_none(), "{intro}");
    assert_eq!(
        intro["PathExclusions"],
        serde_json::json!(["/media/tv/kids"])
    );
    assert_eq!(intro["AutoDetectIntros"], false);
    assert_eq!(intro["KeepExistingAnalysis"], true);
    assert_eq!(intro["CacheCompressionLevel"], "SmallestSize");
    assert_eq!(intro["UseHardwareDecoding"], true);
    assert_eq!(intro["EnhanceChapterCredits"], true);
    assert_eq!(intro["UseEmbeddedChaptersForAnalysis"], true);
    assert_eq!(intro["EnableSubtitleRecapDetection"], true);
    assert_eq!(intro["EnableSubtitlePreviewDetection"], false);
    assert_eq!(
        intro["SubtitleRecapPattern"],
        r"\bpreviously\s+on|^\W*zuvor\s+bei"
    );
    assert_eq!(intro["SubtitleLanguages"], "ger, eng");
    assert!(
        intro["SubtitlePreviewPattern"]
            .as_str()
            .is_some_and(|p| p.ends_with(r"next\s+time\b")),
        "a member left out keeps its default: {}",
        intro["SubtitlePreviewPattern"]
    );
    // The old default reads as 12.0's, as upstream's `UpgradeLegacyDefaults`.
    assert!(
        intro["ChapterAnalyzerRecapPattern"]
            .as_str()
            .is_some_and(|p| p.starts_with(r"(^|[-\u2013\u2014|:.()\[\]])\s*(Recap")),
        "{}",
        intro["ChapterAnalyzerRecapPattern"]
    );
    assert_eq!(intro["MaximumIntroDuration"], 90);
    assert_eq!(intro["EndSnapThreshold"], 1.5);
    assert_eq!(intro["ProcessPriority"], "Idle");
    assert_eq!(intro["PreferredAudioLanguage"], "jpn");
    assert_eq!(intro["PreferAudioStreamWithMostChannels"], false);
    assert_eq!(intro["UseSettledSeasonChromaprintConsensus"], false);
    assert_eq!(intro["SettledSeasonChromaprintConsensusEpisodes"], 6);
    assert_eq!(intro["AnchorRecapToColdOpen"], true);
    assert!(
        intro.get("CacheFingerprints").is_none(),
        "12.0 removed it (PR 966): fingerprints are always cached"
    );
    assert_eq!(intro["CreditsEndOffset"], 1.5);
    assert_eq!(intro["IncludeCreditsEndOffsetWhenSnapping"], true);
    assert_eq!(intro["IntroStartOffset"], 5);
    assert_eq!(intro["CreditsStartOffset"], 2.0);
    assert_eq!(intro["IncludeIntroStartOffsetWhenSnapping"], true);
    assert_eq!(intro["AutoSkipIntro"], true);
    assert_eq!(intro["AutoSkipCredits"], true);
    assert_eq!(intro["SkipButtonVisibleSeconds"], 10);
    assert_eq!(intro["ScanTimeoutSeconds"], 900);
    assert_eq!(
        intro["ScanCredits"], true,
        "a member left out keeps its default"
    );

    let merge = configuration(&wired, ferrofin_extensions::merge_versions::EXTENSION_ID).await;
    assert_eq!(
        merge["LocationsExcluded"],
        serde_json::json!(["/media/movies/kept-apart"])
    );

    let transformation = configuration(
        &wired,
        ferrofin_extensions::file_transformation::EXTENSION_ID,
    )
    .await;
    assert_eq!(
        transformation,
        serde_json::json!({
            "DebugLoggingState": "Enabled",
            "Transformations": [{
                "Id": "0f8fad5b-d9cb-469f-a165-70867728950e",
                "FilenamePattern": "index.html",
                "SearchText": "<title>Jellyfin",
                "ReplaceText": "<title>Basement"
            }]
        })
    );

    let subtitles = configuration(&wired, ferrofin_providers::opensubtitles::PLUGIN_ID).await;
    assert_eq!(
        subtitles,
        serde_json::json!({
            "ApiKey": "",
            "Username": "basement",
            "Password": "hunter2",
            "CredentialsInvalid": false
        })
    );
}

/// B10b (gl-2109): OpenSubtitles reports upstream's id, name and version, and
/// the account and enabled flag an earlier version stored under its previous
/// id are its own at boot, ahead of the adopted Jellyfin document. The old
/// directory survives that boot, for the previous version beside it, and the
/// next boot removes it.
#[tokio::test]
async fn opensubtitles_keeps_the_settings_stored_under_its_previous_id() {
    use ferrofin_providers::opensubtitles::{LEGACY_PLUGIN_ID, PLUGIN_ID};

    let temp = tempfile::tempdir().expect("temp dir");
    let state = temp.path().join("config").join("plugins");
    let old = state.join(LEGACY_PLUGIN_ID.to_string());
    std::fs::create_dir_all(&old).expect("dir");
    std::fs::write(
        old.join("config.json"),
        r#"{"ApiKey":"","Username":"saved-in-ferrofin","Password":"pw"}"#,
    )
    .expect("write");
    std::fs::write(
        state.join("state.json"),
        serde_json::json!({ "enabled": { LEGACY_PLUGIN_ID.to_string(): false } }).to_string(),
    )
    .expect("write");
    let documents = [(
        ferrofin_providers::opensubtitles::CONFIGURATION_FILE_NAME,
        OPENSUBTITLES_XML,
    )];

    let (_, wired) = boot(temp.path(), &documents).await;
    let plugin = wired
        .state
        .plugins
        .get_plugin(PLUGIN_ID)
        .await
        .expect("plugins")
        .expect("listed under upstream's id");
    assert_eq!(
        PLUGIN_ID.to_string(),
        "4b9ed42f-5185-48b5-9803-6ff2989014c4"
    );
    assert_eq!(
        (
            plugin.name.as_str(),
            plugin.version.as_str(),
            plugin.enabled
        ),
        ("Open Subtitles", "25.0.0.0", false)
    );
    assert_eq!(
        configuration(&wired, PLUGIN_ID).await["Username"],
        "saved-in-ferrofin"
    );
    assert!(
        wired
            .state
            .plugins
            .get_plugin(LEGACY_PLUGIN_ID)
            .await
            .expect("plugins")
            .is_none()
    );
    assert!(
        old.join("config.json").is_file(),
        "the previous version reads it"
    );
    drop(wired);

    let (_, wired) = boot(temp.path(), &documents).await;
    assert!(!old.exists());
    assert_eq!(
        configuration(&wired, PLUGIN_ID).await["Username"],
        "saved-in-ferrofin"
    );
}

/// `Jellyfin.Plugin.JavaScriptInjector.xml` in the shape `XmlSerializer` writes
/// JavaScript Injector `4.2.0.0`'s `PluginConfiguration` (read off its classes,
/// not captured from a server): two scripts of the admin's, the second with
/// every flag away from its initializer and a name that reads as a bool, a
/// script another plugin registered, external URLs allowed and upstream's
/// middleware switch turned off (stored as it is, with no effect here).
const JAVASCRIPT_INJECTOR_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <CustomJavaScripts>
    <CustomJavaScriptEntry>
      <Name>Banner</Name>
      <Script>document.title = 'Basement &amp; co';</Script>
      <Src />
      <Module>false</Module>
      <Enabled>true</Enabled>
      <RequiresAuthentication>false</RequiresAuthentication>
    </CustomJavaScriptEntry>
    <CustomJavaScriptEntry>
      <Name>true</Name>
      <Script />
      <Src>https://cdn.example/widget.js</Src>
      <Module>true</Module>
      <Enabled>false</Enabled>
      <RequiresAuthentication>true</RequiresAuthentication>
    </CustomJavaScriptEntry>
  </CustomJavaScripts>
  <PluginJavaScripts>
    <PluginJavaScriptEntry>
      <Name>Enhanced</Name>
      <Script>fetch('/JellyfinEnhanced/script');</Script>
      <Src />
      <Module>false</Module>
      <Enabled>true</Enabled>
      <RequiresAuthentication>true</RequiresAuthentication>
      <Id>enhanced</Id>
      <PluginId>f69e946a-4b3c-4e9a-8f0a-8d7c1b2c3d4e</PluginId>
      <PluginName>Jellyfin Enhanced</PluginName>
      <PluginVersion>10.0.0.0</PluginVersion>
    </PluginJavaScriptEntry>
  </PluginJavaScripts>
  <DisableScriptInjectionMiddleware>true</DisableScriptInjectionMiddleware>
  <AllowExternalScriptUrls>true</AllowExternalScriptUrls>
</PluginConfiguration>"#;

/// B12 (gl-2097): an adopted JavaScript Injector document brings the admin's
/// scripts, their flags as flags, and "Allow external script URLs"; the
/// scripts other plugins registered are not imported. A second boot does not
/// import over an admin's later edit.
#[tokio::test]
async fn an_adopted_javascript_injector_document_brings_the_admins_scripts_only() {
    use ferrofin_extensions::javascript_injector::{CONFIGURATION_FILE_NAME, EXTENSION_ID};

    let temp = tempfile::tempdir().expect("temp dir");
    let (_config, wired) = boot(
        temp.path(),
        &[(CONFIGURATION_FILE_NAME, JAVASCRIPT_INJECTOR_XML)],
    )
    .await;

    let expected = serde_json::json!({
        "CustomJavaScripts": [
            {
                "Name": "Banner",
                "Script": "document.title = 'Basement & co';",
                "Src": "",
                "Module": false,
                "Enabled": true,
                "RequiresAuthentication": false
            },
            {
                "Name": "true",
                "Script": "",
                "Src": "https://cdn.example/widget.js",
                "Module": true,
                "Enabled": false,
                "RequiresAuthentication": true
            }
        ],
        "PluginJavaScripts": [],
        "DisableScriptInjectionMiddleware": true,
        "AllowExternalScriptUrls": true,
        // Ferrofin's own, which Jellyfin's document lacks: its default.
        "ReplaceJellyfinLogo": true
    });
    assert_eq!(configuration(&wired, EXTENSION_ID).await, expected);

    // The admin turns external URLs off; the next boot keeps that.
    let mut edited = expected;
    edited["AllowExternalScriptUrls"] = serde_json::json!(false);
    wired
        .state
        .plugins
        .set_plugin_configuration(EXTENSION_ID, edited.to_string().into_bytes())
        .await
        .expect("save");
    drop(wired);
    let (_config, wired) = boot(
        temp.path(),
        &[(CONFIGURATION_FILE_NAME, JAVASCRIPT_INJECTOR_XML)],
    )
    .await;
    assert_eq!(configuration(&wired, EXTENSION_ID).await, edited);
}

/// The ListenBrainz plugin as a stock 12.4 serves it once its admin saved the
/// settings page (`Jellyfin.Plugin.ListenBrainz.xml` from `jellyfin/jellyfin:12.4`):
/// the document comes across, a read adds the get-only `AlgorithmString`, and
/// the dashboard lists its two pages where Jellyfin does, the notice as
/// `text/markdown`.
#[tokio::test]
async fn an_adopted_listenbrainz_document_is_served_with_its_pages() {
    use ferrofin_providers::builtin_plugins::LISTENBRAINZ;

    let xml = include_str!("../src/export_cmd/testdata/Jellyfin.Plugin.ListenBrainz.xml");
    let temp = tempfile::tempdir().expect("temp dir");
    let (_config, wired) = boot(temp.path(), &[(LISTENBRAINZ.configuration_file_name, xml)]).await;

    assert_eq!(
        configuration(&wired, LISTENBRAINZ.id).await,
        serde_json::json!({
            "LabsServer": "https://labs.example.org",
            "Algorithm": "SessionBased75Days",
            "RateLimit": 0.25,
            "SimilarItemsCacheDays": 30,
            "AlgorithmString": "session_based_days_75_session_300_contribution_5_threshold_10_limit_100_filter_True_skip_30"
        })
    );
    let plugins = &wired.state.plugins;
    let pages: Vec<String> = plugins
        .get_configuration_pages()
        .await
        .expect("pages")
        .into_iter()
        .filter(|page| {
            ferrofin_providers::builtin_plugins::ALL
                .iter()
                .any(|p| Some(p.id) == page.plugin_id)
        })
        .map(|page| page.name)
        .collect();
    assert_eq!(
        pages,
        [
            "TMDb",
            "Studio Images",
            "OMDb",
            "MusicBrainz",
            "ListenBrainz Similarity Provider",
            "ListenBrainz Similarity ProviderNotice",
            "AudioDB"
        ]
    );
    let notice = plugins
        .get_configuration_page("listenbrainz similarity providernotice")
        .await
        .expect("lookup")
        .expect("the notice page");
    assert_eq!(notice.content_type, Some("text/markdown"));
    assert!(notice.bytes.starts_with(b"# ListenBrainz logo attribution"));
}

/// Adoption imports every bundled plugin's document, and the Debian migration
/// copies every document adoption imports, so a plugin added to either table
/// is not silently left behind.
#[test]
fn the_migration_script_copies_every_document_adoption_imports() {
    let adopted = ferrofin_server::export_cmd::plugins::adopted_documents();
    // LDAP-Auth's document also holds the uid map, which only its own import reads.
    assert!(
        !adopted
            .iter()
            .any(|d| d.id == ferrofin_extensions::ldap_auth::EXTENSION_ID)
    );
    for plugin in ferrofin_providers::builtin_plugins::ALL {
        assert!(
            adopted
                .iter()
                .any(|d| d.id == plugin.id && d.file == plugin.configuration_file_name),
            "adoption does not import {}",
            plugin.configuration_file_name
        );
    }
    let script = include_str!("../../../scripts/migrate-jellyfin.sh");
    for file in adopted.iter().map(|d| d.file) {
        assert!(
            script.contains(file),
            "scripts/migrate-jellyfin.sh does not copy {file}"
        );
    }
}

/// `/Plugins` reports each counterpart's settings file, as upstream's
/// `BasePlugin<T>.GetPluginInfo` does (`BasePluginOfT.cs:179`): the file
/// adoption imports and the export writes.
#[tokio::test]
async fn each_counterpart_reports_its_settings_file() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (_config, wired) = boot(temp.path(), &[]).await;
    let mut documents = ferrofin_server::export_cmd::plugins::adopted_documents();
    documents.push(ferrofin_core::plugin_config_adoption::AdoptedDocument::new(
        ferrofin_extensions::ldap_auth::EXTENSION_ID,
        ferrofin_extensions::ldap_auth::adoption::CONFIGURATION_FILE_NAME,
    ));
    for (id, file) in documents.iter().map(|d| (d.id, d.file)) {
        let plugin = wired
            .state
            .plugins
            .get_plugin(id)
            .await
            .expect("lookup")
            .unwrap_or_else(|| panic!("{file}: no plugin {id}"));
        assert_eq!(
            plugin.configuration_file_name.as_deref(),
            Some(file),
            "{id}"
        );
    }
}

/// `Jellyfin.Plugin.SmartLists.xml` as `XmlSerializer` writes SmartLists'
/// `PluginConfiguration` (`v12.3.1.0`) after its admin saved the settings
/// page: a weekly schedule on Fridays at 06:30, a two-hour interval, two
/// default media types, one user allowed the user page, a custom user agent
/// and backups on; the nullable `DefaultHideWhenEmpty` nil, the null strings
/// left out.
const SMART_LISTS_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <DefaultSortBy>Name</DefaultSortBy>
  <DefaultSortOrder>Descending</DefaultSortOrder>
  <DefaultListType>Playlist</DefaultListType>
  <DefaultMediaTypes>
    <string>Movie</string>
    <string>Episode</string>
  </DefaultMediaTypes>
  <DefaultMakePublic>true</DefaultMakePublic>
  <DefaultMinItems>0</DefaultMinItems>
  <DefaultHideWhenEmpty xsi:nil="true" />
  <ShowSmartListBadge>false</ShowSmartListBadge>
  <DefaultMaxItems>100</DefaultMaxItems>
  <DefaultMaxPlayTimeMinutes>0</DefaultMaxPlayTimeMinutes>
  <PlaylistNamePrefix />
  <PlaylistNameSuffix>(auto)</PlaylistNameSuffix>
  <DefaultAutoRefresh>OnAllChanges</DefaultAutoRefresh>
  <DefaultScheduleTrigger>Weekly</DefaultScheduleTrigger>
  <DefaultScheduleTime>PT6H30M</DefaultScheduleTime>
  <DefaultScheduleDayOfWeek>Friday</DefaultScheduleDayOfWeek>
  <DefaultScheduleDayOfMonth>1</DefaultScheduleDayOfMonth>
  <DefaultScheduleMonth>1</DefaultScheduleMonth>
  <DefaultScheduleInterval>PT2H</DefaultScheduleInterval>
  <ProcessingBatchSize>500</ProcessingBatchSize>
  <EnableUserPage>true</EnableUserPage>
  <AllowedUserPageUsers>
    <string>4f9e2c1a7b3d4e5f8a6b9c0d1e2f3a4b</string>
  </AllowedUserPageUsers>
  <MdbListApiKey>admins-own-key</MdbListApiKey>
  <UserAgentMode>Custom</UserAgentMode>
  <CustomUserAgent>Agent/1.0</CustomUserAgent>
  <BackupEnabled>true</BackupEnabled>
  <BackupRetentionCount>3</BackupRetentionCount>
</PluginConfiguration>"#;

/// An adopted SmartLists document is the plugin's configuration at boot,
/// each `TimeSpan` in the constant format the settings page reads and
/// writes.
#[tokio::test]
async fn an_adopted_smart_lists_document_comes_across_with_its_durations() {
    use ferrofin_extensions::smart_lists::{CONFIGURATION_FILE_NAME, EXTENSION_ID};

    let temp = tempfile::tempdir().expect("temp dir");
    let (_config, wired) = boot(temp.path(), &[(CONFIGURATION_FILE_NAME, SMART_LISTS_XML)]).await;

    assert_eq!(
        configuration(&wired, EXTENSION_ID).await,
        serde_json::json!({
            "DefaultSortBy": "Name",
            "DefaultSortOrder": "Descending",
            "DefaultListType": "Playlist",
            "DefaultMediaTypes": ["Movie", "Episode"],
            "DefaultMakePublic": true,
            "DefaultMinItems": 0,
            "DefaultHideWhenEmpty": null,
            "ShowSmartListBadge": false,
            "DefaultMaxItems": 100,
            "DefaultMaxPlayTimeMinutes": 0,
            "PlaylistNamePrefix": "",
            "PlaylistNameSuffix": "(auto)",
            "DefaultAutoRefresh": "OnAllChanges",
            "DefaultScheduleTrigger": "Weekly",
            "DefaultScheduleTime": "06:30:00",
            "DefaultScheduleDayOfWeek": "Friday",
            "DefaultScheduleDayOfMonth": 1,
            "DefaultScheduleMonth": 1,
            "DefaultScheduleInterval": "02:00:00",
            "ProcessingBatchSize": 500,
            "EnableUserPage": true,
            "AllowedUserPageUsers": ["4f9e2c1a7b3d4e5f8a6b9c0d1e2f3a4b"],
            "MdbListApiKey": "admins-own-key",
            "TraktClientId": null,
            "TmdbApiKey": null,
            "ListenBrainzUserToken": null,
            "ScrobServerUrl": null,
            "ScrobApiKey": null,
            "UserAgentMode": "Custom",
            "CustomUserAgent": "Agent/1.0",
            "ClonedUserAgent": null,
            "BackupEnabled": true,
            "BackupRetentionCount": 3,
            "BackupCustomPath": null,
        })
    );
}
