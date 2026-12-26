//! Adopting the settings of the metadata plugins Jellyfin builds in (gl-1574):
//! each `plugins/configurations/<assembly>.xml` comes across once into the
//! plugin's `config.json`, through a real plugin manager.

use std::path::Path;

use ferrofin_core::plugin_config_adoption::{AdoptedDocument, import_adopted_plugin_configs};
use ferrofin_core::{FerrofinPluginManager, RegisteredPlugin};
use ferrofin_providers::builtin_plugins::{ALL, BuiltinPlugin, MUSICBRAINZ, TMDB};
use ferrofin_traits::plugins::{PluginDescriptor, PluginManager};
use serde_json::{Value, json};

/// `Jellyfin.Plugin.Tmdb.xml` exactly as a stock Jellyfin 12.4 writes it at its
/// first start, then edited the way its settings page would: missing episodes
/// on for two libraries, a cast cap of 20, an API key of the admin's own, and
/// similar items cached for 30 days.
const TMDB_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <TmdbApiKey>admins-own-key</TmdbApiKey>
  <IncludeAdult>false</IncludeAdult>
  <ExcludeTagsSeries>false</ExcludeTagsSeries>
  <ExcludeTagsMovies>false</ExcludeTagsMovies>
  <ImportSeasonName>false</ImportSeasonName>
  <ImportUnairedEpisodes>false</ImportUnairedEpisodes>
  <ImportMissingEpisodes>true</ImportMissingEpisodes>
  <ImportSpecials>false</ImportSpecials>
  <EnabledMissingEpisodeLibraries>
    <string>4f9e2c1a7b3d4e5f8a6b9c0d1e2f3a4b</string>
    <string>0123456789abcdef0123456789abcdef</string>
  </EnabledMissingEpisodeLibraries>
  <MissingEpisodeRefreshIntervalDays>7</MissingEpisodeRefreshIntervalDays>
  <UpcomingEpisodeGracePeriodDays>7</UpcomingEpisodeGracePeriodDays>
  <MaxCastMembers>20</MaxCastMembers>
  <MaxCrewMembers>15</MaxCrewMembers>
  <HideMissingCastMembers>false</HideMissingCastMembers>
  <HideMissingCrewMembers>false</HideMissingCrewMembers>
  <SimilarItemsCacheDays>30</SimilarItemsCacheDays>
</PluginConfiguration>"#;

/// `Jellyfin.Plugin.MusicBrainz.xml` as Jellyfin 12.4 writes it, pointed at a
/// self-hosted mirror with a faster rate.
const MUSICBRAINZ_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <Server>http://musicbrainz.lan:5000</Server>
  <RateLimit>0</RateLimit>
  <ReplaceArtistName>true</ReplaceArtistName>
</PluginConfiguration>"#;

/// A plugin manager holding the bundled `plugins`, as the composition root
/// registers them.
fn manager(state_dir: &Path, plugins: &[BuiltinPlugin]) -> FerrofinPluginManager {
    let registered = plugins
        .iter()
        .map(|p| {
            RegisteredPlugin::new(
                PluginDescriptor {
                    id: p.id,
                    name: p.name.to_owned(),
                    version: "12.4.0.0".to_owned(),
                    description: p.description.to_owned(),
                    enabled: true,
                    has_image: false,
                    can_uninstall: false,
                    configuration_file_name: Some(p.configuration_file_name.to_owned()),
                },
                None,
            )
            .with_default_config(p.default_config.as_bytes().to_vec())
        })
        .collect();
    FerrofinPluginManager::new(registered, state_dir.to_owned())
}

/// A data directory's `plugins/configurations` holding `documents`, and the
/// plugin manager's state directory beside it.
struct Adopted {
    dir: tempfile::TempDir,
}

impl Adopted {
    fn new(documents: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("configurations")).unwrap();
        for (name, xml) in documents {
            std::fs::write(dir.path().join("configurations").join(name), xml).unwrap();
        }
        Self { dir }
    }

    fn configurations(&self) -> std::path::PathBuf {
        self.dir.path().join("configurations")
    }

    fn state(&self) -> std::path::PathBuf {
        self.dir.path().join("state")
    }

    async fn import(&self, plugins: &FerrofinPluginManager) {
        let adopted =
            [TMDB, MUSICBRAINZ].map(|p| AdoptedDocument::new(p.id, p.configuration_file_name));
        import_adopted_plugin_configs(&self.configurations(), &self.state(), plugins, &adopted)
            .await;
    }
}

