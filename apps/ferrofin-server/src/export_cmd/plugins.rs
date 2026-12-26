//! The plugin settings an export writes for Jellyfin (gl-1556, D7): the
//! settings XML of every plugin with a Jellyfin counterpart, in
//! `plugins/configurations/`, where the counterpart reads it.
//!
//! The counterparts are the six metadata plugins Jellyfin builds in, which
//! read their files at once, and LDAP-Auth, Intro Skipper, Merge Versions,
//! File Transformation, OpenSubtitles and JavaScript Injector, which read
//! theirs once installed.
//! Each one's members are its `PluginConfiguration`'s, at the release
//! `docs/PLUGINS_UPSTREAM.md` pins (the bundled six: `UPSTREAM_TAG`).
//!
//! The same table names the files adoption imports ([`adopted_documents`]).
//!
//! A file is written only for a plugin Ferrofin holds settings for: a saved
//! or imported `config.json`, or a server setting that outranks the plugin's
//! (MusicBrainz's server, Studio Images' repository). Otherwise a file the
//! source still holds (Jellyfin's, from before adoption, which Ferrofin could
//! not import) is kept as it is, and none is written: Ferrofin ran on the
//! plugin's defaults, which are the counterpart's too. A plugin with settings or
//! stored data and no counterpart (Single Sign-On, Ferrofin Settings, a WASM plugin) is reported.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use ferrofin_core::config_export::{
    ConfigExport, PLUGIN_CONFIGURATIONS, PluginDocument, export_plugin,
};
use ferrofin_core::plugin_config_adoption::AdoptedDocument;
use ferrofin_core::plugin_manager::round_stored_fractions;
use ferrofin_db::export::{IdentityLink, PathRewrite};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::config::Config;

/// A plugin with a Jellyfin counterpart, and how its settings are written.
struct Counterpart {
    /// Its plugin id, the counterpart's too.
    id: Uuid,
    /// How its file is written.
    document: PluginDocument,
}

/// `PluginConfiguration` of `MediaBrowser.Providers/Plugins/Tmdb` at `v12.4`.
const TMDB: &[&str] = &[
    "TmdbApiKey",
    "IncludeAdult",
    "ExcludeTagsSeries",
    "ExcludeTagsMovies",
    "ImportSeasonName",
    "ImportUnairedEpisodes",
    "ImportMissingEpisodes",
    "ImportSpecials",
    "EnabledMissingEpisodeLibraries",
    "MissingEpisodeRefreshIntervalDays",
    "UpcomingEpisodeGracePeriodDays",
    "MaxCastMembers",
    "MaxCrewMembers",
    "HideMissingCastMembers",
    "HideMissingCrewMembers",
    "PosterSize",
    "BackdropSize",
    "LogoSize",
    "ProfileSize",
    "StillSize",
    "SimilarItemsCacheDays",
];

/// `LDAP-Auth/Config/PluginConfiguration.cs` of `jellyfin-plugin-ldapauth` `v24`.
const LDAP_AUTH: &[&str] = &[
    "LdapUsers",
    "LdapServer",
    "LdapPort",
    "UseSsl",
    "UseStartTls",
    "SkipSslVerify",
    "LdapBindUser",
    "LdapBindPassword",
    "LdapBaseDn",
    "LdapSearchFilter",
    "LdapAdminBaseDn",
    "LdapAdminFilter",
    "EnableLdapAdminFilterMemberUid",
    "LdapSearchAttributes",
    "LdapClientCertPath",
    "LdapClientKeyPath",
    "LdapRootCaPath",
    "CreateUsersFromLdap",
    "AllowPassChange",
    "LdapUidAttribute",
    "LdapUsernameAttribute",
    "LdapPasswordAttribute",
    "EnableLdapProfileImageSync",
    "RemoveImagesNotInLdap",
    "LdapProfileImageAttribute",
    "LdapProfileImageFormat",
    "EnableAllFolders",
    "EnabledFolders",
    "PasswordResetUrl",
];

/// LDAP-Auth's settings that name files on the server: moved onto the layout
/// with the files the export copies, reported where they lie outside.
const LDAP_HOST_PATHS: [&str; 3] = ["LdapClientCertPath", "LdapClientKeyPath", "LdapRootCaPath"];

/// `IntroSkipper/Configuration/PluginConfiguration.cs` of `intro-skipper`
/// `e29a760` (`12.0`), in its order, without the `[XmlIgnore]`
/// `FileTransformationPluginEnabled`; the settings `12.0` removed
/// (`ferrofin_extensions::intro_skipper::REMOVED_SETTINGS`) are not written.
const INTRO_SKIPPER: &[&str] = &[
    "SeriesExclusions",
    "MovieExclusions",
    "PathExclusions",
    "AutoDetectIntros",
    "KeepExistingAnalysis",
    "ReanalyzeSettledSeasons",
    "UseSettledSeasonChromaprintConsensus",
    "SettledSeasonChromaprintConsensusEpisodes",
    "SettledSeasonDelayHours",
    "AnalyzeSeasonZero",
    "PreferChromaprint",
    "EnhanceChapterCredits",
    "CacheCompressionLevel",
    "UseLegacyBlackFrameAnalyzer",
    "RefineCreditsBoundary",
    "DetectNonBlackCredits",
    "UpdateMediaSegments",
    "ScanIntroduction",
    "ScanCredits",
    "ScanRecap",
    "ScanPreview",
    "ScanCommercial",
    "AnalysisPercent",
    "AnalysisLengthLimit",
    "FullLengthChapters",
    "EnableSponsorBlockChapterDetection",
    "UseEmbeddedChaptersForAnalysis",
    "FirstEpisodeIntroMode",
    "SkipFirstEpisode",
    "SkipFirstEpisodeAnime",
    "AnimePreviewFromCreditsEnd",
    "EnableSubtitleRecapDetection",
    "EnableSubtitlePreviewDetection",
    "MinimumIntroDuration",
    "MaximumIntroDuration",
    "MinimumCreditsDuration",
    "MaximumCreditsDuration",
    "MaximumMovieCreditsDuration",
    "ProbeAudioDuration",
    "PreferredAudioLanguage",
    "PreferAudioStreamWithMostChannels",
    "MinimumRecapDuration",
    "MaximumRecapDuration",
    "MinimumRecapDetectionDuration",
    "MaximumRecapDetectionDuration",
    "DetectRecapUsingBlackFrames",
    "AnchorRecapToColdOpen",
    "MinimumPreviewDuration",
    "MaximumPreviewDuration",
    "MinimumCommercialDuration",
    "MaximumCommercialDuration",
    "BlackFrameMinimumPercentage",
    "BlackFrameThreshold",
    "UseChapterMarkersBlackFrame",
    "AdjustIntroBasedOnChapters",
    "AdjustIntroBasedOnSilence",
    "SnapToKeyframe",
    "EndSnapThreshold",
    "AdjustWindowInward",
    "AdjustWindowOutward",
    "ChapterAnalyzerIntroductionPattern",
    "ChapterAnalyzerEndCreditsPattern",
    "ChapterAnalyzerPreviewPattern",
    "ChapterAnalyzerRecapPattern",
    "ChapterAnalyzerCommercialPattern",
    "SubtitleRecapPattern",
    "SubtitlePreviewPattern",
    "SubtitleLanguages",
    "IntroEndOffset",
    "CreditsEndOffset",
    "IncludeCreditsEndOffsetWhenSnapping",
    "IntroStartOffset",
    "CreditsStartOffset",
    "IncludeIntroStartOffsetWhenSnapping",
    "MaximumFingerprintPointDifferences",
    "MaximumTimeSkip",
    "InvertedIndexShift",
    "SilenceDetectionMaximumNoise",
    "SilenceDetectionMinimumDuration",
    "MaxParallelism",
    "ProcessThreads",
    "ScanTimeoutSeconds",
    "ProcessPriority",
    "UseHardwareDecoding",
    "UseFileTransformationPlugin",
    "SkipbuttonHideDelay",
    "AutoSkipIntro",
    "AutoSkipCredits",
    "SkipButtonVisibleSeconds",
    "EnableMainMenu",
];

