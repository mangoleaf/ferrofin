//! The words the renderer knows, and what it knows of the schema.

/// SQLite's keywords that mean the same to PostgreSQL, or that a rule rewrites.
/// A word that is neither here nor in [`REFUSED`] is a name.
const KEYWORDS: &[&str] = &[
    "ALL",
    "AND",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "COLLATE",
    "CONFLICT",
    "CROSS",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DO",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCLUDED",
    "EXISTS",
    "FALSE",
    "FILTER",
    "FROM",
    "GROUP",
    "HAVING",
    "IN",
    "INDEXED",
    "INNER",
    "INSERT",
    "INTO",
    "IS",
    "JOIN",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATERIALIZED",
    "NOT",
    "NOTHING",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "RECURSIVE",
    "RELEASE",
    "RETURNING",
    "ROLLBACK",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "THEN",
    "TO",
    "TRUE",
    "UNION",
    "UPDATE",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
    "WITH",
];

/// The keywords that stand inside an operand of a comparison. Any other ends
/// it.
const OPERAND_KEYWORDS: &[&str] = &[
    "CASE", "CAST", "COLLATE", "END", "EXCLUDED", "EXISTS", "FALSE", "FILTER", "NULL", "OVER",
    "TRUE",
];

/// SQLite's keywords no rule covers. PostgreSQL has some of them, with another
/// meaning (`CURRENT_TIMESTAMP` is no text there), another precedence
/// (`INTERSECT`) or a window frame no statement here uses.
const REFUSED: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "EXCEPT",
    "FULL",
    "GLOB",
    "GROUPS",
    "INTERSECT",
    "ISNULL",
    "MATCH",
    "NATURAL",
    "NOTNULL",
    "RAISE",
    "RANGE",
    "REGEXP",
    "RIGHT",
    "ROWS",
    "WINDOW",
];

/// Names that are a value, not a name, to PostgreSQL unless they are quoted.
const VALUES_IN_POSTGRES: &[&str] = &[
    "CURRENT_CATALOG",
    "CURRENT_ROLE",
    "CURRENT_SCHEMA",
    "CURRENT_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "SESSION_USER",
    "SYSTEM_USER",
    "USER",
];

/// The functions a statement may call, and their names on PostgreSQL. Those
/// that are PostgreSQL's own answer as SQLite's do for every argument, or a
/// rule says for which (`rules.rs`). The `ferrofin_` ones are created with the
/// schema, but for the one that says otherwise.
const FUNCTIONS: &[(&str, &str)] = &[
    ("abs", "abs"),
    ("coalesce", "coalesce"),
    ("count", "count"),
    // PostgreSQL has none: `stored_clean_value` reads what it made, or refuses it.
    ("ferrofin_clean_value", "ferrofin_clean_value"),
    ("ferrofin_lower_invariant", "ferrofin_lower_invariant"),
    ("ferrofin_now_ms", "ferrofin_now_ms"),
    ("ferrofin_random", "ferrofin_random"),
    ("ferrofin_upper_invariant", "ferrofin_upper_invariant"),
    ("group_concat", "string_agg"),
    ("instr", "strpos"),
    ("json", "ferrofin_json"),
    ("json_array", "json_build_array"),
    ("json_each", "ferrofin_json_each"),
    ("json_extract", "ferrofin_json_extract"),
    ("json_group_array", "ferrofin_json_group_array"),
    ("json_object", "json_build_object"),
    ("json_patch", "ferrofin_json_patch"),
    ("json_set", "ferrofin_json_set"),
    ("json_type", "ferrofin_json_type"),
    ("json_valid", "ferrofin_json_valid"),
    ("julianday", "ferrofin_julianday"),
    ("length", "length"),
    ("lower", "lower"),
    ("max", "max"),
    ("min", "min"),
    ("nullif", "nullif"),
    ("pg_advisory_xact_lock", "pg_advisory_xact_lock"),
    ("pg_notify", "pg_notify"),
    ("printf", "ferrofin_printf"),
    ("row_number", "row_number"),
    ("substr", "substr"),
    ("sum", "sum"),
    ("typeof", "ferrofin_typeof"),
    ("upper", "upper"),
];