async fn configuration(plugins: &FerrofinPluginManager, plugin: &BuiltinPlugin) -> Value {
    serde_json::from_slice(&plugins.get_plugin_configuration(plugin.id).await.unwrap()).unwrap()
}

#[tokio::test]
async fn a_stock_12_4_document_edited_by_its_admin_comes_across() {
    let adopted = Adopted::new(&[
        (TMDB.configuration_file_name, TMDB_XML),
        (MUSICBRAINZ.configuration_file_name, MUSICBRAINZ_XML),
    ]);
    let plugins = manager(&adopted.state(), &[TMDB, MUSICBRAINZ]);

    adopted.import(&plugins).await;

    let tmdb = configuration(&plugins, &TMDB).await;
    assert_eq!(tmdb["TmdbApiKey"], "admins-own-key");
    assert_eq!(tmdb["ImportMissingEpisodes"], true);
    assert_eq!(tmdb["MaxCastMembers"], 20);
    assert_eq!(
        tmdb["EnabledMissingEpisodeLibraries"],
        json!([
            "4f9e2c1a7b3d4e5f8a6b9c0d1e2f3a4b",
            "0123456789abcdef0123456789abcdef"
        ])
    );
    // Upstream leaves a null image size out; it keeps Ferrofin's default.
    assert_eq!(tmdb.get("PosterSize"), Some(&Value::Null));
    assert_eq!(tmdb["SimilarItemsCacheDays"], 30);
    let musicbrainz = configuration(&plugins, &MUSICBRAINZ).await;
    assert_eq!(
        musicbrainz,
        json!({"Server": "http://musicbrainz.lan:5000", "RateLimit": 0, "ReplaceArtistName": true})
    );
    // The documents are left as they were.
    assert_eq!(
        std::fs::read_to_string(adopted.configurations().join(TMDB.configuration_file_name))
            .unwrap(),
        TMDB_XML
    );
}

/// For each bundled plugin, a document as `XmlSerializer` writes its
/// `PluginConfiguration` with a member or two set away from the default, and the
/// configuration it must become.
fn edited_documents() -> Vec<(BuiltinPlugin, String, Value)> {
    let document = |members: &str| {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
{members}
</PluginConfiguration>"#
        )
    };
    ALL.iter()
        .map(|plugin| {
            let (members, expected) = match plugin.name {
                "TMDb" => (
                    // A size an admin chose, and a one-entry library list whose id
                    // happens to be all digits: still a string.
                    "  <PosterSize>w500</PosterSize>\n  <EnabledMissingEpisodeLibraries>\n    \
                     <string>12345678901234567890123456789012</string>\n  \
                     </EnabledMissingEpisodeLibraries>",
                    json!({"PosterSize": "w500", "EnabledMissingEpisodeLibraries": ["12345678901234567890123456789012"]}),
                ),
                "OMDb" => ("  <CastAndCrew>true</CastAndCrew>", json!({"CastAndCrew": true})),
                "MusicBrainz" => (
                    "  <Server>http://mb.lan</Server>\n  <RateLimit>3</RateLimit>",
                    json!({"Server": "http://mb.lan", "RateLimit": 3}),
                ),
                "AudioDB" => (
                    "  <ReplaceAlbumName>true</ReplaceAlbumName>",
                    json!({"ReplaceAlbumName": true}),
                ),
                "Studio Images" => (
                    "  <RepositoryUrl>https://art.example/studios</RepositoryUrl>",
                    json!({"RepositoryUrl": "https://art.example/studios"}),
                ),
                // As a stock 12.4 writes it after a save on its settings page.
                "ListenBrainz Similarity Provider" => (
                    "  <LabsServer>https://labs.example.org</LabsServer>\n  \
                     <Algorithm>SessionBased75Days</Algorithm>\n  <RateLimit>0.25</RateLimit>\n  \
                     <SimilarItemsCacheDays>30</SimilarItemsCacheDays>",
                    json!({"LabsServer": "https://labs.example.org", "Algorithm": "SessionBased75Days",
                           "RateLimit": 0.25, "SimilarItemsCacheDays": 30}),
                ),
                other => panic!("a bundled plugin with no test document: {other}"),
            };
            (*plugin, document(members), expected)
        })
        .collect()
}