/// `Configuration/PluginConfiguration.cs` of JavaScript Injector `4.2.0.0`.
const JAVASCRIPT_INJECTOR: &[&str] = &[
    "CustomJavaScripts",
    "PluginJavaScripts",
    "DisableScriptInjectionMiddleware",
    "AllowExternalScriptUrls",
];

/// JavaScript Injector's list of the administrator's scripts.
const JAVASCRIPT_INJECTOR_ADMIN_SCRIPTS: &str = "CustomJavaScripts";

/// JavaScript Injector's list of the scripts plugins register at each start.
/// Neither side runs the other's plugins, so adoption leaves it empty and the
/// export writes it empty (gl-2097).
const JAVASCRIPT_INJECTOR_REGISTERED: &str = "PluginJavaScripts";

/// `PluginConfiguration` of `MediaBrowser.Providers/Plugins/ListenBrainz` at
/// `v12.4`, without the get-only `AlgorithmString`.
const LISTENBRAINZ: &[&str] = &[
    "LabsServer",
    "Algorithm",
    "RateLimit",
    "SimilarItemsCacheDays",
];

/// `SimilarityAlgorithm` of ListenBrainz at `v12.4`.
const LISTENBRAINZ_ALGORITHMS: &[&str] = &[
    "SessionBased1825Days",
    "SessionBased1800Days",
    "SessionBased7500Days",
    "SessionBased7500DaysHighContribution",
    "SessionBased9000Days",
    "SessionBased75Days",
];

/// `ProfileImageFormat` of LDAP-Auth `v24`.
const LDAP_IMAGE_FORMATS: &[&str] = &["Default", "Binary", "Base64", "Url"];

/// The members of SmartLists' `PluginConfiguration` (`v12.3.1.0`), in
/// declaration order.
const SMART_LISTS: &[&str] = &[
    "DefaultSortBy",
    "DefaultSortOrder",
    "DefaultListType",
    "DefaultMediaTypes",
    "DefaultMakePublic",
    "DefaultMinItems",
    "DefaultHideWhenEmpty",
    "ShowSmartListBadge",
    "DefaultMaxItems",
    "DefaultMaxPlayTimeMinutes",
    "PlaylistNamePrefix",
    "PlaylistNameSuffix",
    "DefaultAutoRefresh",
    "DefaultScheduleTrigger",
    "DefaultScheduleTime",
    "DefaultScheduleDayOfWeek",
    "DefaultScheduleDayOfMonth",
    "DefaultScheduleMonth",
    "DefaultScheduleInterval",
    "ProcessingBatchSize",
    "EnableUserPage",
    "AllowedUserPageUsers",
    "MdbListApiKey",
    "TraktClientId",
    "TmdbApiKey",
    "ListenBrainzUserToken",
    "ScrobServerUrl",
    "ScrobApiKey",
    "UserAgentMode",
    "CustomUserAgent",
    "ClonedUserAgent",
    "BackupEnabled",
    "BackupRetentionCount",
    "BackupCustomPath",
];

/// SmartLists' `TimeSpan` members.
const SMART_LISTS_DURATIONS: &[&str] = &["DefaultScheduleTime", "DefaultScheduleInterval"];