/// The boolean columns, per table: `0`/`1` in SQLite, `BOOLEAN` in PostgreSQL.
const BOOLEAN_COLUMNS: &[(&str, &[&str])] = &[
    (
        "BaseItems",
        &[
            "IsFolder",
            "IsInMixedFolder",
            "IsLocked",
            "IsMovie",
            "IsRepeat",
            "IsSeries",
            "IsVirtualItem",
        ],
    ),
    ("Devices", &["IsActive"]),
    (
        "DisplayPreferences",
        &["EnableNextVideoInfoOverlay", "ShowBackdrop", "ShowSidebar"],
    ),
    (
        "FerrofinIntroSkipperSeasonOverrides",
        &[
            "PreviewFromCreditsEnd",
            "PreviewFromCreditsEndRecommended",
            "SubtitlePreviewDetection",
            "SubtitleRecapDetection",
        ],
    ),
    ("FerrofinIntroSkipperSegments", &["IsUserProvided"]),
    (
        "FerrofinLiveTvPrograms",
        &[
            "IsHD",
            "IsKids",
            "IsLive",
            "IsMovie",
            "IsNew",
            "IsNews",
            "IsPremiere",
            "IsRepeat",
            "IsSeries",
            "IsSports",
        ],
    ),
    (
        "FerrofinLiveTvRecordings",
        &[
            "IsKids",
            "IsLive",
            "IsMovie",
            "IsNews",
            "IsPremiere",
            "IsRepeat",
            "IsSeries",
            "IsSports",
        ],
    ),
    ("FerrofinPlaylistShares", &["CanEdit"]),
    ("FerrofinPlaylists", &["OpenAccess"]),
    (
        "FerrofinUserDataRetentionSnapshots",
        &["IsFavorite", "Likes", "Played"],
    ),
    (
        "ItemDisplayPreferences",
        &["RememberIndexing", "RememberSorting"],
    ),
    (
        "MediaStreamInfos",
        &[
            "BlPresentFlag",
            "ElPresentFlag",
            "Hdr10PlusPresentFlag",
            "IsAnamorphic",
            "IsAvc",
            "IsDefault",
            "IsExternal",
            "IsForced",
            "IsHearingImpaired",
            "IsInterlaced",
            "IsOriginal",
            "RpuPresentFlag",
        ],
    ),
    ("Permissions", &["Value"]),
    ("UserData", &["IsFavorite", "Likes", "Played"]),
    (
        "Users",
        &[
            "DisplayCollectionsView",
            "DisplayMissingEpisodes",
            "EnableAutoLogin",
            "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay",
            "EnableUserPreferenceAccess",
            "HidePlayedInLatest",
            "MustUpdatePassword",
            "PlayDefaultAudioTrack",
            "RememberAudioSelections",
            "RememberSubtitleSelections",
        ],
    ),
];

/// The names in [`BOOLEAN_COLUMNS`] that are another type in another table.
const BOOLEAN_ELSEWHERE_NOT: &[&str] = &["Value"];

/// The tables whose rows PostgreSQL numbers in the order they were inserted
/// (`"FerrofinSeq"`), because a statement reads them by `rowid`.
const SEQUENCED_TABLES: &[&str] = &[
    "BaseItemImageInfos",
    "BaseItems",
    "FerrofinLiveTvListingProviders",
    "FerrofinLiveTvSeriesTimers",
    "FerrofinLiveTvTimers",
    "FerrofinLiveTvTunerHosts",
    "FerrofinPlaylistShares",
];

/// Whether `list` holds `word`, in any case.
fn holds(list: &[&str], word: &str) -> bool {
    list.iter().any(|entry| entry.eq_ignore_ascii_case(word))
}

pub(super) fn is_keyword(word: &str) -> bool {
    holds(KEYWORDS, word)
}

pub(super) fn is_operand_keyword(word: &str) -> bool {
    holds(OPERAND_KEYWORDS, word)
}

pub(super) fn is_refused(word: &str) -> bool {
    holds(REFUSED, word)
}

/// Whether the name `word`, which has no quotes, needs them on PostgreSQL. It
/// folds a bare name to lower case, where SQLite ignores the case.
pub(super) fn needs_quotes(word: &str) -> bool {
    word.bytes().any(|byte| byte.is_ascii_uppercase()) || holds(VALUES_IN_POSTGRES, word)
}

/// The columns that are `DOUBLE PRECISION`. As text, 2 is `2.0` in SQLite and `2`
/// in PostgreSQL.
pub(super) const FRACTIONS: &[&str] = &[
    "AverageFrameRate",
    "CommunityRating",
    "CriticRating",
    "End",
    "EndHour",
    "LUFS",
    "Level",
    "NormalizationGain",
    "Rating",
    "RealFrameRate",
    "Start",
    "StartHour",
];

/// The columns a statement casts to `BIGINT`, each one a whole number in every
/// table that has it.
pub(super) const WHOLE_NUMBERS: &[&str] = &["RunTimeTicks"];

/// PostgreSQL's name of a function a statement may call.
pub(super) fn postgres_function(name: &str) -> Option<&'static str> {
    FUNCTIONS
        .iter()
        .find(|(sqlite, _)| sqlite.eq_ignore_ascii_case(name))
        .map(|&(_, postgres)| postgres)
}

/// Whether the column is a boolean. `None`: its name is a boolean's in one
/// table and not in another, and `table` is not known.
pub(super) fn is_boolean_column(table: Option<&str>, column: &str) -> Option<bool> {
    let mut tables = BOOLEAN_COLUMNS
        .iter()
        .filter(|(_, columns)| columns.contains(&column))
        .map(|&(table, _)| table)
        .peekable();
    if tables.peek().is_none() {
        Some(false)
    } else if BOOLEAN_ELSEWHERE_NOT.contains(&column) {
        table.map(|table| tables.any(|boolean| boolean == table))
    } else {
        Some(true)
    }
}

pub(super) fn is_sequenced(table: &str) -> bool {
    SEQUENCED_TABLES.contains(&table)
}