#[tokio::test]
async fn every_bundled_plugins_document_comes_across() {
    let documents = edited_documents();
    let files: Vec<(&str, &str)> = documents
        .iter()
        .map(|(plugin, xml, _)| (plugin.configuration_file_name, xml.as_str()))
        .collect();
    let adopted = Adopted::new(&files);
    let plugins = manager(&adopted.state(), ALL);
    let all: Vec<_> = ALL
        .iter()
        .map(|p| AdoptedDocument::new(p.id, p.configuration_file_name))
        .collect();

    import_adopted_plugin_configs(&adopted.configurations(), &adopted.state(), &plugins, &all)
        .await;

    for (plugin, _, expected) in &documents {
        let stored = configuration(&plugins, plugin).await;
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(&stored[key], value, "{} {key}", plugin.name);
        }
    }
    let tmdb = configuration(&plugins, &TMDB).await;
    assert_eq!(
        tmdb.get("BackdropSize"),
        Some(&Value::Null),
        "a size the document leaves out stays null"
    );
}

#[tokio::test]
async fn an_empty_or_absent_list_stays_empty() {
    let adopted = Adopted::new(&[(
        TMDB.configuration_file_name,
        "<PluginConfiguration><EnabledMissingEpisodeLibraries /></PluginConfiguration>",
    )]);
    let plugins = manager(&adopted.state(), &[TMDB]);

    adopted.import(&plugins).await;

    assert_eq!(
        configuration(&plugins, &TMDB).await["EnabledMissingEpisodeLibraries"],
        json!([])
    );
    let other = Adopted::new(&[(
        TMDB.configuration_file_name,
        "<PluginConfiguration><MaxCastMembers>4</MaxCastMembers></PluginConfiguration>",
    )]);
    let plugins = manager(&other.state(), &[TMDB]);
    other.import(&plugins).await;
    assert_eq!(
        configuration(&plugins, &TMDB).await["EnabledMissingEpisodeLibraries"],
        json!([])
    );
}