/// Every plugin with a Jellyfin counterpart.
#[allow(clippy::too_many_lines)] // one entry per plugin
fn counterparts() -> [Counterpart; 13] {
    use ferrofin_providers::builtin_plugins as builtin;
    let document = |file, members, entries, derived| PluginDocument {
        file,
        members,
        entries,
        derived,
        enums: &[],
        durations: &[],
    };
    [
        Counterpart {
            id: builtin::TMDB.id,
            document: document(builtin::TMDB.configuration_file_name, TMDB, &[], &[]),
        },
        Counterpart {
            id: builtin::OMDB.id,
            document: document(
                builtin::OMDB.configuration_file_name,
                &["CastAndCrew"],
                &[],
                &[],
            ),
        },
        Counterpart {
            id: builtin::MUSICBRAINZ.id,
            document: document(
                builtin::MUSICBRAINZ.configuration_file_name,
                &["Server", "RateLimit", "ReplaceArtistName"],
                &[],
                &[],
            ),
        },
        Counterpart {
            id: builtin::AUDIODB.id,
            document: document(
                builtin::AUDIODB.configuration_file_name,
                &["ReplaceAlbumName"],
                &[],
                &[],
            ),
        },
        Counterpart {
            id: builtin::STUDIO_IMAGES.id,
            document: document(
                builtin::STUDIO_IMAGES.configuration_file_name,
                &["RepositoryUrl"],
                &[],
                &[],
            ),
        },
        Counterpart {
            id: builtin::LISTENBRAINZ.id,
            document: PluginDocument {
                enums: &[("Algorithm", LISTENBRAINZ_ALGORITHMS)],
                ..document(
                    builtin::LISTENBRAINZ.configuration_file_name,
                    LISTENBRAINZ,
                    &[],
                    &[],
                )
            },
        },
        Counterpart {
            id: ferrofin_extensions::ldap_auth::EXTENSION_ID,
            document: PluginDocument {
                enums: &[("LdapProfileImageFormat", LDAP_IMAGE_FORMATS)],
                ..document(
                    ferrofin_extensions::ldap_auth::adoption::CONFIGURATION_FILE_NAME,
                    LDAP_AUTH,
                    &[("LdapUsers", "LdapUser")],
                    &[],
                )
            },
        },
        Counterpart {
            id: ferrofin_extensions::intro_skipper::EXTENSION_ID,
            document: PluginDocument {
                enums: &[
                    // .NET's `CompressionLevel`.
                    (
                        "CacheCompressionLevel",
                        &["Optimal", "Fastest", "NoCompression", "SmallestSize"],
                    ),
                    // .NET's `ProcessPriorityClass`, whose values are not its
                    // indexes; Ferrofin keeps it as a name, never a number.
                    (
                        "ProcessPriority",
                        &[
                            "Normal",
                            "Idle",
                            "High",
                            "RealTime",
                            "BelowNormal",
                            "AboveNormal",
                        ],
                    ),
                ],
                ..document(
                    ferrofin_extensions::intro_skipper::CONFIGURATION_FILE_NAME,
                    INTRO_SKIPPER,
                    &[],
                    &["FileTransformationPluginEnabled"],
                )
            },
        },
        Counterpart {
            id: ferrofin_extensions::merge_versions::EXTENSION_ID,
            document: document(
                ferrofin_extensions::merge_versions::CONFIGURATION_FILE_NAME,
                &["LocationsExcluded"],
                &[],
                &[],
            ),
        },
        Counterpart {
            id: ferrofin_extensions::file_transformation::EXTENSION_ID,
            document: PluginDocument {
                enums: &[("DebugLoggingState", &["Disabled", "Enabled"])],
                ..document(
                    ferrofin_extensions::file_transformation::CONFIGURATION_FILE_NAME,
                    &["DebugLoggingState", "Transformations"],
                    &[("Transformations", "PluginDefinedTransformation")],
                    &[],
                )
            },
        },
        Counterpart {
            id: ferrofin_extensions::javascript_injector::EXTENSION_ID,
            document: document(
                ferrofin_extensions::javascript_injector::CONFIGURATION_FILE_NAME,
                JAVASCRIPT_INJECTOR,
                &[
                    (JAVASCRIPT_INJECTOR_ADMIN_SCRIPTS, "CustomJavaScriptEntry"),
                    (JAVASCRIPT_INJECTOR_REGISTERED, "PluginJavaScriptEntry"),
                ],
                &[],
            ),
        },
        Counterpart {
            id: ferrofin_providers::opensubtitles::PLUGIN_ID,
            document: document(
                ferrofin_providers::opensubtitles::CONFIGURATION_FILE_NAME,
                &["Username", "Password", "CredentialsInvalid"],
                &[],
                // Set by the plugin when the API refuses the account; settings
                // saved before Ferrofin kept it lack it, and it starts false.
                &["CredentialsInvalid"],
            ),
        },
        Counterpart {
            id: ferrofin_extensions::smart_lists::EXTENSION_ID,
            document: PluginDocument {
                enums: &[
                    ("DefaultListType", &["Playlist", "Collection"]),
                    (
                        "DefaultAutoRefresh",
                        &["Never", "OnLibraryChanges", "OnAllChanges"],
                    ),
                    (
                        "DefaultScheduleTrigger",
                        &["None", "Daily", "Weekly", "Monthly", "Interval", "Yearly"],
                    ),
                    (
                        "DefaultScheduleDayOfWeek",
                        &[
                            "Sunday",
                            "Monday",
                            "Tuesday",
                            "Wednesday",
                            "Thursday",
                            "Friday",
                            "Saturday",
                        ],
                    ),
                    (
                        "UserAgentMode",
                        &["Default", "AutoClone", "Clone", "Custom"],
                    ),
                ],
                durations: SMART_LISTS_DURATIONS,
                ..document(
                    ferrofin_extensions::smart_lists::CONFIGURATION_FILE_NAME,
                    SMART_LISTS,
                    &[],
                    &[],
                )
            },
        },
    ]
}

/// The settings file of each plugin with a Jellyfin counterpart, by plugin id,
/// for adoption to import on the first start
/// (`ferrofin_core::plugin_config_adoption`): every counterpart but LDAP-Auth,
/// whose document also holds the uid map and has an import of its own
/// (`ferrofin_extensions::ldap_auth::adoption`). JavaScript Injector's script
/// entries hold flags, read as such, and its registered scripts are not
/// imported. Nor is OpenSubtitles' `CredentialsInvalid`: the first login finds
/// a refused account again.
#[must_use]
pub fn adopted_documents() -> Vec<AdoptedDocument> {
    use ferrofin_extensions::javascript_injector::{CustomJavaScriptEntry, EXTENSION_ID};
    counterparts()
        .into_iter()
        .filter(|c| c.id != ferrofin_extensions::ldap_auth::EXTENSION_ID)
        .map(|c| {
            let mut document = AdoptedDocument::new(c.id, c.document.file);
            if c.id == EXTENSION_ID {
                // An entry at upstream's initializers; text and flags always
                // serialize.
                let entry =
                    serde_json::to_value(CustomJavaScriptEntry::default()).unwrap_or_default();
                document.entries = vec![(JAVASCRIPT_INJECTOR_ADMIN_SCRIPTS, entry)];
                document.skipped = &[JAVASCRIPT_INJECTOR_REGISTERED];
            }
            if c.id == ferrofin_providers::opensubtitles::PLUGIN_ID {
                document.skipped = &["CredentialsInvalid"];
            }
            document.durations = c.document.durations;
            document
        })
        .collect()
}

/// Every plugin the server registers, as `(id, name, default settings)`.
fn registered() -> Vec<(Uuid, String, Vec<u8>)> {
    let mut plugins = vec![(
        ferrofin_providers::opensubtitles::PLUGIN_ID,
        ferrofin_providers::opensubtitles::PLUGIN_NAME.to_owned(),
        crate::state::OPENSUBTITLES_DEFAULT_CONFIG.to_vec(),
    )];
    plugins.extend(ferrofin_providers::builtin_plugins::ALL.iter().map(|p| {
        (
            p.id,
            p.name.to_owned(),
            p.default_config.as_bytes().to_vec(),
        )
    }));
    plugins.extend(
        ferrofin_extensions::builtin_extensions()
            .iter()
            .map(|e| (e.id(), e.descriptor().name, e.default_config())),
    );
    plugins
}

/// What the plugin export wrote and left, for the loss report.
#[derive(Debug, Default)]
pub(super) struct PluginsExport {
    /// The files written, and the settings they leave out.
    pub(super) files: ConfigExport,
    /// The plugins written, by name, in [`counterparts`] order.
    pub(super) written: Vec<String>,
    /// The LDAP-Auth links written into its `LdapUsers`.
    pub(super) ldap_users: usize,
    /// The plugins whose file from before adoption was kept, by name.
    pub(super) kept: Vec<String>,
    /// Plugins with settings or stored data and no Jellyfin counterpart, by name.
    pub(super) without_counterpart: Vec<String>,
    /// LDAP-Auth's settings that name a file outside every directory the
    /// export moves, written as they are.
    pub(super) host_paths: Vec<&'static str>,
    /// The whole-number settings holding a fraction, written rounded, as
    /// `(plugin name, setting)` (`round_stored_fractions`).
    pub(super) rounded: Vec<(String, String)>,
}

/// Exports the settings of `config`'s plugins with a counterpart, with
/// LDAP-Auth's uid map from `links` and its certificate paths moved by
/// `paths`; `out` is the output so far, whose copied plugin files tell which a
/// source kept.
///
/// # Errors
/// A plugin's settings or its directory cannot be read, or a value cannot be
/// written as XML.
pub(super) async fn export(
    config: &Config,
    links: &[IdentityLink],
    paths: &PathRewrite,
    out: &Path,
) -> anyhow::Result<PluginsExport> {
    let registered = registered();
    let state = config.config_dir.join("plugins");
    let mut export = PluginsExport::default();
    for counterpart in counterparts() {
        let Some((_, name, defaults)) = registered.iter().find(|(id, ..)| *id == counterpart.id)
        else {
            continue;
        };
        let defaults = object(defaults);
        let stored = settings_file(&state, counterpart.id);
        let mut settings = defaults.clone();
        let mut holds = match tokio::fs::read(&stored).await {
            // The server's own reading of a saved document
            // (`FerrofinPluginManager::get_plugin_configuration`), a fraction
            // in an `int` setting rounded: `XmlSerializer` cannot read one,
            // and the plugin would reset all of its settings (gl-2163).
            Ok(bytes) => {
                if let Ok(Value::Object(mut saved)) = serde_json::from_slice(&bytes) {
                    for setting in round_stored_fractions(&defaults, &mut saved) {
                        export.rounded.push((name.clone(), setting));
                    }
                    settings.extend(saved);
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(e).with_context(|| format!("could not read {}", stored.display()));
            }
        };
        holds |= outranked(config, counterpart.id, &mut settings);
        if counterpart.id == ferrofin_extensions::ldap_auth::EXTENSION_ID && holds {
            export.ldap_users = ldap_users(links, &mut settings);
            for setting in LDAP_HOST_PATHS {
                let Some(Value::String(path)) = settings.get_mut(setting) else {
                    continue;
                };
                match paths.moved(path) {
                    Some(moved) => *path = moved,
                    None if !path.is_empty() => export.host_paths.push(setting),
                    None => {}
                }
            }
        }
        // Settings 12.0 removed, which the 10.11 port may have saved: neither
        // side has them, so they are no loss to report.
        if counterpart.id == ferrofin_extensions::intro_skipper::EXTENSION_ID {
            for setting in ferrofin_extensions::intro_skipper::REMOVED_SETTINGS {
                settings.remove(setting);
            }
        }
        if counterpart.id == ferrofin_extensions::javascript_injector::EXTENSION_ID {
            settings.insert(
                JAVASCRIPT_INJECTOR_REGISTERED.to_owned(),
                Value::Array(Vec::new()),
            );
        }
        let kept = out
            .join(PLUGIN_CONFIGURATIONS)
            .join(counterpart.document.file);
        if holds {
            export_plugin(
                &counterpart.document,
                &settings,
                &defaults,
                &mut export.files,
            )
            .with_context(|| format!("the {name} plugin's settings cannot be written"))?;
            export.written.push(name.clone());
        } else if tokio::fs::try_exists(&kept)
            .await
            .with_context(|| format!("could not check {}", kept.display()))?
        {
            export.kept.push(name.clone());
        }
    }
    export.without_counterpart = without_counterpart(config, &registered).await?;
    Ok(export)
}

/// Every plugin's settings in `config`'s plugin directory, `config.json` and
/// `private.json`, and what the WASM plugins stored, which the copy leaves out:
/// Jellyfin reads none of them, each can hold a secret (a client secret, a bind
/// password), and a later adoption by Ferrofin reads a plugin's XML only while its
/// `config.json` is absent (gl-1949).
pub(super) fn settings_files(config: &Config) -> Vec<PathBuf> {
    std::fs::read_dir(config.config_dir.join("plugins"))
        // No plugin has settings; the copy reports a directory it cannot list.
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            name.to_str()
                .is_some_and(|name| Uuid::parse_str(name).is_ok())
        })
        .flat_map(|entry| ["config.json", "private.json"].map(|file| entry.path().join(file)))
        .chain(
            stored_by_wasm_plugins(config)
                .into_iter()
                .map(|(_, file)| file),
        )
        .collect()
}

/// The file each WASM plugin keeps its own data in (`set-state`: per-user settings,
/// cursors, caches), `{id}.state.json` beside the plugins of `config`, with its id.
fn stored_by_wasm_plugins(config: &Config) -> Vec<(Uuid, PathBuf)> {
    std::fs::read_dir(config.data_dir.join("plugins"))
        // As in `settings_files`.
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let id = name.to_str()?.strip_suffix(".state.json")?;
            Some((Uuid::parse_str(id).ok()?, entry.path()))
        })
        .collect()
}

/// The settings file the plugin manager keeps for the plugin `id` in its
/// directory `state` (`FerrofinPluginManager::get_plugin_configuration`).
/// OpenSubtitles' is under its previous id until a start moves it
/// (`FerrofinPluginManager::move_plugin_state`).
fn settings_file(state: &Path, id: Uuid) -> PathBuf {
    use ferrofin_providers::opensubtitles::{LEGACY_PLUGIN_ID, PLUGIN_ID};
    let file = state.join(id.to_string()).join("config.json");
    if id == PLUGIN_ID && file.try_exists().is_ok_and(|exists| !exists) {
        return settings_file(state, LEGACY_PLUGIN_ID);
    }
    file
}