#[tokio::test]
async fn a_configuration_already_there_is_never_imported_over() {
    let adopted = Adopted::new(&[(TMDB.configuration_file_name, TMDB_XML)]);
    let plugins = manager(&adopted.state(), &[TMDB]);
    plugins
        .set_plugin_configuration(TMDB.id, br#"{"MaxCastMembers":3}"#.to_vec())
        .await
        .unwrap();

    adopted.import(&plugins).await;

    let tmdb = configuration(&plugins, &TMDB).await;
    assert_eq!(tmdb["MaxCastMembers"], 3);
    assert_eq!(tmdb["ImportMissingEpisodes"], false);
}

#[tokio::test]
async fn a_second_boot_does_not_import_again() {
    let adopted = Adopted::new(&[(TMDB.configuration_file_name, TMDB_XML)]);
    let plugins = manager(&adopted.state(), &[TMDB]);
    adopted.import(&plugins).await;
    // The admin changes a setting after the swap.
    plugins
        .set_plugin_configuration(TMDB.id, br#"{"MaxCastMembers":5}"#.to_vec())
        .await
        .unwrap();

    adopted.import(&plugins).await;

    assert_eq!(configuration(&plugins, &TMDB).await["MaxCastMembers"], 5);
}

#[tokio::test]
async fn no_document_an_unreadable_one_or_no_such_plugin_imports_nothing() {
    let adopted = Adopted::new(&[(
        MUSICBRAINZ.configuration_file_name,
        "<ServerConfiguration><Server>x</Server></ServerConfiguration>",
    )]);
    // TMDb has no document; MusicBrainz's has the wrong root; OMDb's is not
    // registered at all.
    std::fs::write(
        adopted.configurations().join("Jellyfin.Plugin.Omdb.xml"),
        "<PluginConfiguration><CastAndCrew>true</CastAndCrew></PluginConfiguration>",
    )
    .unwrap();
    let plugins = manager(&adopted.state(), &[TMDB, MUSICBRAINZ]);

    adopted.import(&plugins).await;
    import_adopted_plugin_configs(
        &adopted.configurations(),
        &adopted.state(),
        &plugins,
        &[AdoptedDocument::new(
            uuid::Uuid::from_u128(1),
            "Jellyfin.Plugin.Omdb.xml",
        )],
    )
    .await;

    for id in [TMDB.id, MUSICBRAINZ.id, uuid::Uuid::from_u128(1)] {
        let file = adopted.state().join(id.to_string()).join("config.json");
        assert!(!file.exists(), "{} was written", file.display());
    }
    assert_eq!(
        configuration(&plugins, &MUSICBRAINZ).await,
        serde_json::from_str::<Value>(MUSICBRAINZ.default_config).unwrap()
    );
}

/// A plugin registered with `default_config`, under `id`.
fn manager_of(state_dir: &Path, id: uuid::Uuid, default_config: &str) -> FerrofinPluginManager {
    let registered = RegisteredPlugin::new(
        PluginDescriptor {
            id,
            name: "Example".to_owned(),
            version: "1.0.0".to_owned(),
            description: String::new(),
            enabled: true,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: None,
        },
        None,
    )
    .with_default_config(default_config.as_bytes().to_vec());
    FerrofinPluginManager::new(vec![registered], state_dir.to_owned())
}

/// File Transformation's `PluginConfiguration` (`f4f01c3`) as `XmlSerializer`
/// writes it with two transformations from its settings page: a
/// `PluginDefinedTransformation[]` whose default is empty, each entry a `Guid`
/// and three strings, two of them text that reads like a number and a bool.
const FILE_TRANSFORMATION_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <DebugLoggingState>Enabled</DebugLoggingState>
  <Transformations>
    <PluginDefinedTransformation>
      <Id>0f8fad5b-d9cb-469f-a165-70867728950e</Id>
      <FilenamePattern>index.html</FilenamePattern>
      <SearchText>1</SearchText>
      <ReplaceText>true</ReplaceText>
    </PluginDefinedTransformation>
    <PluginDefinedTransformation>
      <Id>7c9e6679-7425-40de-944b-e07fc1f90ae7</Id>
      <FilenamePattern>main\.jellyfin\.bundle\.js</FilenamePattern>
      <SearchText>007</SearchText>
      <ReplaceText />
    </PluginDefinedTransformation>
  </Transformations>
</PluginConfiguration>"#;

#[tokio::test]
async fn a_list_of_objects_with_an_empty_default_comes_across_as_text() {
    let id = uuid::Uuid::from_u128(0x5e87_cc92_571a_4d8d_8d98_d2d4_147f_9f90);
    let file = "Jellyfin.Plugin.FileTransformation.xml";
    let adopted = Adopted::new(&[(file, FILE_TRANSFORMATION_XML)]);
    let plugins = manager_of(
        &adopted.state(),
        id,
        r#"{"DebugLoggingState":"Disabled","Transformations":[]}"#,
    );

    import_adopted_plugin_configs(
        &adopted.configurations(),
        &adopted.state(),
        &plugins,
        &[AdoptedDocument::new(id, file)],
    )
    .await;

    let stored: Value =
        serde_json::from_slice(&plugins.get_plugin_configuration(id).await.unwrap()).unwrap();
    assert_eq!(
        stored,
        json!({
            "DebugLoggingState": "Enabled",
            "Transformations": [
                {
                    "Id": "0f8fad5b-d9cb-469f-a165-70867728950e",
                    "FilenamePattern": "index.html",
                    "SearchText": "1",
                    "ReplaceText": "true"
                },
                {
                    "Id": "7c9e6679-7425-40de-944b-e07fc1f90ae7",
                    "FilenamePattern": "main\\.jellyfin\\.bundle\\.js",
                    "SearchText": "007",
                    "ReplaceText": ""
                }
            ]
        })
    );
}

#[tokio::test]
async fn a_single_object_entry_is_still_a_list() {
    let id = uuid::Uuid::from_u128(2);
    let xml = "<PluginConfiguration><Transformations><PluginDefinedTransformation>\
               <Id>0f8fad5b-d9cb-469f-a165-70867728950e</Id><FilenamePattern>a</FilenamePattern>\
               <SearchText>b</SearchText><ReplaceText>c</ReplaceText>\
               </PluginDefinedTransformation></Transformations></PluginConfiguration>";
    let adopted = Adopted::new(&[("Example.xml", xml)]);
    let plugins = manager_of(&adopted.state(), id, r#"{"Transformations":[]}"#);

    import_adopted_plugin_configs(
        &adopted.configurations(),
        &adopted.state(),
        &plugins,
        &[AdoptedDocument::new(id, "Example.xml")],
    )
    .await;

    let stored: Value =
        serde_json::from_slice(&plugins.get_plugin_configuration(id).await.unwrap()).unwrap();
    assert_eq!(
        stored["Transformations"],
        json!([{"Id": "0f8fad5b-d9cb-469f-a165-70867728950e", "FilenamePattern": "a", "SearchText": "b", "ReplaceText": "c"}])
    );
}

#[tokio::test]
async fn an_empty_object_list_stays_empty_and_an_omitted_member_is_empty_text() {
    let id = uuid::Uuid::from_u128(3);
    let empty = Adopted::new(&[(
        "Example.xml",
        "<PluginConfiguration><Transformations /></PluginConfiguration>",
    )]);
    let plugins = manager_of(&empty.state(), id, r#"{"Transformations":[]}"#);
    import_adopted_plugin_configs(
        &empty.configurations(),
        &empty.state(),
        &plugins,
        &[AdoptedDocument::new(id, "Example.xml")],
    )
    .await;
    let stored: Value =
        serde_json::from_slice(&plugins.get_plugin_configuration(id).await.unwrap()).unwrap();
    assert_eq!(stored["Transformations"], json!([]));

    // `XmlSerializer` leaves out a null string, so an entry can lack a member
    // another entry has.
    let xml = "<PluginConfiguration><Transformations>\
               <PluginDefinedTransformation><Id>a</Id><SearchText>b</SearchText></PluginDefinedTransformation>\
               <PluginDefinedTransformation><Id>c</Id></PluginDefinedTransformation>\
               </Transformations></PluginConfiguration>";
    let partial = Adopted::new(&[("Example.xml", xml)]);
    let plugins = manager_of(&partial.state(), id, r#"{"Transformations":[]}"#);
    import_adopted_plugin_configs(
        &partial.configurations(),
        &partial.state(),
        &plugins,
        &[AdoptedDocument::new(id, "Example.xml")],
    )
    .await;
    let stored: Value =
        serde_json::from_slice(&plugins.get_plugin_configuration(id).await.unwrap()).unwrap();
    assert_eq!(
        stored["Transformations"],
        json!([{"Id": "a", "SearchText": "b"}, {"Id": "c", "SearchText": ""}])
    );
}

/// A plugin whose list entries hold flags declares an entry: the document's
/// entries are read as its types (a name that reads as a bool stays text), a
/// member an entry leaves out takes the declared value, and a skipped list
/// stays at the default whatever the document holds. A declared list the
/// document lacks, or holds empty, stays empty.
#[tokio::test]
async fn a_declared_entry_types_its_list_and_a_skipped_member_is_not_imported() {
    const FILE: &str = "Scripts.xml";
    let id = uuid::Uuid::from_u128(7);
    let defaults =
        json!({"Scripts": [], "Registered": [], "Others": [], "Cleared": [], "AllowUrls": false});
    let document = AdoptedDocument {
        entries: vec![
            (
                "Scripts",
                json!({"Name": "Untitled", "Enabled": true, "Module": false}),
            ),
            ("Others", json!({"Name": "", "Enabled": true})),
            ("Cleared", json!({"Name": "", "Enabled": true})),
        ],
        skipped: &["Registered"],
        ..AdoptedDocument::new(id, FILE)
    };
    let adopted = Adopted::new(&[(
        FILE,
        r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <Scripts>
    <Entry>
      <Name>true</Name>
      <Enabled>false</Enabled>
      <Module>true</Module>
    </Entry>
    <Entry>
      <Name>banner</Name>
    </Entry>
  </Scripts>
  <Registered>
    <Entry>
      <Name>theirs</Name>
      <Enabled>true</Enabled>
    </Entry>
  </Registered>
  <Cleared />
  <AllowUrls>true</AllowUrls>
</PluginConfiguration>"#,
    )]);
    let plugins = manager_of(&adopted.state(), id, &defaults.to_string());

    import_adopted_plugin_configs(
        &adopted.configurations(),
        &adopted.state(),
        &plugins,
        std::slice::from_ref(&document),
    )
    .await;

    let stored: Value =
        serde_json::from_slice(&plugins.get_plugin_configuration(id).await.unwrap()).unwrap();
    assert_eq!(
        stored,
        json!({
            "Scripts": [
                {"Name": "true", "Enabled": false, "Module": true},
                {"Name": "banner", "Enabled": true, "Module": false},
            ],
            "Registered": [],
            "Others": [],
            "Cleared": [],
            "AllowUrls": true,
        })
    );
}

/// A document Ferrofin v1.6.0 or v1.6.1 exported with a fraction it had
/// saved for an `int` (Intro Skipper's offsets) is imported rounded to the
/// nearest whole number, as the plugin manager reads the saved fraction,
/// rather than refused on every boot (gl-2163).
#[tokio::test]
async fn a_fraction_for_an_int_is_imported_rounded() {
    let id = uuid::Uuid::from_u128(0x2163);
    let xml = "<PluginConfiguration><IntroStartOffset>1.5</IntroStartOffset>\
               <IntroEndOffset>0.5</IntroEndOffset><Ratio>0.5</Ratio>\
               <MaximumIntroDuration>90</MaximumIntroDuration></PluginConfiguration>";
    let adopted = Adopted::new(&[("Example.xml", xml)]);
    let plugins = manager_of(
        &adopted.state(),
        id,
        r#"{"IntroStartOffset":0,"IntroEndOffset":0,"Ratio":0.0,"MaximumIntroDuration":120}"#,
    );

    import_adopted_plugin_configs(
        &adopted.configurations(),
        &adopted.state(),
        &plugins,
        &[AdoptedDocument::new(id, "Example.xml")],
    )
    .await;

    let stored: Value = serde_json::from_slice(
        &std::fs::read(adopted.state().join(id.to_string()).join("config.json")).expect("imported"),
    )
    .unwrap();
    assert_eq!(
        stored,
        json!({"IntroStartOffset": 2, "IntroEndOffset": 1, "Ratio": 0.5, "MaximumIntroDuration": 90})
    );
}

/// A `TimeSpan` member comes across from the `xs:duration` `XmlSerializer`
/// writes into the constant format the plugin keeps (SmartLists' schedule
/// time and interval); one that is no duration keeps the default, and one
/// the document leaves out stays at it.
#[tokio::test]
async fn a_duration_comes_across_in_the_constant_format() {
    let id = uuid::Uuid::from_u128(0x5a47);
    let xml = "<PluginConfiguration><Time>PT6H30M</Time><Interval>P1DT2H</Interval>\
               <Broken>06:00:00</Broken></PluginConfiguration>";
    let adopted = Adopted::new(&[("Example.xml", xml)]);
    let plugins = manager_of(
        &adopted.state(),
        id,
        r#"{"Time":"00:00:00","Interval":"00:15:00","Broken":"00:05:00","Absent":"00:01:00"}"#,
    );

    import_adopted_plugin_configs(
        &adopted.configurations(),
        &adopted.state(),
        &plugins,
        &[AdoptedDocument {
            durations: &["Time", "Interval", "Broken", "Absent"],
            ..AdoptedDocument::new(id, "Example.xml")
        }],
    )
    .await;

    let stored: Value =
        serde_json::from_slice(&plugins.get_plugin_configuration(id).await.unwrap()).unwrap();
    assert_eq!(
        stored,
        json!({
            "Time": "06:30:00",
            "Interval": "1.02:00:00",
            "Broken": "00:05:00",
            "Absent": "00:01:00",
        })
    );
}