/// Applies the server settings that outrank a bundled plugin's own
/// (`builtin_plugins`: `FERROFIN_MUSICBRAINZ_URL`, `FERROFIN_STUDIOS_REPO_URL`),
/// so Jellyfin is given the value in effect. Whether one applied.
fn outranked(config: &Config, id: Uuid, settings: &mut Map<String, Value>) -> bool {
    use ferrofin_providers::builtin_plugins::{MUSICBRAINZ, STUDIO_IMAGES};
    let (setting, value) = match id {
        id if id == MUSICBRAINZ.id => ("Server", &config.musicbrainz_base_url),
        id if id == STUDIO_IMAGES.id => ("RepositoryUrl", &config.studios_repo_url),
        _ => return false,
    };
    if value.is_empty() {
        return false;
    }
    settings.insert(setting.to_owned(), Value::String(value.clone()));
    true
}

/// Fills LDAP-Auth's `LdapUsers` from its identity links (the import reversed,
/// `ldap_auth::adoption`): the user's id as `Guid` writes it, the uid and the
/// profile image hash. How many it wrote.
fn ldap_users(links: &[IdentityLink], settings: &mut Map<String, Value>) -> usize {
    let users: Vec<Value> = links
        .iter()
        .filter(|link| link.provider_id == ferrofin_extensions::ldap_auth::provider::PROVIDER_ID)
        .map(|link| {
            let user = Uuid::parse_str(&link.user_id).map_or_else(
                |_| link.user_id.to_ascii_lowercase(),
                |id| id.hyphenated().to_string(),
            );
            serde_json::json!({
                "LinkedJellyfinUserId": user,
                "LdapUid": link.subject,
                "ProfileImageHash": link.avatar_hash.clone().unwrap_or_default(),
            })
        })
        .collect();
    let count = users.len();
    settings.insert("LdapUsers".to_owned(), Value::Array(users));
    count
}

/// The plugins of `config` with saved settings or stored data and no counterpart,
/// by name; an id no plugin registers is a WASM plugin's. Sorted.
async fn without_counterpart(
    config: &Config,
    registered: &[(Uuid, String, Vec<u8>)],
) -> anyhow::Result<Vec<String>> {
    let state = config.config_dir.join("plugins");
    let mut ids: BTreeSet<Uuid> = stored_by_wasm_plugins(config)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    match tokio::fs::read_dir(&state).await {
        Ok(mut entries) => {
            while let Some(entry) = entries
                .next_entry()
                .await
                .with_context(|| format!("could not list {}", state.display()))?
            {
                let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| Uuid::parse_str(n).ok())
                else {
                    continue;
                };
                for file in ["config.json", "private.json"] {
                    let file = entry.path().join(file);
                    if tokio::fs::try_exists(&file)
                        .await
                        .with_context(|| format!("could not check {}", file.display()))?
                    {
                        ids.insert(id);
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("could not list {}", state.display())),
    }
    ids.remove(&ferrofin_providers::opensubtitles::LEGACY_PLUGIN_ID);
    for counterpart in counterparts() {
        ids.remove(&counterpart.id);
    }
    let mut found: Vec<String> = ids
        .into_iter()
        .map(|id| {
            registered
                .iter()
                .find(|(known, ..)| *known == id)
                .map_or_else(
                    || format!("a WASM plugin ({id})"),
                    |(_, name, _)| name.clone(),
                )
        })
        .collect();
    found.sort();
    Ok(found)
}

/// `bytes` as a JSON object, or an empty one.
fn object(bytes: &[u8]) -> Map<String, Value> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(fields)) => fields,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every counterpart's members are what Ferrofin keeps, but for the
    /// differences named here: the settings a Jellyfin export leaves out or
    /// reports. A setting added to a plugin fails here until it is mapped.
    #[test]
    fn each_counterpart_names_the_settings_ferrofin_keeps() {
        let registered = registered();
        for counterpart in counterparts() {
            let (_, name, defaults) = registered
                .iter()
                .find(|(id, ..)| *id == counterpart.id)
                .expect("registered");
            let keys = object(defaults);
            let document = counterpart.document;
            let only_ours: Vec<&str> = keys
                .keys()
                .map(String::as_str)
                .filter(|k| !document.members.contains(k) && !document.derived.contains(k))
                .collect();
            let only_theirs: Vec<&str> = document
                .members
                .iter()
                .copied()
                .filter(|m| !keys.contains_key(*m) && !document.derived.contains(m))
                .collect();
            let (ours, theirs): (&[&str], &[&str]) = match name.as_str() {
                // The uid map is kept in the identity store, and filled at export.
                "LDAP-Auth" => (&[], &["LdapUsers"]),
                // Ferrofin's own key, for its anonymous search.
                "Open Subtitles" => (&["ApiKey"], &[]),
                // Ferrofin's own branding switch: Jellyfin's plugin has no such setting
                // (reported when off, never written).
                "JavaScript Injector" => (&["ReplaceJellyfinLogo"], &[]),
                _ => (&[], &[]),
            };
            assert_eq!(only_ours, ours, "{name}: settings Jellyfin's plugin lacks");
            assert_eq!(only_theirs, theirs, "{name}: settings Ferrofin lacks");
        }
    }

    /// TMDb's settings at Ferrofin's defaults are written as the document
    /// Jellyfin 12.4 wrote for its own (`testdata/Jellyfin.Plugin.Tmdb.xml`,
    /// from `jellyfin/jellyfin:12.4`): the same members and values; the image
    /// sizes, null in both, are left out by both.
    #[test]
    fn tmdb_settings_have_the_shape_jellyfin_writes() {
        use ferrofin_providers::builtin_plugins::TMDB;

        let export = export_defaults(TMDB.id, TMDB.default_config);
        assert_eq!(
            members(&export.files[0].contents),
            members(include_str!("testdata/Jellyfin.Plugin.Tmdb.xml"))
        );
        assert!(export.not_exported.is_empty(), "{:?}", export.not_exported);
    }

    /// ListenBrainz's settings are written as Jellyfin 12.4 writes its own
    /// (`testdata/Jellyfin.Plugin.ListenBrainz.xml`, saved through
    /// `POST /Plugins/{id}/Configuration` on `jellyfin/jellyfin:12.4`), in its
    /// order, with the algorithm by name however it was stored.
    #[test]
    fn listenbrainz_settings_have_the_shape_jellyfin_writes() {
        use ferrofin_providers::builtin_plugins::LISTENBRAINZ;

        for algorithm in [r#""sessionbased75days""#, "5", r#""5""#] {
            let saved = format!(
                r#"{{"LabsServer":"https://labs.example.org","Algorithm":{algorithm},"RateLimit":0.25,"SimilarItemsCacheDays":30}}"#
            );
            let export = export_defaults(LISTENBRAINZ.id, &saved);
            let theirs = include_str!("testdata/Jellyfin.Plugin.ListenBrainz.xml");
            assert_eq!(
                members(&export.files[0].contents),
                members(theirs),
                "{algorithm}"
            );
            let order = |xml: &str| -> Vec<String> {
                ferrofin_common::config_import::parse(xml)
                    .expect("parses")
                    .children
                    .into_iter()
                    .map(|c| c.name)
                    .collect()
            };
            assert_eq!(order(&export.files[0].contents), order(theirs));
            assert!(export.not_exported.is_empty(), "{:?}", export.not_exported);
        }
    }

    /// SmartLists' settings are written in its class's order, enums by name
    /// however they were stored (the page posts the day of the week as a
    /// number), each `TimeSpan` as the `xs:duration` `XmlSerializer` reads,
    /// and a list as `<string>` entries; nulls are left out, which
    /// `XmlSerializer` reads back as null.
    #[test]
    fn smart_lists_settings_have_the_shape_xml_serializer_reads() {
        use ferrofin_extensions::smart_lists::EXTENSION_ID;

        let saved = r#"{"DefaultSortBy":"Name","DefaultScheduleTrigger":"weekly","DefaultScheduleTime":"06:30:00",
            "DefaultScheduleDayOfWeek":5,"DefaultScheduleInterval":"1.00:00:00","DefaultMediaTypes":["Movie","Episode"],
            "UserAgentMode":"Custom","CustomUserAgent":"Agent/1.0"}"#;
        let export = export_defaults(EXTENSION_ID, saved);
        let [file] = export.files.as_slice() else {
            panic!("{:?}", export.files);
        };
        assert_eq!(
            file.path,
            "plugins/configurations/Jellyfin.Plugin.SmartLists.xml"
        );
        let written = members(&file.contents);
        for (member, value) in [
            ("DefaultSortBy", "Name"),
            ("DefaultListType", "Playlist"),
            ("DefaultAutoRefresh", "OnLibraryChanges"),
            ("DefaultScheduleTrigger", "Weekly"),
            ("DefaultScheduleTime", "PT6H30M"),
            ("DefaultScheduleDayOfWeek", "Friday"),
            ("DefaultScheduleInterval", "P1D"),
            ("UserAgentMode", "Custom"),
            ("CustomUserAgent", "Agent/1.0"),
            ("ProcessingBatchSize", "300"),
        ] {
            assert_eq!(
                written.get(member).map(String::as_str),
                Some(value),
                "{member}"
            );
        }
        assert!(
            file.contents.contains(
                "<DefaultMediaTypes>\n    <string>Movie</string>\n    <string>Episode</string>\n  </DefaultMediaTypes>"
            ),
            "{}",
            file.contents
        );
        for null in [
            "DefaultHideWhenEmpty",
            "AllowedUserPageUsers",
            "MdbListApiKey",
        ] {
            assert!(!file.contents.contains(null), "{null}: {}", file.contents);
        }
        let order: Vec<String> = ferrofin_common::config_import::parse(&file.contents)
            .expect("parses")
            .children
            .into_iter()
            .map(|c| c.name)
            .collect();
        let expected: Vec<&str> = SMART_LISTS
            .iter()
            .copied()
            .filter(|m| order.iter().any(|o| o == m))
            .collect();
        assert_eq!(order, expected);
        assert!(export.not_exported.is_empty(), "{:?}", export.not_exported);
    }

    /// The export of the plugin `id`'s settings `saved`, over its registered
    /// defaults.
    fn export_defaults(id: Uuid, saved: &str) -> ConfigExport {
        let counterpart = counterparts()
            .into_iter()
            .find(|c| c.id == id)
            .expect("a counterpart");
        let registered = registered();
        let (_, _, defaults) = registered
            .iter()
            .find(|(i, ..)| *i == id)
            .expect("registered");
        let defaults = object(defaults);
        let mut settings = defaults.clone();
        settings.extend(object(saved.as_bytes()));
        let mut export = ConfigExport::default();
        export_plugin(&counterpart.document, &settings, &defaults, &mut export).expect("writes");
        export
    }

    /// A settings document's members, by name.
    fn members(xml: &str) -> std::collections::BTreeMap<String, String> {
        let root = ferrofin_common::config_import::parse(xml).expect("parses");
        assert_eq!(root.name, "PluginConfiguration");
        root.children
            .into_iter()
            .map(|c| (c.name, c.text))
            .collect()
    }

    /// A server setting outranks the plugin's own MusicBrainz server and
    /// Studio Images repository, as the providers read them; an empty one
    /// leaves the saved value.
    #[test]
    fn a_server_setting_outranks_the_plugins_own() {
        use ferrofin_providers::builtin_plugins::{MUSICBRAINZ, STUDIO_IMAGES, TMDB};

        let scratch = tempfile::tempdir().expect("tempdir");
        let mut config = Config::test_stub(scratch.path());
        config.musicbrainz_base_url = "https://mirror.example".to_owned();
        config.studios_repo_url = String::new();
        let mut settings = object(MUSICBRAINZ.default_config.as_bytes());
        assert!(outranked(&config, MUSICBRAINZ.id, &mut settings));
        assert_eq!(settings["Server"], "https://mirror.example");
        let mut settings = object(STUDIO_IMAGES.default_config.as_bytes());
        let saved = settings.clone();
        assert!(!outranked(&config, STUDIO_IMAGES.id, &mut settings));
        assert_eq!(settings, saved);
        assert!(!outranked(&config, TMDB.id, &mut settings));
    }

    /// B13 (gl-2097): JavaScript Injector's settings are written with the
    /// administrator's scripts and the registered ones left out, as an empty
    /// `PluginJavaScripts`; a setting Jellyfin's plugin lacks is not written.
    #[tokio::test]
    async fn javascript_injector_writes_the_admins_scripts_only() {
        let scratch = tempfile::tempdir().expect("tempdir");
        let config = Config::test_stub(scratch.path());
        let dir = config
            .config_dir
            .join("plugins")
            .join(ferrofin_extensions::javascript_injector::EXTENSION_ID.to_string());
        std::fs::create_dir_all(&dir).expect("dir");
        let saved = serde_json::json!({
            "CustomJavaScripts": [
                {"Name": "Banner", "Script": "a < b && c", "Src": "", "Module": false,
                 "Enabled": true, "RequiresAuthentication": false},
                {"Name": "true", "Script": "", "Src": "https://cdn.example/w.js", "Module": true,
                 "Enabled": false, "RequiresAuthentication": true},
            ],
            "PluginJavaScripts": [
                {"Name": "Ours", "Script": "x()", "Src": "", "Module": false, "Enabled": true,
                 "RequiresAuthentication": false, "Id": "ours", "PluginId": "p",
                 "PluginName": "P", "PluginVersion": "1"},
            ],
            "DisableScriptInjectionMiddleware": true,
            "AllowExternalScriptUrls": true,
            "ReplaceJellyfinLogo": false,
        });
        std::fs::write(dir.join("config.json"), saved.to_string()).expect("write");

        let export = export(&config, &[], &PathRewrite::default(), scratch.path())
            .await
            .expect("exports");

        let file = export
            .files
            .files
            .iter()
            .find(|f| f.path.ends_with("Jellyfin.Plugin.JavaScriptInjector.xml"))
            .expect("written");
        assert_eq!(
            file.contents,
            r#"<?xml version="1.0" encoding="utf-8"?>
<PluginConfiguration xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <CustomJavaScripts>
    <CustomJavaScriptEntry>
      <Enabled>true</Enabled>
      <Module>false</Module>
      <Name>Banner</Name>
      <RequiresAuthentication>false</RequiresAuthentication>
      <Script>a &lt; b &amp;&amp; c</Script>
      <Src />
    </CustomJavaScriptEntry>
    <CustomJavaScriptEntry>
      <Enabled>false</Enabled>
      <Module>true</Module>
      <Name>true</Name>
      <RequiresAuthentication>true</RequiresAuthentication>
      <Script />
      <Src>https://cdn.example/w.js</Src>
    </CustomJavaScriptEntry>
  </CustomJavaScripts>
  <PluginJavaScripts />
  <DisableScriptInjectionMiddleware>true</DisableScriptInjectionMiddleware>
  <AllowExternalScriptUrls>true</AllowExternalScriptUrls>
</PluginConfiguration>"#
        );
        assert!(
            export
                .files
                .not_exported
                .iter()
                .all(|n| n.setting != "PluginJavaScripts"),
            "{:?}",
            export.files.not_exported
        );
        // Ferrofin's own switch, off its default: reported, never written.
        assert!(
            export
                .files
                .not_exported
                .iter()
                .any(|n| n.setting == "ReplaceJellyfinLogo"),
            "{:?}",
            export.files.not_exported
        );
    }

    /// Intro Skipper's settings are written as Intro Skipper `12.0.8.0` on
    /// `jellyfin/jellyfin:12.4` wrote them (`testdata/IntroSkipper.xml`, every
    /// setting saved away from its default; `testdata/IntroSkipper.json`, what
    /// it served back), byte for byte, with `KeepExistingAnalysis`, which
    /// `c92605a` added after `12.0.8.0`, where `e29a760` declares it.
    #[test]
    fn intro_skipper_settings_have_the_shape_jellyfin_writes() {
        let export = export_defaults(
            ferrofin_extensions::intro_skipper::EXTENSION_ID,
            include_str!("testdata/IntroSkipper.json"),
        );
        let auto_detect = "  <AutoDetectIntros>false</AutoDetectIntros>\n";
        let theirs = include_str!("testdata/IntroSkipper.xml").replacen(
            auto_detect,
            &format!("{auto_detect}  <KeepExistingAnalysis>false</KeepExistingAnalysis>\n"),
            1,
        );
        assert_eq!(export.files[0].contents, theirs);
        assert!(export.not_exported.is_empty(), "{:?}", export.not_exported);
    }

    /// Intro Skipper settings the `10.11` port saved and `12.0` removed are
    /// neither written nor reported as lost (gl-2131); the others are written.
    #[tokio::test]
    async fn intro_skipper_settings_12_0_removed_are_no_loss() {
        use ferrofin_extensions::intro_skipper::{EXTENSION_ID, REMOVED_SETTINGS};

        let scratch = tempfile::tempdir().expect("tempdir");
        let config = Config::test_stub(scratch.path());
        let dir = config
            .config_dir
            .join("plugins")
            .join(EXTENSION_ID.to_string());
        std::fs::create_dir_all(&dir).expect("dir");
        let saved = serde_json::json!({
            "CacheFingerprints": false,
            "ExcludeSeries": "Old Show",
            "UseAlternativeBlackFrameAnalyzer": true,
            "MaximumIntroDuration": 90,
        });
        std::fs::write(dir.join("config.json"), saved.to_string()).expect("write");

        let export = export(&config, &[], &PathRewrite::default(), scratch.path())
            .await
            .expect("exports");

        let file = export
            .files
            .files
            .iter()
            .find(|f| f.path.ends_with("/IntroSkipper.xml"))
            .expect("written");
        let written = members(&file.contents);
        assert_eq!(written["MaximumIntroDuration"], "90");
        for setting in REMOVED_SETTINGS {
            assert!(!written.contains_key(setting), "{setting}");
        }
        assert!(
            export.files.not_exported.is_empty(),
            "{:?}",
            export.files.not_exported
        );
    }

    /// A fraction v1.6.0 or v1.6.1 saved for an Intro Skipper offset, an `int`
    /// that `XmlSerializer` cannot read a fraction into, is written rounded to
    /// the nearest whole number, halves away from zero, and reported by name
    /// (gl-2163); the other settings are written as saved.
    #[tokio::test]
    async fn intro_skipper_fractional_offsets_are_written_rounded() {
        use ferrofin_extensions::intro_skipper::EXTENSION_ID;

        let scratch = tempfile::tempdir().expect("tempdir");
        let config = Config::test_stub(scratch.path());
        let dir = config
            .config_dir
            .join("plugins")
            .join(EXTENSION_ID.to_string());
        std::fs::create_dir_all(&dir).expect("dir");
        let saved = serde_json::json!({
            "IntroStartOffset": 1.5,
            "IntroEndOffset": 0.5,
            "MaximumIntroDuration": 90,
        });
        std::fs::write(dir.join("config.json"), saved.to_string()).expect("write");

        let export = export(&config, &[], &PathRewrite::default(), scratch.path())
            .await
            .expect("exports");

        let file = export
            .files
            .files
            .iter()
            .find(|f| f.path.ends_with("/IntroSkipper.xml"))
            .expect("written");
        let written = members(&file.contents);
        assert_eq!(written["IntroStartOffset"], "2");
        assert_eq!(written["IntroEndOffset"], "1");
        assert_eq!(written["MaximumIntroDuration"], "90");
        let rounded: Vec<(&str, &str)> = export
            .rounded
            .iter()
            .map(|(plugin, setting)| (plugin.as_str(), setting.as_str()))
            .collect();
        assert_eq!(
            rounded,
            [
                ("Intro Skipper", "IntroEndOffset"),
                ("Intro Skipper", "IntroStartOffset")
            ]
        );
    }

    /// OpenSubtitles' settings under its previous id (gl-2109), on a data
    /// directory no start has moved them on, are the ones written, and its
    /// old directory is no plugin without a counterpart; once moved, the new
    /// id's are written, and neither file is copied as it is.
    #[tokio::test]
    async fn opensubtitles_settings_under_the_previous_id_are_exported() {
        use ferrofin_providers::opensubtitles::{LEGACY_PLUGIN_ID, PLUGIN_ID};

        let scratch = tempfile::tempdir().expect("tempdir");
        let config = Config::test_stub(scratch.path());
        let state = config.config_dir.join("plugins");
        let write = |id: Uuid, user: &str| {
            std::fs::create_dir_all(state.join(id.to_string())).expect("dir");
            std::fs::write(
                state.join(id.to_string()).join("config.json"),
                serde_json::json!({ "Username": user }).to_string(),
            )
            .expect("write");
        };
        let exported_user = |export: &PluginsExport| {
            let file = export
                .files
                .files
                .iter()
                .find(|f| f.path.ends_with("Jellyfin.Plugin.OpenSubtitles.xml"))
                .expect("written");
            members(&file.contents)["Username"].clone()
        };

        write(LEGACY_PLUGIN_ID, "before the move");
        let before = export(&config, &[], &PathRewrite::default(), scratch.path())
            .await
            .expect("exports");
        assert_eq!(exported_user(&before), "before the move");
        assert!(
            before.without_counterpart.is_empty(),
            "{:?}",
            before.without_counterpart
        );

        write(PLUGIN_ID, "after the move");
        let after = export(&config, &[], &PathRewrite::default(), scratch.path())
            .await
            .expect("exports");
        assert_eq!(exported_user(&after), "after the move");
        assert!(
            after.without_counterpart.is_empty(),
            "{:?}",
            after.without_counterpart
        );
        let skipped = settings_files(&config);
        for id in [PLUGIN_ID, LEGACY_PLUGIN_ID] {
            let file = state.join(id.to_string()).join("config.json");
            assert!(skipped.contains(&file), "{}", file.display());
        }
    }

    /// MusicBrainz's settings are written with the server setting in effect,
    /// `Server` before `RateLimit`: upstream's `RateLimit` setter raises a
    /// value under 1 to 1 while `Server` is still the default, and
    /// `XmlSerializer` sets members in document order.
    #[tokio::test]
    async fn an_outranking_server_setting_is_written_before_the_rate_limit() {
        let scratch = tempfile::tempdir().expect("tempdir");
        let mut config = Config::test_stub(scratch.path());
        config.musicbrainz_base_url = "https://mirror.example".to_owned();
        config.studios_repo_url = String::new();
        let state = config.config_dir.join("plugins");
        let id = ferrofin_providers::builtin_plugins::MUSICBRAINZ
            .id
            .to_string();
        std::fs::create_dir_all(state.join(&id)).expect("dir");
        std::fs::write(state.join(&id).join("config.json"), r#"{"RateLimit":0.5}"#).expect("write");
        let export = export(&config, &[], &PathRewrite::default(), scratch.path())
            .await
            .expect("exports");
        let file = export
            .files
            .files
            .iter()
            .find(|f| f.path.ends_with("Jellyfin.Plugin.MusicBrainz.xml"))
            .expect("written");
        let server = file
            .contents
            .find("<Server>https://mirror.example</Server>");
        let rate = file.contents.find("<RateLimit>0.5</RateLimit>");
        assert!(
            server.is_some() && rate.is_some() && server < rate,
            "{}",
            file.contents
        );
        assert_eq!(export.written, ["MusicBrainz"]);
    }

    /// LDAP-Auth's certificate under a directory the export copies moves with
    /// it; one outside stays and is reported.
    #[tokio::test]
    async fn ldap_certificate_paths_move_with_the_copy() {
        let scratch = tempfile::tempdir().expect("tempdir");
        let config = Config::test_stub(scratch.path());
        let id = ferrofin_extensions::ldap_auth::EXTENSION_ID.to_string();
        let dir = config.config_dir.join("plugins").join(&id);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("config.json"),
            r#"{"LdapClientCertPath":"/srv/ff/certs/client.pem","LdapRootCaPath":"/etc/ssl/ca.pem"}"#,
        )
        .expect("write");
        let paths = PathRewrite {
            moves: vec![("/srv/ff".to_owned(), "/config".to_owned())],
            ..PathRewrite::default()
        };
        let export = export(&config, &[], &paths, scratch.path())
            .await
            .expect("exports");
        let ldap = export
            .files
            .files
            .iter()
            .find(|f| f.path.ends_with("LDAP-Auth.xml"))
            .expect("written");
        assert!(
            ldap.contents
                .contains("<LdapClientCertPath>/config/certs/client.pem</LdapClientCertPath>"),
            "moved"
        );
        assert!(
            ldap.contents
                .contains("<LdapRootCaPath>/etc/ssl/ca.pem</LdapRootCaPath>")
        );
        assert_eq!(export.host_paths, ["LdapRootCaPath"]);
    }

    /// The uid map takes the form `Guid` writes; a link of another provider
    /// is not LDAP-Auth's.
    #[test]
    fn ldap_users_are_the_ldap_links() {
        let link = |provider: &str, user: &str, subject: &str| IdentityLink {
            provider_id: provider.to_owned(),
            user_id: user.to_owned(),
            subject: subject.to_owned(),
            avatar_hash: None,
        };
        let mut settings = Map::new();
        let count = ldap_users(
            &[
                link(
                    ferrofin_extensions::ldap_auth::provider::PROVIDER_ID,
                    "6D0B2C3C-3B8C-4D5E-8F9A-0B1C2D3E4F50",
                    "ann",
                ),
                link(
                    "Ferrofin.Sso",
                    "6D0B2C3C-3B8C-4D5E-8F9A-0B1C2D3E4F51",
                    "bob",
                ),
            ],
            &mut settings,
        );
        assert_eq!(count, 1);
        assert_eq!(
            settings["LdapUsers"],
            serde_json::json!([{
                "LinkedJellyfinUserId": "6d0b2c3c-3b8c-4d5e-8f9a-0b1c2d3e4f50",
                "LdapUid": "ann",
                "ProfileImageHash": "",
            }])
        );
    }
}
