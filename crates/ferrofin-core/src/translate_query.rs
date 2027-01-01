//! `InternalItemsQuery` → SQL, built with a [`QueryBuilder`].
//!
//! Port of `BaseItemRepository.TranslateQuery` /
//! `BaseItemRepository.QueryBuilding` (the EF-Core LINQ predicate pipeline).
//! Where the C# composes `IQueryable<BaseItemEntity>.Where(e => …)` lambdas,
//! this walks the same filter fields and appends `AND`-joined predicates to a
//! `WHERE` clause over the `BaseItems` table (aliased `bi`), then an `ORDER BY`
//! and `LIMIT`/`OFFSET`. The resulting builder can be finished into a
//! `query_as::<_, BaseItemEntity>()` (full rows), a `SELECT "Id"` (id-only), or a
//! `SELECT COUNT(*)` (counts) — see [`QueryShape`].
//!
//! Faithfulness and scope. The scalar-column filters, type include/exclude,
//! parent / ancestor / top-parent, provider-id presence, name/date/numeric
//! ranges, `ItemValues` joins (genres, tags, studios, artists, album-artists,
//! genre/studio ids), `UserData` predicates (favorite / played / liked /
//! resumable — the last with v12's Series/Season descendant roll-up), and the
//! ordering table are ported directly, as are 12.1's stream-language filters
//! (`AudioLanguages` / `SubtitleLanguages`), `HasSubtitles`, the four
//! `HasNo*TrackWithLanguage` filters and `HasChapterImages` with v12's
//! alternate-version and folder roll-up
//! (`push_item_version_or_folder_matching`), `OfficialRatings`,
//! `HasOfficialRating`, `VideoTypes`, `Is3D`, `IsPlaceHolder` and the four
//! extras filters (`HasTrailer`, `HasThemeSong`, `HasThemeVideo`,
//! `HasSpecialFeature`, with `WithPrimaryVersions`) with v12's
//! item-or-descendant roll-up (`push_item_or_descendant_matching`), the
//! provider-id maps (`WhereProviderMatch`), `TrailerTypes`, `HasDeadParentId`,
//! `SeriesStatuses`, the parental-rating chain, and the resolution filters
//! (`IsHD` / `Is4K`, `Min`/`Max` `Width`/`Height`) with v12's
//! `VersionsMatchingDimension` and, for `IsHD` / `Is4K`, the folder
//! descendant roll-up. The played filter and sort keys take v12.2's
//! `BuildIsPlayedFilter` folder roll-up (`push_is_played`).
//!
//! `Guid` columns are stored as UPPERCASE hyphenated `TEXT` and datetimes as
//! `yyyy-MM-dd HH:mm:ss.FFFFFFF` (Jellyfin's canonical storage formats), so
//! identity binds use [`guid_to_db`] and datetime binds use [`datetime_to_db`]
//! — byte-identical to Jellyfin-written rows under SQLite `BINARY` collation.

use ferrofin_util::sort_name::create_sort_name;
use ferrofin_util::string_extensions::{lower_invariant, remove_diacritics};

use ferrofin_db::enums::{ItemValueType, LinkedChildType, MediaStreamTypeEntity};
use ferrofin_db::sql::{Backend, Bind, QueryBuilder};
use ferrofin_db::store::{datetime_to_db, guid_to_db};
use ferrofin_model::data::{BaseItemKind, MediaType};
use ferrofin_model::dto::SortOrder;
use ferrofin_model::live_tv::ItemSortBy;
use uuid::Uuid;

use crate::item_type_lookup::stored_type_name;
use crate::text_util::get_clean_value;
use ferrofin_traits::options::{DescendantQueryRoots, InternalItemsQuery};

/// The placeholder item id seeded by the initial migration; every real query
/// excludes it (C# `PlaceholderId`).
pub(crate) const PLACEHOLDER_ID: &str = "00000000-0000-0000-0000-000000000001";

/// The literal of [`ALTERNATE_VERSION_HIDDEN`], for statements built with
/// `concat!`.
macro_rules! alternate_version_hidden {
    () => {
        r#" AND (bi."PrimaryVersionId" IS NULL OR NOT EXISTS (SELECT 1 FROM "BaseItems" p WHERE p."Id" = bi."PrimaryVersionId" AND p."TopParentId" IS bi."TopParentId"))"#
    };
}
pub(crate) use alternate_version_hidden;

/// 12.1 `ApplyAlternateVersionFiltering`: keep a row unless it is a version
/// of a primary that still exists in the same library.
pub(crate) const ALTERNATE_VERSION_HIDDEN: &str = alternate_version_hidden!();

/// The "unowned" predicate. C# treats `OwnerId = Guid.Empty` as "no owner": a
/// real Jellyfin database stores the ZERO GUID on virtually every row
/// (adopted-DB evidence), while Ferrofin's writer leaves the column NULL — every
/// ownership predicate must accept both spellings of "unowned" or an adopted
/// library filters to nothing.
pub(crate) const NO_OWNER: &str =
    r#"(bi."OwnerId" IS NULL OR bi."OwnerId" = '00000000-0000-0000-0000-000000000000')"#;

/// Whether [`push_access_filter`]'s library scope may drive the statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TopParentTerm {
    /// A plain `TopParentId IN (…)`, which the planner may seek on.
    Seek,
    /// `+TopParentId IN (…)`: a residual check on a row the statement reaches
    /// another way. A `CROSS JOIN` aggregate that probes `BaseItems` by its
    /// primary key would otherwise switch to a `(Type, TopParentId, Id)` index
    /// and probe once per type and library.
    Residual,
}

/// Pushes C# `ApplyAccessFiltering` (v12.2 `BaseItemRepository.QueryBuilding.cs:
/// 459-477`) on `bi`, each term opening with ` AND `: the libraries in
/// `top_parents` (`ApplyTopParentFiltering`; none, no scope), the filter's
/// parental restrictions, and, unless the filter includes owned items, a
/// version only while its primary is not in the same library
/// ([`ALTERNATE_VERSION_HIDDEN`]) and no owned non-extra ([`NO_OWNER`]
/// accepts the zero GUID a Jellyfin database stores on every unowned row).
///
/// No item-by-name type is exempt from the library scope: the callers name
/// none in `IncludeItemTypes`.
pub(crate) fn push_access_filter(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    top_parents: &[Uuid],
    term: TopParentTerm,
) {
    if !top_parents.is_empty() {
        qb.push(" AND ");
        let column = match term {
            TopParentTerm::Seek => r#"bi."TopParentId""#,
            TopParentTerm::Residual => r#"+bi."TopParentId""#,
        };
        push_in_list(qb, column, &to_guid_strings(top_parents));
    }
    append_parental_restrictions(qb, filter, "bi");
    if !filter.include_owned_items {
        qb.push(ALTERNATE_VERSION_HIDDEN)
            .push(" AND (")
            .push(NO_OWNER)
            .push(r#" OR bi."ExtraType" IS NOT NULL)"#);
    }
}

/// HD/UHD resolution thresholds used by the `IsHD` / `Is4K` filters
/// (C# `HDWidth` / `UHDWidth` / `UHDHeight`).
const HD_WIDTH: i64 = 1200;
const UHD_WIDTH: i64 = 3800;
const UHD_HEIGHT: i64 = 2100;

/// What the translated query selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryShape {
    /// Select every column (`SELECT bi.*`) — materializes `BaseItemEntity` rows.
    /// An ungrouped page with a positive limit, resume queries aside, sorts its
    /// rows' keys first (`KEYS_PAGE`).
    FullRows,
    /// Select only the id column (`SELECT bi."Id"`).
    IdsOnly,
    /// Select the id and clean-name columns (`SELECT bi."Id", bi."CleanName"`) —
    /// the by-name resolvers' projection, which needs the join key back but not
    /// the row.
    IdAndCleanName,
    /// Select `COUNT(*)` over the ungrouped row set — no `ORDER BY` / paging.
    ///
    /// This is C# `GetCount` / `GetItemCounts`, which run `TranslateQuery`
    /// **without** `ApplyGroupingFilter` ("Hack for right now since we
    /// currently don't support filtering out these duplicates within a
    /// query"), so `/Items/Counts` reports rows, not titles.
    Count,
    /// Select `COUNT(*)` over the same row set the paged query returns — the
    /// `TotalRecordCount` of C# `GetItems`, which counts `dbQuery` *after*
    /// `ApplyGroupingFilter`. It must agree with the page it labels.
    GroupedCount,
    /// Select `bi."Type", COUNT(*)` grouped by type — the per-type counts in one
    /// query, without materializing every matching row. No `ORDER BY` / paging.
    TypeCounts,
    /// [`QueryShape::FullRows`] for a page that is counted, or a movie page in
    /// its default order: when `page_carries_total`, each row also carries,
    /// in the `PAGE_TOTAL` column, the total [`QueryShape::GroupedCount`]
    /// counts for the same filter.
    CountedRows,
    /// Select the columns of `EPISODE_ORDER_SELECT`: the rows and order of
    /// [`QueryShape::FullRows`], with only the columns a season's episode
    /// filter and its sorts read.
    EpisodeOrder,
}

/// [`push_group_head`]'s representative of a group, for statements built
/// with `concat!`. PostgreSQL's text knows a list of them by the name `"rep"`
/// (`array_of_ids` in `ferrofin_db::sql::render`).
macro_rules! group_representative {
    () => {
        r#"SELECT COALESCE(MIN(CASE WHEN bi."PrimaryVersionId" IS NULL THEN bi."Id" END), MIN(bi."Id")) AS "rep""#
    };
}

/// The [`QueryShape::EpisodeOrder`] projection: what `FilterEpisodesBySeason`,
/// `AiredEpisodeOrderComparer` and season 0's `SortNameComparer` read of an
/// episode or season row. `Data` is
/// read only for its `Airs*` members, so a blob that spells no `"Airs` key
/// literally is left out: both parsers read all three as absent from it,
/// valid or not. (A key written with a `\u` escape would be missed; no
/// writer, serde_json or System.Text.Json, escapes a letter.)
const EPISODE_ORDER_SELECT: &str = r#"SELECT bi."Id", bi."Type", bi."ParentId", bi."SeasonId",
    bi."ChannelId", bi."Path", bi."IndexNumber", bi."ParentIndexNumber", bi."PremiereDate",
    bi."PresentationUniqueKey", bi."SortName",
    CASE WHEN instr(bi."Data", '"Airs') > 0 THEN bi."Data" END AS "Data""#;

/// Whether this query collapses merged versions into one row — C#
/// `BaseItemRepository.EnableGroupByPresentationUniqueKey`.
///
/// A `PresentationUniqueKey` is shared by every version of the same title, so
/// grouping on it is how upstream shows one entry for a movie that exists in
/// four cuts. The conditions are upstream's, in order: the caller must not have
/// turned grouping off, must not be grouping by *series* key instead, must not
/// have asked for one specific key, and there must be a user — and then either
/// no kind filter at all, or one of the six kinds that can have versions.
pub(crate) fn group_by_presentation_unique_key(filter: &InternalItemsQuery) -> bool {
    // A resume query surfaces the version that was actually PLAYED, which may be
    // an alternate sharing the primary's presentation key — and the predicate
    // above deliberately keeps alternates for exactly that reason. Grouping
    // would then collapse the surfaced version straight back onto the primary,
    // whose user data has no playback position, and the row would come back
    // with no progress on it.
    //
    // 10.11.8 has this bug; upstream fixed it afterwards, in the released
    // `EnableGroupByPresentationUniqueKey` on master, with the same reasoning
    // (and `0fb042b740` for the predicate half, which Ferrofin already had).
    // Taken deliberately, under the project's "don't port Jellyfin bugs" rule
    // — Ferrofin diverges from 10.11.8 here, toward the answer upstream itself
    // now gives.
    if filter.is_resumable == Some(true) {
        return false;
    }
    if !filter.group_by_presentation_unique_key
        || filter.group_by_series_presentation_unique_key
        || non_blank(filter.presentation_unique_key.as_ref()).is_some()
        || filter.user.is_none()
    {
        return false;
    }
    filter.include_item_types.is_empty()
        || filter.include_item_types.iter().any(|k| {
            matches!(
                k,
                BaseItemKind::Episode
                    | BaseItemKind::Video
                    | BaseItemKind::Movie
                    | BaseItemKind::MusicVideo
                    | BaseItemKind::Series
                    | BaseItemKind::Season
            )
        })
}

/// Whether this is a plain listing of a scope that names few items, whatever
/// the size of the server: the recursive parent is a series, a season, an album
/// or an artist, or the items are those credited to some artists.
/// [`build_query_on`] then reads them by id
/// ([`InternalItemsQuery::drive_from_parent_subtree`]) on SQLite, which
/// otherwise reads every item of the kind and tests each: for one artist's
/// songs, 62 ms against 1 with 32,000 tracks (gl-2144). PostgreSQL plans the
/// test per item as the same semi-join, so its statement stays as it is.
///
/// Plain: no filter that [`InternalItemsQuery::has_filters`] counts but the
/// kinds, the credited artists, audio or video, files only, not missing or
/// virtual, and the played state. Any other may find a few rows by an index of
/// its own, where the scope can hold thousands: the favourites of a series of
/// 6,000 episodes would go from 37,000 SQLite steps to 137,000. The other scopes
/// keep the test per item for the same reason: a folder's subtree (an artist's
/// tracks in it too), a genre, a studio, and an artist's items of other kinds
/// (the album artist of the compilations has thousands of tracks to read for a
/// few hundred albums). So do rows that are neither grouped, and so tie by id,
/// nor listed as [`lists_songs_or_albums_as_stored`] says.
fn scope_holds_few(filter: &InternalItemsQuery) -> bool {
    let kinds = &filter.include_item_types;
    let below_few = filter.recursive
        && !filter.parent_id.is_nil()
        && matches!(
            filter.parent_type,
            Some(
                BaseItemKind::Series
                    | BaseItemKind::Season
                    | BaseItemKind::MusicAlbum
                    | BaseItemKind::MusicArtist
            )
        );
    // A library parent is a `TopParentId` list by now, so this is a folder.
    let by_artists = filter.parent_id.is_nil()
        && !(filter.artist_ids.is_empty()
            && filter.album_artist_ids.is_empty()
            && filter.contributing_artist_ids.is_empty())
        && (kinds.is_empty() || kinds.contains(&BaseItemKind::Audio));
    if !(below_few || by_artists) {
        return false;
    }
    let if_set = |flag: Option<bool>| flag.filter(|&set| set);
    let plain = !InternalItemsQuery {
        include_item_types: Vec::new(),
        artist_ids: Vec::new(),
        album_artist_ids: Vec::new(),
        contributing_artist_ids: Vec::new(),
        media_types: filter
            .media_types
            .iter()
            .filter(|media| !matches!(media, MediaType::Audio | MediaType::Video))
            .copied()
            .collect(),
        is_played: None,
        is_folder: if_set(filter.is_folder),
        is_missing: if_set(filter.is_missing),
        is_virtual_item: if_set(filter.is_virtual_item),
        ..filter.clone()
    }
    .has_filters();
    plain && (group_by_presentation_unique_key(filter) || lists_songs_or_albums_as_stored(filter))
}

/// Whether the songs or albums of a user's listing, which are never grouped,
/// tie by library and then as stored: the order of
/// `IX_BaseItems_Type_TopParentId_StartDate`. SQLite reads them by that index,
/// or by one with the same ties, unless one of these filters or sorts brings
/// another.
fn lists_songs_or_albums_as_stored(filter: &InternalItemsQuery) -> bool {
    let sorted_by = |key| filter.order_by.iter().any(|(by, _)| *by == key);
    filter.user.is_some()
        && matches!(
            filter.include_item_types[..],
            [BaseItemKind::Audio | BaseItemKind::MusicAlbum]
        )
        && filter.is_folder.is_none()
        && filter.is_missing.is_none()
        && filter.is_virtual_item.is_none()
        && !sorted_by(ItemSortBy::StartDate)
        && !sorted_by(ItemSortBy::IsFolder)
        && sorted_by(ItemSortBy::ParentIndexNumber) == sorted_by(ItemSortBy::IndexNumber)
}

/// `Folder.Children` uses cached physical children (each physical folder in
/// its saved order), then `GetLinkedChildren` appends every link kind in its
/// saved order. Membership is deduplicated before visibility/filtering; no
/// request predicates, grouping, count or paging belong to this loader.
///
/// The rows come in no order, because the databases sort a few thousand whole
/// rows through a temporary file (gl-2340). `get_folder_children` sorts them by
/// the places of their folder, their link and their storage beside each row.
///
/// The outer `BaseItems` is sought by the two sets' ids; without that id list
/// it was scanned whole (gl-2149).
pub(crate) fn build_folder_children_query(
    parent: Uuid,
    physical_folders: &[Uuid],
    include_linked: bool,
) -> QueryBuilder<'static> {
    let parents: Vec<_> = std::iter::once(parent)
        .chain(physical_folders.iter().copied().filter(|id| *id != parent))
        .collect();
    let mut qb = QueryBuilder::new(
        r#"WITH physical AS (SELECT bi."Id",
        CASE bi."ParentId" "#,
    );
    for (index, id) in parents.iter().enumerate() {
        qb.push("WHEN ")
            .push_bind(guid_to_db(*id))
            .push(" THEN ")
            .push_bind(i64::try_from(index).unwrap_or(i64::MAX))
            .push(" ");
    }
    qb.push(r#"END AS bucket FROM "BaseItems" bi WHERE "#);
    push_in_list(&mut qb, r#"bi."ParentId""#, &to_guid_strings(&parents));
    // The cached repository query hides owned non-extras and existing
    // alternate versions; the separately resolved links do not apply those
    // default query restrictions.
    append_predicates(&mut qb, &InternalItemsQuery::default());
    qb.push(
        r#"), linked AS (SELECT "ChildId", MIN("SortOrder") AS position
        FROM "LinkedChildren" WHERE "ParentId" = "#,
    )
    .push_bind(guid_to_db(parent));
    if !include_linked {
        qb.push(" AND 0 = 1");
    }
    qb.push(
        r#" GROUP BY "ChildId")
        SELECT bi.*, (p."Id" IS NULL) AS "_FolderLinked", p.bucket AS "_FolderBucket",
        l.position AS "_FolderPosition", bi.rowid AS "_FolderStored"
        FROM "BaseItems" bi LEFT JOIN physical p ON p."Id" = bi."Id"
        LEFT JOIN linked l ON l."ChildId" = bi."Id"
        WHERE bi."Id" <> "#,
    )
    .push_bind(PLACEHOLDER_ID)
    .push(r#" AND bi."Id" IN (SELECT "Id" FROM physical UNION ALL SELECT "ChildId" FROM linked)"#);
    qb
}

/// [`build_query_on`] for SQLite. For tests: the server passes the database it runs on.
#[must_use]
pub fn build_query(filter: &InternalItemsQuery, shape: QueryShape) -> QueryBuilder<'static> {
    build_query_on(Backend::Sqlite, filter, shape)
}

/// Builds the full translated statement for `filter` in the requested shape.
///
/// The returned [`QueryBuilder`] is ready to `.build_query_as()` /
/// `.build_query_scalar()`. Ordering and paging are appended for
/// [`QueryShape::FullRows`], [`QueryShape::CountedRows`],
/// [`QueryShape::IdsOnly`], [`QueryShape::IdAndCleanName`] and
/// [`QueryShape::EpisodeOrder`]; the count shapes stop after the `WHERE`
/// clause.
///
/// `backend` is the database the statement runs on. Only the text of the `IsPlayed`
/// filter depends on it ([`start_statement`]).
#[must_use]
#[allow(clippy::too_many_lines)] // every shape's statement, in the statement's order
pub fn build_query_on(
    backend: Backend,
    filter: &InternalItemsQuery,
    shape: QueryShape,
) -> QueryBuilder<'static> {
    if filter.collapse_box_set_items == Some(true)
        && !matches!(shape, QueryShape::Count | QueryShape::TypeCounts)
    {
        return build_box_set_query(backend, filter, shape);
    }
    let by_id =
        (backend == Backend::Sqlite && scope_holds_few(filter)).then(|| InternalItemsQuery {
            drive_from_parent_subtree: true,
            ..filter.clone()
        });
    let filter = by_id.as_ref().unwrap_or(filter);
    let page_movie_keys =
        matches!(shape, QueryShape::FullRows | QueryShape::CountedRows) && pages_movie_keys(filter);
    // Grouping belongs to the row-returning shapes and to the total that
    // labels them; see [`QueryShape::Count`] for why the count shapes are out.
    let groups = !matches!(shape, QueryShape::Count | QueryShape::TypeCounts)
        && group_by_presentation_unique_key(filter);
    // A box-set collapse returned above, so these are [`page_carries_total`]'s
    // grouped pages.
    let counted_groups = shape == QueryShape::CountedRows && groups && !page_movie_keys;
    let resume_user = resume_user(filter);
    // Not the resume shapes: their own pins drive them from the user's rows.
    let keys_page = shape == QueryShape::FullRows
        && !groups
        && filter.limit.is_some_and(|limit| limit > 0)
        && resume_user.is_none();
    let select = match shape {
        // One row per presentation key: the representative's id and sort
        // keys. A single `MIN` makes the bare columns those of its row
        // (SQLite's documented rule for a lone `min()`), and the `'0'`/`'1'`
        // prefix puts the primaries first, so that row is
        // [`push_group_head`]'s representative, read in the grouping pass
        // itself instead of looked up again by id.
        QueryShape::FullRows | QueryShape::CountedRows if page_movie_keys => {
            r#"WITH movie_reps AS MATERIALIZED (
                SELECT bi."Id", bi."SortName", bi."Name", bi."ProductionYear",
                    MIN(CASE WHEN bi."PrimaryVersionId" IS NULL THEN '0' ELSE '1' END || bi."Id")"#
        }
        // [`push_group_head`]'s representatives, listed once for the page
        // and for its total.
        QueryShape::CountedRows if counted_groups => {
            concat!("WITH page_reps AS MATERIALIZED (", group_representative!())
        }
        // [`KEYS_PAGE`]: the page's own statement, selecting rowids.
        QueryShape::FullRows if keys_page => r#"SELECT bi.* FROM (SELECT bi.rowid AS "RowId""#,
        QueryShape::FullRows | QueryShape::CountedRows => "SELECT bi.*",
        QueryShape::IdsOnly => r#"SELECT bi."Id""#,
        QueryShape::IdAndCleanName => r#"SELECT bi."Id", bi."CleanName""#,
        QueryShape::Count | QueryShape::GroupedCount => "SELECT COUNT(*)",
        QueryShape::TypeCounts => r#"SELECT bi."Type", COUNT(*)"#,
        QueryShape::EpisodeOrder => EPISODE_ORDER_SELECT,
    };
    let (mut qb, history) = start_statement(backend, filter, select);
    if keys_page {
        // As wide as `bi.*`: see [`BASE_ITEMS_COLUMNS`].
        for _ in 1..BASE_ITEMS_COLUMNS {
            qb.push(", NULL");
        }
    }
    if let Some(uid) = &resume_user {
        // `CROSS JOIN` and `INDEXED BY`: plan pins. The rows are the ids the
        // user's history lists, each read by its primary key
        // (`sqlite_autoindex_BaseItems_1`: `Id` is the table's only unique
        // constraint), and the whole predicate still decides which of them
        // match. Left to itself the planner walks every item of the kinds or
        // of the media types in the libraries and tests each against the
        // history, because the `IsResumable` predicate is an `OR` it cannot
        // seek through (3.7 ms against 1.4 for the twelve newest of 10,531
        // videos, the request on the bench corpus), and a counted page walks
        // them twice; with only the join order pinned, a one-library scope
        // makes it seek that library's rows of the media type for every id. A
        // resume query is never grouped
        // ([`group_by_presentation_unique_key`]), so `bi` is the joined
        // `BaseItems` in every shape.
        qb.push(" FROM ");
        let folders = resumable_folder_kinds(filter);
        if folders.is_empty() {
            push_resume_leaves(&mut qb, uid, filter, history);
        } else {
            push_resume_candidates(&mut qb, uid, &folders, filter, history);
        }
        qb.push(
            r#" AS resumed
            CROSS JOIN "BaseItems" AS bi INDEXED BY "sqlite_autoindex_BaseItems_1"
            ON bi."Id" = resumed."ItemId" WHERE "#,
        );
    } else {
        qb.push(r#" FROM "BaseItems" AS bi WHERE "#);
    }

    if page_movie_keys {
        // The grouping itself, not [`push_group_head`]'s `Id IN (…)` of it.
        qb.push(r#"bi."Id" <> "#).push_bind(PLACEHOLDER_ID);
        append_predicates_with(&mut qb, filter, history);
        // `AS bi`: the names [`append_order_by`] sorts by, over a subquery
        // the planner flattens away, so that `SCAN bi` in a plan still means
        // a scan of `BaseItems` (what the plan tests refuse).
        qb.push(
            r#" GROUP BY bi."PresentationUniqueKey"),
            movie_page AS MATERIALIZED (
                SELECT bi."Id", bi."SortName", bi."Name", bi."ProductionYear"
                FROM (SELECT * FROM movie_reps) AS bi"#,
        );
    } else if counted_groups {
        // The groups are counted where they were listed, as on a movie page,
        // and the page is read as [`push_group_head`] reads it: the caller
        // sends no second statement to group the same rows again. A group's
        // representative is one existing row of its own, so the groups number
        // what [`QueryShape::GroupedCount`] counts.
        qb.push(r#"bi."Id" <> "#).push_bind(PLACEHOLDER_ID);
        append_predicates_with(&mut qb, filter, history);
        qb.push(r#" GROUP BY bi."PresentationUniqueKey") SELECT bi.*, (SELECT COUNT(*) FROM page_reps) AS ""#)
            .push(PAGE_TOTAL)
            .push(r#"" FROM "BaseItems" AS bi WHERE bi."Id" IN (SELECT "rep" FROM page_reps)"#);
    } else if groups {
        push_group_head(&mut qb);
        append_predicates_with(&mut qb, filter, history);
        push_group_tail(&mut qb);
    } else {
        qb.push(r#"bi."Id" <> "#).push_bind(PLACEHOLDER_ID);
        append_predicates_with(&mut qb, filter, history);
    }

    match shape {
        // Aggregate shapes take no ORDER BY / paging (they collapse the row set).
        QueryShape::Count | QueryShape::GroupedCount => {}
        QueryShape::TypeCounts => {
            qb.push(r#" GROUP BY bi."Type""#);
        }
        QueryShape::FullRows
        | QueryShape::CountedRows
        | QueryShape::IdsOnly
        | QueryShape::IdAndCleanName
        | QueryShape::EpisodeOrder => {
            append_order_by(&mut qb, filter);
            if filter.ties_by_id {
                qb.push(r#", bi."Id" ASC"#);
            } else if by_id.is_some() {
                if !groups {
                    // See [`lists_songs_or_albums_as_stored`].
                    qb.push(r#", bi."TopParentId", bi.rowid"#);
                }
            } else if filter.drive_from_parent_subtree && filter.order_by.is_empty() {
                // Driven by ids, rows that tie on the sort name would come by
                // id. An album's or an artist folder's tracks came as stored.
                qb.push(", bi.rowid");
            } else if filter.drive_from_parent_subtree && !groups && !filter.ancestor_ids.is_empty()
            {
                qb.push(ANCESTOR_TIES);
            }
            if groups && !filter.ties_by_id {
                // Rows that tie on every key come by id in every shape, so a
                // list's page, its ids and its unpaged rows agree. SQLite
                // reads the representatives by id anyway, but not those of
                // the film page, which it lists by group.
                qb.push(r#", bi."Id" ASC"#);
            }
            if resume_user.is_some() && !names_leaf_media(filter) {
                qb.push(RESUME_CANDIDATE_TIES);
            }
            append_paging(&mut qb, filter);
        }
    }

    if keys_page {
        qb.push(KEYS_PAGE);
    }

    if page_movie_keys {
        // Keep the page as the outer loop: at most LIMIT full rows are read.
        // The final sort sees only the page, and sorts it by the page's own
        // keys, `Id` included.
        //
        // The groups are counted where they were built, so the page carries
        // its own total ([`PAGE_TOTAL`]) and the caller sends no second
        // statement to group the library again (4.6 ms for the page and its
        // count against 2.6, the statements alone on a copy of the bench
        // corpus database). A group's representative is one existing row, so
        // the groups number what [`QueryShape::GroupedCount`] counts.
        qb.push(r#") SELECT bi.*, (SELECT COUNT(*) FROM movie_reps) AS ""#)
            .push(PAGE_TOTAL)
            .push(
                r#"" FROM movie_page
                CROSS JOIN "BaseItems" AS bi ON bi."Id" = movie_page."Id"
                ORDER BY movie_page."SortName" ASC, movie_page."Name" ASC"#,
            );
        if filter.order_by.len() == 2 {
            qb.push(r#", movie_page."ProductionYear" ASC"#);
        }
        qb.push(r#", movie_page."Id" ASC"#);
    }

    qb
}

/// The last sort keys of a sorted list read by id from the rows below its
/// [`ancestor_ids`](InternalItemsQuery::ancestor_ids), which would leave rows
/// that tie on every key before them in the order of their ids. Tested one by
/// one, episodes sorted by their season or episode number came in the order of
/// `IX_BaseItems_Type_SeriesPresentationUniqueKey_ParentIndexNumber_IndexNumber`,
/// its key then the row, and these keys keep that order (gl-2242). Upstream
/// sorts them by no further key.
const ANCESTOR_TIES: &str =
    r#", bi."SeriesPresentationUniqueKey", bi."ParentIndexNumber", bi."IndexNumber", bi.rowid"#;

/// The last sort keys of a resume query, but for one that names its media
/// types ([`names_leaf_media`]). Rows that tie on every key before them (a
/// series or a season has no played date of its own, and a season 1 sorts as
/// "0001") reach the sorter in the order the statement reads them; before the
/// candidates drove it, a request without kinds or media types read them in
/// the order of `IX_BaseItems_TopParentId_Type_IsVirtualItem_DateCreated`, its
/// key then the row, and these keys keep that order. Upstream sorts them by no
/// further key.
pub(crate) const RESUME_CANDIDATE_TIES: &str =
    r#", bi."TopParentId", bi."Type", bi."IsVirtualItem", bi."DateCreated", bi.rowid"#;

/// Closes an ungrouped page that sorts the keys of its rows, not the rows
/// (gl-2152): [`build_query`] opens it with `SELECT bi.rowid` in a subquery
/// holding the page's own `WHERE`, `ORDER BY` and `LIMIT`, and this reads the
/// page's rows whole by rowid.
///
/// SQLite plans the subquery as it planned the full-row page, the same
/// driving loop and the same sort (`a_keys_page_keeps_the_page_loop` pins it
/// over a matrix of filters), and a `LIMIT` sort keeps rows that tie on every
/// key in the order the loop read them, so the rows and their order are the
/// full-row page's. What changes is what the sorter holds: the full-row page
/// built a whole row, `Data` included, for each row that entered its best
/// `LIMIT + OFFSET` so far; the keys page holds a rowid and `NULL`s, and reads
/// only the rows it returns.
///
/// No outer `ORDER BY`: `CROSS JOIN` keeps the page the outer loop, read in
/// its order, and each rowid finds one row. The `LIMIT` is what keeps the
/// subquery's `ORDER BY` (SQLite drops it from a joined subquery that has no
/// `LIMIT` clause), so a page with no limit stays the full-row statement. So
/// do a limit of 0 and an offset alone (`LIMIT -1`), which this change did not
/// measure as keys pages.
///
/// TODO(gl-2162): the subquery's driving loop is still the planner's choice
/// by cost; pin it, and steer the orders proven to keep tie order onto an
/// ordered index.
const KEYS_PAGE: &str =
    r#") AS page_rowids CROSS JOIN "BaseItems" AS bi ON bi.rowid = page_rowids."RowId""#;

/// The number of columns in `BaseItems`, which `bi.*` selects. The keys
/// page ([`KEYS_PAGE`]) selects as many, its rowid and `NULL`s: SQLite
/// estimates a sort's cost from the number of columns it carries, so a
/// one-column select can choose another driving index than the full-row page
/// did, which would read rows that tie on every key in another order. The
/// columns it reads differ too, which matters only to an index that covers
/// them: none holds `Id` with a sort key, and `a_keys_page_keeps_the_page_loop`
/// would show one that did.
const BASE_ITEMS_COLUMNS: usize = 72;

/// The column of a page that carries its own total ([`page_carries_total`]):
/// what [`QueryShape::GroupedCount`] would count for the same filter.
pub(crate) const PAGE_TOTAL: &str = "PageTotal";

/// Whether [`build_query`] carries the page's total ([`PAGE_TOTAL`]) in
/// [`QueryShape::CountedRows`]: a grouped page lists its groups once, and a
/// box-set collapse ([`build_box_set_query`]) its collapsed rows, for its
/// rows and for its total. An ungrouped page outside a box-set collapse
/// carries none, and the caller counts it in a second statement.
/// TODO(gl-2156): carry it there too.
pub(crate) fn page_carries_total(filter: &InternalItemsQuery) -> bool {
    filter.collapse_box_set_items == Some(true) || group_by_presentation_unique_key(filter)
}

/// Whether `filter` names media types and not `Unknown`. No series and no
/// season has one of them: neither has a media type of its own
/// (`BaseItem.MediaType` is `Unknown`; `Series` and `Season` do not override
/// it).
fn names_leaf_media(filter: &InternalItemsQuery) -> bool {
    !filter.media_types.is_empty()
        && !filter
            .media_types
            .contains(&ferrofin_model::data::MediaType::Unknown)
}

/// `_resumableFolderKinds` (v12 `BaseItemRepository.cs:66-72`): "the only
/// folder kinds whose children form a single viewing sequence, so playback
/// progress on a child rolls up to them".
const RESUMABLE_FOLDER_KINDS: [BaseItemKind; 2] = [BaseItemKind::Series, BaseItemKind::Season];

/// The stored names of the [`RESUMABLE_FOLDER_KINDS`] a resume query can
/// match, by its media types and its kinds ([`append_type_filters`]). With
/// none left, every match is a non-folder with an in-progress `UserData` row.
fn resumable_folder_kinds(filter: &InternalItemsQuery) -> Vec<String> {
    if names_leaf_media(filter) {
        return Vec::new();
    }
    let asked_for = |kind: &BaseItemKind| {
        if filter.include_item_types.is_empty() {
            !filter.exclude_item_types.contains(kind)
        } else {
            filter.include_item_types.contains(kind)
        }
    };
    stored_type_names(RESUMABLE_FOLDER_KINDS.iter().filter(|kind| asked_for(kind)))
}

/// The stored names of `kinds`, less those that have none.
fn stored_type_names<'k>(kinds: impl IntoIterator<Item = &'k BaseItemKind>) -> Vec<String> {
    kinds
        .into_iter()
        .filter_map(|kind| stored_type_name(*kind))
        .map(ToOwned::to_owned)
        .collect()
}

/// The stored id of the user whose resumable items `filter` asks for, or
/// `None` when it is no resume query or has no user.
fn resume_user(filter: &InternalItemsQuery) -> Option<String> {
    if filter.is_resumable != Some(true) {
        return None;
    }
    filter.user_id().map(guid_to_db)
}

/// The stored names of `filter`'s media types.
fn media_type_names(filter: &InternalItemsQuery) -> Vec<String> {
    filter
        .media_types
        .iter()
        .copied()
        .map(media_type_name)
        .collect()
}

/// v12.2 `GetPlayedAndTotalCountFromQuery` (`ItemCountService.cs:735-749`)
/// over the rows `filter` matches: `SELECT COUNT(*), <played count>` in one
/// statement over the row set of [`QueryShape::Count`] (ungrouped, no order),
/// each row's played state tested beside it as upstream's
/// `Select(IsPlayedBy(userId))` and `Count(isPlayed => isPlayed)` test it
/// ([`push_is_played_by`], the rule of the batch counts too). With no user on
/// `filter`, nothing is played.
///
/// For the per-item folder counts, whose `filter` holds countable leaves
/// (`IsFolder = false`) below one anchored `DescendantOfId` closure: the test
/// is never a folder's roll-up.
#[must_use]
pub(crate) fn build_leaf_played_and_total_query(
    filter: &InternalItemsQuery,
) -> QueryBuilder<'static> {
    debug_assert!(
        filter.is_folder == Some(false) && filter.descendant_of_id.is_some(),
        "the per-item count's row set: countable leaves below one folder"
    );
    let mut qb = QueryBuilder::new("SELECT COUNT(*), ");
    match filter.user_id() {
        Some(user_id) => {
            qb.push("COUNT(CASE WHEN ");
            push_is_played_by(&mut qb, r#"bi."Id""#, &guid_to_db(user_id));
            qb.push(" THEN 1 END)");
        }
        // PostgreSQL's bare `0` is an INTEGER, and a count is read as `i64`.
        None => {
            qb.push("CAST(0 AS BIGINT)");
        }
    }
    qb.push(r#" FROM "BaseItems" AS bi WHERE bi."Id" <> "#)
        .push_bind(PLACEHOLDER_ID);
    append_predicates(&mut qb, filter);
    qb
}

/// v12.4 `GetIsPlayed` (`BaseItemRepository.Querying.cs:586-600`), the query
/// behind `Folder.IsPlayed`: whether every item it ranges over passes
/// `BuildLeafIsPlayedFilter` for the user (`.All`, so an empty set is played).
/// With `descendants`, `parent`'s [`resolve_descendant_query`] filter, those
/// are the non-folder, non-virtual items of `GetAllDescendantIds`: the
/// `AncestorIds` closure and the `LinkedChildren`, transitively. Without, they
/// are `parent`'s direct children (`ParentId`), folders and virtual items
/// included. Nothing is access-filtered, as upstream. One folder's anchored
/// set, so the leaf test is the per-row form.
///
/// `+`: a plan pin on both flags. Unpinned, the planner reads every leaf of
/// the server through `IX_BaseItems_IsFolder_TopParentId_…` and tests each
/// against the descendant list, instead of seeking the list's rows by `Id`
/// (`is_played_query_seeks_the_folders_rows`).
///
/// [`resolve_descendant_query`]: crate::item_repository::resolve_descendant_query
#[must_use]
pub(crate) fn build_is_played_query(
    parent: Uuid,
    descendants: Option<&InternalItemsQuery>,
    user_id: &str,
) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new(r#"SELECT NOT EXISTS (SELECT 1 FROM "BaseItems" bi WHERE "#);
    if let Some(filter) = descendants {
        qb.push(r#"+bi."IsFolder" = 0 AND +bi."IsVirtualItem" = 0"#);
        append_linked_descendant_predicate(&mut qb, filter, parent);
    } else {
        qb.push(r#"bi."ParentId" = "#).push_bind(guid_to_db(parent));
    }
    qb.push(" AND NOT ");
    push_leaf_is_played_per_row(&mut qb, "bi", user_id);
    qb.push(")");
    qb
}

/// A grouped movie grid currently sorts full rows (including metadata blobs)
/// before discarding OFFSET rows. Sort only keys, then hydrate the final page.
/// Keep other orderings on their existing plans: search, random and user-data
/// sorts need other expressions, and ungrouped index walks have different tie
/// behavior. The shared builder still applies every predicate BEFORE grouping.
/// A box-set collapse is another statement ([`build_box_set_query`]).
pub(crate) fn pages_movie_keys(filter: &InternalItemsQuery) -> bool {
    filter.limit.is_some_and(|limit| limit > 0)
        && filter.collapse_box_set_items != Some(true)
        && filter.include_item_types == [BaseItemKind::Movie]
        && group_by_presentation_unique_key(filter)
        && non_blank(filter.search_term.as_ref()).is_none()
        && filter.virtual_child_parent_id.is_none()
        && matches!(
            filter.order_by.as_slice(),
            [(ItemSortBy::SortName, SortOrder::Ascending)]
                | [
                    (ItemSortBy::SortName, SortOrder::Ascending),
                    (ItemSortBy::ProductionYear, SortOrder::Ascending)
                ]
        )
}

/// Opens the grouped-representative subquery: everything up to (but not
/// including) the predicates that select the rows being grouped.
///
/// One row per `PresentationUniqueKey`, chosen from the rows the query actually
/// matches — C# groups `dbQuery` (already filtered) and then re-selects
/// `BaseItems` by the representative ids, so a predicate can never leave a
/// group represented by a row it excluded, and the outer query carries no
/// predicates of its own.
///
/// The representative is upstream's `g.Where(e => e.PrimaryVersionId ==
/// null).Min(e => (Guid?)e.Id) ?? g.Min(e => (Guid?)e.Id)`: the smallest id
/// among the group's *primary* versions, so a merged movie is never listed
/// under an alternate cut's title, else the smallest id in the group (when
/// none of the rows the query matched is a primary). Ids are stored as uppercase
/// hyphenated GUID text, so `MIN` is the text comparison EF's translation makes.
/// Before the `Id` tie-break, a group whose rows tie on primary-ness (two
/// seasons of one series with the same number, the keyless group described on
/// [`push_group_tail`], alternates whose primary is gone) was represented by
/// whichever row SQLite scanned first.
fn push_group_head(qb: &mut QueryBuilder<'_>) {
    qb.push(concat!(
        r#"bi."Id" IN (SELECT "rep" FROM ("#,
        group_representative!(),
        r#" FROM "BaseItems" AS bi WHERE bi."Id" <> "#
    ))
    .push_bind(PLACEHOLDER_ID);
}

/// Closes the subquery [`push_group_head`] opened.
///
/// A BARE `GROUP BY` on the column, as upstream's
/// `dbQuery.GroupBy(e => e.PresentationUniqueKey)` translates to (v10.11.8
/// Jellyfin.Server.Implementations/Item/BaseItemRepository.cs:417). SQLite
/// groups NULLs together, so every keyless row collapses into ONE result — and
/// on a real 10.11.8 that is not an accident: it is how the entire Live TV
/// guide shows up as a single `Program` row on an unfiltered recursive page
/// instead of as tens of thousands of airings. Measured on the parity oracle:
/// 338 `LiveTvProgram` rows, all with a NULL key, and exactly one `Program` in
/// the page.
///
/// This used to be `COALESCE(key, Id)`, justified by "Jellyfin always writes
/// one (2 nulls in 40,610 on a real library)". The guide disproves that: the
/// one kind upstream deliberately leaves keyless is the one the COALESCE was
/// hiding, and the COALESCE put the whole guide on every user's home query.
///
/// **The bare `GROUP BY` is only safe while every other row carries a key, and
/// that is a data invariant this statement cannot enforce.** Three Ferrofin
/// write paths used to leave by-name rows keyless; they are fixed at the
/// insert, and existing rows are repaired at boot — migration 0028 for the
/// kinds whose key is their own id, and
/// `ferrofin_db::presentation_key::backfill_by_name_presentation_keys` for the
/// five whose key is `{Type}-{Name}`. The first attempt at that repair
/// (migration 0027) was scoped `TopParentId IS NOT NULL` and therefore missed
/// every by-name row, which is precisely where the keyless rows were: the lane
/// pair measured `GET /Items?userId=…&ids=<three Person ids>` at ONE item
/// against Jellyfin's three until 0028 landed. A new write path that skips the
/// key reintroduces exactly that, and no query-shape test will see it — the
/// guard is `presentation_key_backfill_rescues_a_grouped_query` plus the
/// per-insert tests, not this comment.
fn push_group_tail(qb: &mut QueryBuilder<'_>) {
    qb.push(r#" GROUP BY bi."PresentationUniqueKey"))"#);
}

/// Step 1 of v12's tvshows "latest" (`GetLatestTvShowItems`,
/// `Jellyfin.Server.Implementations/Item/BaseItemRepository.Querying.cs:287-303`):
/// the newest `filter.limit` series, by the newest `DateCreated` among the rows
/// the caller's filter matches, grouped by `SeriesName`, newest first. Each row
/// is `(SeriesName, MaxDate)`.
///
/// No grouping by presentation key: v12's `GetLatestItemList` builds its base
/// query with `TranslateQuery` alone, without `ApplyGroupingFilter`. The
/// caller's `order_by` and `start_index` play no part, as upstream.
///
/// Series whose newest rows tie come by name, last first: the order SQLite's
/// sort gave them before the statement said so.
#[must_use]
pub(crate) fn build_latest_tv_series_query(filter: &InternalItemsQuery) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new(
        r#"SELECT bi."SeriesName" AS "SeriesName", MAX(bi."DateCreated") AS "MaxDate"
           FROM "BaseItems" AS bi WHERE bi."Id" <> "#,
    );
    qb.push_bind(PLACEHOLDER_ID);
    append_predicates(&mut qb, filter);
    qb.push(r#" AND bi."SeriesName" IS NOT NULL GROUP BY bi."SeriesName""#)
        .push(r#" ORDER BY "MaxDate" DESC, bi."SeriesName" DESC"#);
    if let Some(limit) = filter.limit {
        // A literal, as in `append_paging`.
        qb.push(" LIMIT ").push(limit.max(0));
    }
    qb
}

/// The most top parents a "latest" statement reads one index walk each
/// ([`newest_first_top_parents`]). It bounds the statement's size, not its
/// cost: each walk is one more compound term with its own copy of the
/// caller's predicates (64 walks of jellyfin-web's shows filter are 1,088
/// binds and 300 KB of text; SQLite stops at 500 terms, and at [`MAX_BINDS`]
/// binds, which [`exceeds_bind_limit`] tests). A walk itself is an index seek
/// and a few rows (sixteen series spread over 64 libraries: 1.9 ms against
/// the 20.0 of the one sorted statement, an unoptimized build on a copy of
/// the bench corpus database with a 12,886-row history).
pub(crate) const NEWEST_FIRST_MAX_TOP_PARENTS: usize = 64;

/// The most values SQLite binds in one statement
/// (`SQLITE_MAX_VARIABLE_NUMBER`, left at its default in the bundled build).
pub(crate) const MAX_BINDS: usize = 32_766;

/// The most binds a statement holds once [`push_in_list`] has pushed a list a
/// value at a time. The rest of [`MAX_BINDS`] is for what the statement binds
/// after the list, which [`push_in_list`] cannot see: a user-data sort key, or
/// the restrictions an `IsPlayed` one and a by-name scope repeat (gl-2142). The test
/// `what_follows_an_id_list_fits_beside_it` counts an item query's.
/// shortcut: a request that repeats an `IsPlayed` key can bind more than the
/// room; dedupe the sort keys if a client ever sends one.
pub(crate) const MAX_LIST_BINDS: usize = MAX_BINDS - 1_024;

/// Whether `qb` binds more values than SQLite takes, or holds a list
/// [`push_in_list`] bound as JSON for want of room. A walk per top parent
/// repeats the caller's predicates, so a long list in them (a user's blocked
/// tags) is bound once per walk; the caller then sends its one-walk form.
fn exceeds_bind_limit(qb: &QueryBuilder<'_>) -> bool {
    bind_count(qb) > MAX_BINDS
        || [JSON_IN_LIST, JSON_NUMBERS_IN_LIST]
            .iter()
            .any(|list| qb.sql().contains(list))
}

/// The values `qb` binds so far, counted as the `?` in its text: an upper
/// bound, as a literal `?` counts too.
fn bind_count(qb: &QueryBuilder<'_>) -> usize {
    qb.sql().matches('?').count()
}

/// How [`push_in_list`] opens a list it binds as one JSON array.
const JSON_IN_LIST: &str = " IN (SELECT value FROM json_each(";

/// [`JSON_IN_LIST`] of numbers. The cast is for PostgreSQL, whose `json_each`
/// gives each value as text; to SQLite the values are integers already.
const JSON_NUMBERS_IN_LIST: &str = " IN (SELECT CAST(value AS BIGINT) FROM json_each(";

/// The top parents of `filter`'s scope, when a "latest" statement can read
/// them one at a time ([`push_newest_first_arms`]): a capped request with a
/// plain top-parent scope (no by-name kind widens it) of at most
/// [`NEWEST_FIRST_MAX_TOP_PARENTS`] distinct folders. Uncapped, it reads
/// every row, which one walk does as well.
fn newest_first_top_parents(filter: &InternalItemsQuery) -> Option<Vec<Uuid>> {
    let mut top_parents: Vec<Uuid> = Vec::with_capacity(filter.top_parent_ids.len());
    for id in &filter.top_parent_ids {
        if !top_parents.contains(id) {
            top_parents.push(*id);
        }
    }
    (filter.limit.is_some()
        && (1..=NEWEST_FIRST_MAX_TOP_PARENTS).contains(&top_parents.len())
        && scoped_by_name_types(filter).is_empty())
    .then_some(top_parents)
}

/// Pushes `select FROM "BaseItems" AS bi WHERE <filter's predicates> <tail>`
/// once per top parent, joined by `UNION ALL`: the arms of a statement the
/// caller closes with `ORDER BY "DateCreated" DESC`. With `None`, one arm
/// over `filter` as it is.
///
/// Scoped to ONE top parent, an arm reads its rows newest first off a
/// `(TopParentId, …, DateCreated)` index, and SQLite merges the arms
/// (`MERGE (UNION ALL)`), sorting only the rows of one instant among
/// themselves. So a caller that stops after a few rows reads a few rows. The
/// same predicates over `TopParentId IN (…)` have no such order: every
/// matching row of every library is sorted before the first one streams
/// (4.3 ms against 0.3 for the sixteen newest series of 7,490 episodes, the
/// statement alone on a copy of the bench corpus database). A caller the
/// scope never satisfies reads every row either way, and decodes and tests
/// each one (25.1 ms against 22.8 for 400 series asked of that corpus' 250,
/// the request over four runs: its 7,490 rows are tested one at a time).
///
/// An arm over one top parent tests `IsPlayed` one row at a time
/// ([`append_predicates_played_per_row`]). The list form builds the user's
/// played rows once per arm that has a row, which costs more than the sort it
/// replaces once a few libraries hold the kind (eight libraries and a
/// 12,886-row history: 26.3 ms against 23.2 for the one sorted statement;
/// tested per row, 0.4 ms; one library: 4.1 ms against 0.2; measured as the
/// figures of [`NEWEST_FIRST_MAX_TOP_PARENTS`] were).
fn push_newest_first_arms(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    top_parents: Option<&[Uuid]>,
    select: &str,
    tail: &str,
) {
    type Predicates = fn(&mut QueryBuilder<'_>, &InternalItemsQuery);
    let push_arm = |qb: &mut QueryBuilder<'_>, arm: &InternalItemsQuery, predicates: Predicates| {
        qb.push(select)
            .push(r#" FROM "BaseItems" AS bi WHERE bi."Id" <> "#)
            .push_bind(PLACEHOLDER_ID);
        predicates(qb, arm);
        qb.push(tail);
    };
    let Some(top_parents) = top_parents else {
        return push_arm(qb, filter, append_predicates);
    };
    for (i, top_parent) in top_parents.iter().enumerate() {
        if i > 0 {
            qb.push(" UNION ALL ");
        }
        push_arm(
            qb,
            &InternalItemsQuery {
                top_parent_ids: vec![*top_parent],
                ..filter.clone()
            },
            append_predicates_played_per_row,
        );
    }
}

/// [`append_predicates`] with the `IsPlayed` filter tested one row at a time
/// ([`push_leaf_is_played_per_row`]), for a statement that tests few rows.
/// With no user there is no such filter, as in [`append_predicates`].
fn append_predicates_played_per_row(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    append_predicates(
        qb,
        &InternalItemsQuery {
            is_played: None,
            ..filter.clone()
        },
    );
    if let (Some(user_id), Some(want)) = (filter.user_id(), filter.is_played) {
        push_is_played_filter(
            qb,
            &guid_to_db(user_id),
            filter,
            want,
            push_leaf_is_played_per_row,
            History::Subqueries,
        );
    }
}

/// Step 1 of `GetLatestTvShowItems` as a stream, for a capped request over a
/// few libraries ([`newest_first_top_parents`]; `None` otherwise or past the
/// bind limit ([`exceeds_bind_limit`]), and the caller sends
/// [`build_latest_tv_series_query`]): the rows the caller's
/// filter matches as `(SeriesName, DateCreated)`, newest first. The first row
/// of a series carries its newest `DateCreated`, so the first `limit`
/// distinct names read are the grouped statement's rows, and the caller stops
/// there. `SeriesName DESC` puts the rows of one instant in the order the
/// grouped statement gives series whose newest rows tie.
#[must_use]
pub(crate) fn build_newest_series_rows_query(
    filter: &InternalItemsQuery,
) -> Option<QueryBuilder<'static>> {
    let top_parents = newest_first_top_parents(filter)?;
    let mut qb = QueryBuilder::new("");
    push_newest_first_arms(
        &mut qb,
        filter,
        Some(&top_parents),
        r#"SELECT bi."SeriesName" AS "SeriesName", bi."DateCreated" AS "DateCreated""#,
        r#" AND bi."SeriesName" IS NOT NULL"#,
    );
    if exceeds_bind_limit(&qb) {
        return None;
    }
    qb.push(r#" ORDER BY "DateCreated" DESC, "SeriesName" DESC"#);
    Some(qb)
}

/// v12's movies "latest" (`GetLatestMovieItems`,
/// `Jellyfin.Server.Implementations/Item/BaseItemRepository.Querying.cs:233-256`):
/// the rows the caller's filter matches that carry a presentation key, newest
/// first (`DateCreated DESC, Id DESC`), as `(Id, PresentationUniqueKey,
/// DateCreated)`. The caller reads it as a stream and stops at `limit`
/// distinct keys, keeping the first row of each.
///
/// No grouping by presentation key and no `LIMIT` here: v12's `GetLatestItemList`
/// builds its base query with `TranslateQuery` alone, and the de-duplication
/// is what the limit counts. The caller's `order_by` and `start_index` play no
/// part, as upstream.
///
/// Over a few libraries the rows are read one library at a time and merged
/// ([`push_newest_first_arms`]), so the stream's first rows cost a few index
/// steps, not a sort of every matching row.
///
/// `without_series` keeps only the rows with no `SeriesName`: the movies half
/// of the `unknown` arm (`Querying.cs:136`, `baseQuery.Where(e => e.SeriesName
/// == null)`).
#[must_use]
pub(crate) fn build_latest_movies_query(
    filter: &InternalItemsQuery,
    without_series: bool,
) -> QueryBuilder<'static> {
    let select = r#"SELECT bi."Id" AS "Id", bi."PresentationUniqueKey" AS "PresentationUniqueKey",
           bi."DateCreated" AS "DateCreated""#;
    let tail = if without_series {
        r#" AND bi."SeriesName" IS NULL AND bi."PresentationUniqueKey" IS NOT NULL"#
    } else {
        r#" AND bi."PresentationUniqueKey" IS NOT NULL"#
    };
    let top_parents = newest_first_top_parents(filter);
    let mut qb = QueryBuilder::new("");
    push_newest_first_arms(&mut qb, filter, top_parents.as_deref(), select, tail);
    if top_parents.is_some() && exceeds_bind_limit(&qb) {
        qb = QueryBuilder::new("");
        push_newest_first_arms(&mut qb, filter, None, select, tail);
    }
    qb.push(r#" ORDER BY "DateCreated" DESC, "Id" DESC"#);
    qb
}

/// Step 2 of `GetLatestTvShowItems` (`Querying.cs:313-325`): the rows of
/// `series_names` the caller's filter matches, created at or after `cutoff`
/// when there is one, as the lightweight `(Id, SeriesName, DateCreated,
/// SeasonId, SeriesId)` projection, newest first (`DateCreated DESC, Id
/// DESC`). `series_names` must not be empty.
///
/// The `IsPlayed` filter tests each row with [`push_leaf_is_played_per_row`]
/// (gl-978): these rows are the newest series' episodes since the cutoff,
/// usually a handful, and the list form rebuilt the user's whole watch history
/// to test them. The statement alone, on copies of the bench corpus database,
/// list form against per row: 0.32 ms against 0.03 for 19 tested rows and a
/// 4,031-row history; level at some 600 tested rows; and, across the three
/// histories measured (4,031, 855 and no rows), 9.1-10.2 ms against
/// 10.6-11.5 at 7,490 (sixteen series of some 470 episodes each, all added
/// within a day). The shorter the history, the sooner per row stops paying.
/// Step 1's grouped statement ranges over the whole library and keeps the
/// list form; its stream ([`build_newest_series_rows_query`]) usually stops
/// after a few rows and tests them per row too.
#[must_use]
pub(crate) fn build_latest_tv_episodes_query(
    filter: &InternalItemsQuery,
    series_names: &[String],
    cutoff: Option<chrono::DateTime<chrono::Utc>>,
) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new(
        r#"SELECT bi."Id" AS "Id", bi."SeriesName" AS "SeriesName",
                  bi."DateCreated" AS "DateCreated", bi."SeasonId" AS "SeasonId",
                  bi."SeriesId" AS "SeriesId"
           FROM "BaseItems" AS bi WHERE bi."Id" <> "#,
    );
    qb.push_bind(PLACEHOLDER_ID);
    append_predicates_played_per_row(&mut qb, filter);
    qb.push(r#" AND bi."SeriesName" IN ("#);
    let mut names = qb.separated(", ");
    for name in ferrofin_db::padded_in_list(series_names) {
        names.push_bind(name.clone());
    }
    qb.push(")");
    if let Some(cutoff) = cutoff {
        qb.push(r#" AND bi."DateCreated" >= "#)
            .push_bind(ferrofin_db::store::datetime_to_db(cutoff));
    }
    qb.push(r#" ORDER BY bi."DateCreated" DESC, bi."Id" DESC"#);
    qb
}

/// Builds the "latest media" statement for a **music** library — the music arm
/// of v12 `BaseItemRepository.GetLatestItemList`
/// (`Jellyfin.Server.Implementations/Item/BaseItemRepository.Querying.cs:147-180`).
///
/// v12 stopped asking "which albums contain the newest tracks" and asks "which
/// albums are newest": the statement selects `MusicAlbum` rows directly. Two
/// arms, exactly as upstream branches on `filter.TopParentIds`:
///
/// - **library-scoped** (`:150-157`) — `Type == MusicAlbum && !IsVirtualItem &&
///   TopParentId.HasValue`, `WhereOneOrMany` on the top parent ids. No track is
///   read at all: the caller's `baseQuery` (its media types, `IsPlayed`,
///   `IsFolder` and the rest) is deliberately NOT applied, because those
///   describe tracks and the album is what comes back;
/// - **ancestor-scoped fallback** (`:159-167`) — albums that are the
///   `AncestorIds` parent of a row the caller's own query matches. This arm DOES
///   run the caller's track query, as its inner subquery. It has no
///   `IsVirtualItem`/`TopParentId` test upstream, so it has none here.
///
/// The order is upstream's `OrderByDescending(DateCreated)
/// .ThenByDescending(Id)` and the limit caps ALBUMS — the caller's `order_by`
/// and `start_index` are both ignored, as they are in the C#.
///
/// Maximum parental scores apply to the returned albums as well as the
/// tracks in the ancestor-scoped arm.
///
/// Upstream's closing `LoadLatestByIds` (`:180`) is folded in: it re-selects the
/// same ids under the same `DateCreated DESC, Id DESC` purely to attach EF
/// navigations, and `SELECT bi.*` already carries the whole row.
#[must_use]
pub(crate) fn build_latest_music_albums_query(
    filter: &InternalItemsQuery,
) -> QueryBuilder<'static> {
    let album_type = stored_type_name(BaseItemKind::MusicAlbum).unwrap_or_default();
    // `Take(limit)`, see the note at the end.
    let limit = filter.limit.map(|limit| i64::from(limit).max(0));
    if let Some(top_parents) = newest_first_top_parents(filter) {
        // The library-scoped arm over a few libraries: the newest ids first,
        // one walk of `IX_BaseItems_TopParentId_Type_IsVirtualItem_DateCreated`
        // per top parent, merged, then only those rows. Sorting whole rows
        // over `TopParentId IN (…)` reads and sorts every album of the
        // libraries (1.2 ms against 0.07 for 800 albums, the statement alone
        // on a copy of the bench corpus database).
        let mut qb = QueryBuilder::new("WITH latest_albums AS MATERIALIZED (");
        for (i, top_parent) in top_parents.iter().enumerate() {
            if i > 0 {
                qb.push(" UNION ALL ");
            }
            qb.push(
                r#"SELECT bi."Id" AS "Id", bi."DateCreated" AS "DateCreated"
                   FROM "BaseItems" AS bi WHERE bi."Type" = "#,
            )
            .push_bind(album_type)
            .push(r#" AND bi."IsVirtualItem" = 0 AND bi."TopParentId" = "#)
            .push_bind(guid_to_db(*top_parent));
            append_parental_restrictions(&mut qb, filter, "bi");
        }
        qb.push(r#" ORDER BY "DateCreated" DESC, "Id" DESC"#);
        if let Some(limit) = limit {
            // A literal, as in `append_paging`.
            qb.push(" LIMIT ").push(limit);
        }
        qb.push(
            r#") SELECT bi.* FROM latest_albums
               CROSS JOIN "BaseItems" AS bi ON bi."Id" = latest_albums."Id"
               ORDER BY latest_albums."DateCreated" DESC, latest_albums."Id" DESC"#,
        );
        // Past the bind limit: the one statement below.
        if !exceeds_bind_limit(&qb) {
            return qb;
        }
    }
    let mut qb = QueryBuilder::new(r#"SELECT bi.* FROM "BaseItems" AS bi WHERE bi."Type" = "#);
    qb.push_bind(album_type);
    if filter.top_parent_ids.is_empty() {
        // `lam` is an alias `append_predicates` never opens: the shadowed
        // subquery below already uses `a` (the `ancestor_ids` EXISTS) and `la`
        // (the `linked_child_ancestor_ids` join), and shadowing an alias the
        // outer query still needs to reference is a correctness trap even
        // where SQLite happens to resolve it inside-out.
        qb.push(
            r#" AND bi."Id" IN (SELECT lam."ParentItemId" FROM "AncestorIds" AS lam
                WHERE lam."ItemId" IN (SELECT bi."Id" FROM "BaseItems" AS bi WHERE bi."Id" <> "#,
        )
        .push_bind(PLACEHOLDER_ID);
        // `baseQuery`, which upstream builds with `PrepareItemQuery` +
        // `TranslateQuery` only: no grouping filter, no ordering and no paging.
        append_predicates(&mut qb, filter);
        qb.push("))");
    } else {
        qb.push(r#" AND bi."IsVirtualItem" = 0 AND bi."TopParentId" IS NOT NULL AND "#);
        push_in_list(
            &mut qb,
            r#"bi."TopParentId""#,
            &to_guid_strings(&filter.top_parent_ids),
        );
    }
    append_parental_restrictions(&mut qb, filter, "bi");
    qb.push(r#" ORDER BY bi."DateCreated" DESC, bi."Id" DESC"#);
    // `limit.HasValue ? orderedAlbums.Take(limit.Value) : orderedAlbums` — a
    // `limit` of 0 really does mean no albums, as `Take(0)` does.
    //
    // The `max(0)` is deliberate HARDENING, not parity: upstream's `Take` stays
    // deferred (it is `IQueryable`, kept that way so EF emits `WHERE Id IN
    // (<subquery>)`), so a negative limit reaches SQLite there too and SQLite
    // reads a negative `LIMIT` as *unbounded*. Answering a nonsense request with
    // every album in the library is not worth reproducing. Unreachable today —
    // both `/Items/Latest` forms clamp with `.max(0)` in the handler — and NOT
    // mirrored into the tvshows builders, which would only move those
    // statements further from both upstream and the generic path.
    if let Some(limit) = limit {
        // A literal, as in `append_paging`.
        qb.push(" LIMIT ").push(limit);
    }
    qb
}

/// Jellyfin's parental score, unrated-kind and inherited-tag restrictions.
pub(crate) fn append_parental_restrictions(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    alias: &str,
) {
    append_max_parental_rating(qb, filter, alias);
    append_inherited_tags(qb, filter, alias);
    if filter.block_unrated_items.is_empty() {
        return;
    }
    qb.push(format!(r#" AND ({alias}."InheritedParentalRatingValue" IS NOT NULL OR COALESCE({alias}."UnratedType", CASE {alias}."Type""#));
    for (kind, unrated) in crate::kinds::UNRATED_KINDS {
        if let Some(name) = stored_type_name(*kind) {
            qb.push(" WHEN ")
                .push_bind(name.to_owned())
                .push(" THEN ")
                .push_bind(unrated.json_name().into_owned());
        }
    }
    // Old Ferrofin rows did not persist UnratedType. Derive their class/source
    // category immediately; a later normal metadata write also stamps the column.
    qb.push(" ELSE CASE WHEN ").push(format!(r#"({alias}."ChannelId" IS NOT NULL AND {alias}."ChannelId" <> '' AND {alias}."ChannelId" <> '00000000-0000-0000-0000-000000000000') OR {alias}."Type" = "#))
        .push_bind(stored_type_name(BaseItemKind::Channel).unwrap_or_default())
        .push(" THEN 'ChannelContent' WHEN ").push(format!(r#"{alias}."Type" = "#))
        .push_bind(stored_type_name(BaseItemKind::Audio).unwrap_or_default())
        .push(" THEN 'Music' ELSE 'Other' END END) NOT IN (");
    let mut values = qb.separated(", ");
    for value in &filter.block_unrated_items {
        values.push_bind(value.json_name().into_owned());
    }
    qb.push("))");
}

/// Whether an access query has any parental restriction.
pub(crate) fn has_parental_restrictions(filter: &InternalItemsQuery) -> bool {
    !filter.block_unrated_items.is_empty()
        || !filter.exclude_inherited_tags.is_empty()
        || !filter.include_inherited_tags.is_empty()
        || filter.max_parental_rating.is_some()
        || filter
            .user
            .as_ref()
            .is_some_and(|user| user.max_parental_rating_score.is_some())
}

// ApplyParentalRestrictions uses four separate indexed membership checks. A
// correlated EXISTS with a four-way OR defeats the tag-map index seeks. An
// EXISTS or NOT EXISTS for each check takes seconds on PostgreSQL: some of its
// plans compare each item with each tagged one (gl-2349).
//
// PostgreSQL's text reads each list from an array. It knows the lists by the names
// `tag_map` and `tag_parent` (`tagged_ids` in `ferrofin_db::sql::render`), and
// `tag_plan_tests` fails if they change. With a NULL in a list, a blocked tag's check is
// false in PostgreSQL's text and NULL in SQLite's. So never write `NOT (…)` around these
// checks. A `NOT EXISTS` whose `WHERE` has them is fine: a `WHERE` takes both the same.
fn append_inherited_tags(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery, alias: &str) {
    for (tags, blocked) in [
        (&filter.exclude_inherited_tags, true),
        (&filter.include_inherited_tags, false),
    ] {
        if tags.is_empty() {
            continue;
        }
        let tags: Vec<_> = tags.iter().map(|tag| get_clean_value(tag)).collect();
        let join = if blocked { " AND " } else { " OR " };
        let membership = if blocked { " NOT IN (" } else { " IN (" };
        qb.push(" AND (");
        for (index, column) in ["Id", "SeriesId", "TopParentId"].into_iter().enumerate() {
            if index != 0 {
                qb.push(join)
                    .push(format!("({alias}.\"{column}\" IS "))
                    .push(if blocked { "NULL OR " } else { "NOT NULL AND " });
            }
            qb.push(format!("{alias}.\"{column}\"")).push(membership);
            append_tagged_item_ids(qb, &tags);
            qb.push(")");
            if index != 0 {
                qb.push(")");
            }
        }
        // `ItemsBelowTaggedAncestor` (v12.2): the items below a tagged
        // ancestor as one uncorrelated set read by `ParentItemId`, built once
        // and probed per row. A correlated `EXISTS` seeks `(ItemId,
        // ParentItemId)` for every tagged id on every row. `AncestorIds.ItemId`
        // is `NOT NULL`, so `NOT IN` is exact.
        qb.push(join)
            .push(format!(r#"{alias}."Id""#))
            .push(membership)
            .push(
                r#"SELECT tag_parent."ItemId" FROM "AncestorIds" tag_parent
            WHERE tag_parent."ParentItemId" IN ("#,
            );
        append_tagged_item_ids(qb, &tags);
        qb.push("))");
        if !blocked {
            qb.push(format!(r#" OR {alias}."Type" = "#))
                .push_bind(stored_type_name(BaseItemKind::Person).unwrap_or_default());
        }
        qb.push(")");
    }
}

fn append_tagged_item_ids(qb: &mut QueryBuilder<'_>, tags: &[String]) {
    qb.push(
        r#"SELECT tag_map."ItemId" FROM "ItemValues" tag_value
        CROSS JOIN "ItemValuesMap" tag_map ON tag_map."ItemValueId" = tag_value."ItemValueId"
        WHERE tag_value."Type" = "#,
    )
    .push_bind(i64::from(i32::from(ItemValueType::Tags)))
    .push(" AND ");
    push_in_list(qb, r#"tag_value."CleanValue""#, tags);
}

/// The parental ceiling a query applies, as `(score, sub-score)`: the
/// stricter of the query's `max_parental_rating` and its user's policy limit.
/// Upstream's `GetItems` lets `maxOfficialRating` replace the limit `SetUser`
/// copied from the policy, so a restricted user could raise their own
/// ceiling; here a request can only lower it.
fn max_parental_limit(filter: &InternalItemsQuery) -> Option<(i64, i64)> {
    let requested = filter.max_parental_rating.as_ref().map(|rating| {
        (
            i64::from(rating.score),
            i64::from(rating.sub_score.unwrap_or(0)),
        )
    });
    let policy = filter.user.as_ref().and_then(|user| {
        user.max_parental_rating_score
            .map(|score| (score, user.max_parental_rating_sub_score.unwrap_or(0)))
    });
    match (requested, policy) {
        (Some(requested), Some(policy)) => Some(requested.min(policy)),
        (requested, policy) => requested.or(policy),
    }
}

/// v12.2 `TranslateQuery`'s `MinParentalRating` bound
/// (`TranslateQuery.cs:690-701`): an unrated item, or one rated above the
/// minimum, or at its score with at least its sub-score.
fn append_min_parental_rating(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    let Some(min) = filter.min_parental_rating.as_ref() else {
        return;
    };
    let score = i64::from(min.score);
    qb.push(
        r#" AND (bi."InheritedParentalRatingValue" IS NULL OR bi."InheritedParentalRatingValue" > "#,
    )
    .push_bind(score)
    .push(r#" OR (bi."InheritedParentalRatingValue" = "#)
    .push_bind(score)
    .push(r#" AND COALESCE(bi."InheritedParentalRatingSubValue", 0) >= "#)
    .push_bind(i64::from(min.sub_score.unwrap_or(0)))
    .push("))");
}

fn append_max_parental_rating(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery, alias: &str) {
    let Some((score, subscore)) = max_parental_limit(filter) else {
        return;
    };
    // v12.2 `BuildMaxParentalRatingFilter` (`QueryBuilding.cs:663-689`): the
    // item's own rating, where it has one, is within the limit, AND a container
    // is only as visible as its members — an item with Manual links needs one
    // member within the limit. Only a Manual link makes an item a container,
    // so alternate-version links never gate a video.
    let manual = i32::from(LinkedChildType::Manual);
    qb.push(" AND (");
    push_rating_limit(qb, alias, score, subscore);
    qb.push(format!(
        r#" AND (NOT EXISTS (SELECT 1 FROM "LinkedChildren" lc
            WHERE lc."ParentId" = {alias}."Id" AND lc."ChildType" = {manual})
        OR EXISTS (SELECT 1 FROM "LinkedChildren" lc JOIN "BaseItems" rated ON rated."Id" = lc."ChildId"
        WHERE lc."ParentId" = {alias}."Id" AND lc."ChildType" = {manual} AND "#
    ));
    push_rating_limit(qb, "rated", score, subscore);
    qb.push(")))");
}

fn push_rating_limit(qb: &mut QueryBuilder<'_>, alias: &str, score: i64, subscore: i64) {
    qb.push(format!(r#"({alias}."InheritedParentalRatingValue" IS NULL OR {alias}."InheritedParentalRatingValue" < "#))
        .push_bind(score)
        .push(format!(r#" OR ({alias}."InheritedParentalRatingValue" = "#))
        .push_bind(score)
        .push(format!(r#" AND COALESCE({alias}."InheritedParentalRatingSubValue", 0) <= "#))
        .push_bind(subscore).push("))");
}

/// Appends every `AND <predicate>` clause derived from the filter, for a statement that
/// has no lists of the user's history.
pub(crate) fn append_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    append_predicates_with(qb, filter, History::Subqueries);
}

/// Appends every `AND <predicate>` clause derived from the filter.
///
/// Each block mirrors one C# `if (filter.X …) baseQuery = baseQuery.Where(…)`.
/// Split out so [`build_query`] and the count path share the exact same WHERE.
#[allow(clippy::too_many_lines)]
fn append_predicates_with(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    history: History,
) {
    // Divergence (owner decision 2026-10-31, gl-954): upstream's
    // `HasParentalRating == true` arm (`TranslateQuery.cs:709-720`) skips
    // `BlockUnratedItems`, so one request parameter switched a user's unrated
    // block off. A request may narrow a parental restriction, never widen it
    // (as `max_parental_limit` clamps `maxOfficialRating`), so every arm keeps it.
    append_parental_restrictions(qb, filter, "bi");
    // Every arm of the chain applies the minimum. The last one
    // (`TranslateQuery.cs:755-759`) keeps only the unrated items for
    // `hasParentalRating=false`, and only when no bound and no unrated-kind
    // block applies.
    append_min_parental_rating(qb, filter);
    if filter.has_parental_rating == Some(false)
        && filter.block_unrated_items.is_empty()
        && filter.min_parental_rating.is_none()
        && max_parental_limit(filter).is_none()
    {
        qb.push(r#" AND bi."InheritedParentalRatingValue" IS NULL"#);
    }
    // --- resolution: the best any version offers, folders on descendants ---
    if filter.is_hd.is_some() || filter.is_4k.is_some() {
        append_resolution_predicate(qb, filter);
    }
    append_dimension_bounds(qb, filter);

    if let Some(locked) = filter.is_locked {
        // A literal, never a bind: the planner reads no bound value
        // (`ferrofin_db`'s `sqlite_plans`), and only the constant lets it
        // prove that the partial `FerrofinIX_BaseItems_IsLocked`
        // (`WHERE "IsLocked" = 1`) holds the rows.
        qb.push(if locked {
            r#" AND bi."IsLocked" = 1"#
        } else {
            r#" AND bi."IsLocked" = 0"#
        });
    }

    // Sports/News/Kids are tag sugar in C#; fold them into the tag sets.
    let mut tags: Vec<String> = filter.tags.clone();
    let mut exclude_tags: Vec<String> = filter.exclude_tags.clone();
    for (flag, name) in [
        (filter.is_sports, "Sports"),
        (filter.is_news, "News"),
        (filter.is_kids, "Kids"),
    ] {
        match flag {
            Some(true) => tags.push(name.to_owned()),
            Some(false) => exclude_tags.push(name.to_owned()),
            None => {}
        }
    }

    if let Some(is_movie) = filter.is_movie {
        // C#: skip the predicate when the query already targets movie-ish types.
        let include_all_movie_types = is_movie
            && (filter.include_item_types.is_empty()
                || filter.include_item_types.contains(&BaseItemKind::Movie)
                || filter.include_item_types.contains(&BaseItemKind::Trailer));
        if !include_all_movie_types {
            qb.push(r#" AND bi."IsMovie" = "#).push_bind(is_movie);
        }
    }
    if let Some(is_series) = filter.is_series {
        qb.push(r#" AND bi."IsSeries" = "#).push_bind(is_series);
    }

    if let Some(term) = non_blank(filter.search_term.as_ref()) {
        push_search_term(qb, term, false);
        // Only where the matches are grouped, and the groups' rows read by id: an
        // ungrouped search returns the rows that tie in the order it reads them,
        // which another index would change.
        if filter.search_only_virtual && group_by_presentation_unique_key(filter) {
            qb.push(r#" AND bi."IsVirtualItem" = 1"#);
        }
    }

    if let Some(is_folder) = filter.is_folder {
        // `+`: a plan pin for the `DescendantOfId` shape. Its descendant set
        // (`append_linked_descendant_predicate`) is one container's contents,
        // so it must drive the statement, reaching `BaseItems` by id — as
        // upstream's materialized `WhereOneOrMany(descendantIds, b => b.Id)`
        // does. Left to itself SQLite seeds from `IX_BaseItems_IsFolder_…`
        // (`IsFolder=?`), every non-folder row in the library, and probes the
        // set per row: ~10 ms per leaf count of one series on the bench
        // library against ~0.05 ms driven by the set. The music pass's
        // `drive_from_parent_subtree` set is the same case (gl-2343). Other
        // shapes keep the plain term, which their own plans may use.
        if filter.descendant_of_id.is_some() || filter.drive_from_parent_subtree {
            qb.push(r#" AND +bi."IsFolder" = "#).push_bind(is_folder);
        } else {
            qb.push(r#" AND bi."IsFolder" = "#).push_bind(is_folder);
        }
    }

    append_type_filters(qb, filter);

    if !filter.channel_ids.is_empty() {
        qb.push(r#" AND bi."ChannelId" IS NOT NULL AND "#);
        push_in_list(
            qb,
            r#"bi."ChannelId""#,
            &to_guid_strings(&filter.channel_ids),
        );
    }

    if filter.parent_id != Uuid::nil() {
        if filter.recursive && filter.drive_from_parent_subtree {
            // The same closure as below, as a set the statement is driven by
            // (`IX_AncestorIds_ParentItemId`, then `BaseItems` by id). The
            // probe below lets SQLite seed from `IX_BaseItems_IsFolder_…` for
            // an `IsFolder` order and read every row in the table per call.
            // Other callers keep the probe, which their own plans may use.
            qb.push(
                r#" AND bi."Id" IN (SELECT a."ItemId" FROM "AncestorIds" a WHERE a."ParentItemId" = "#,
            )
            .push_bind(guid_to_db(filter.parent_id))
            .push(")");
        } else if filter.recursive {
            // Recursive browse (e.g. a library's "Episodes" tab): match any
            // descendant via the `AncestorIds` closure, not just direct children.
            // Port of Jellyfin translating a recursive `ParentId` into an ancestor
            // query rather than a `ParentId` equality.
            qb.push(
                r#" AND EXISTS (SELECT 1 FROM "AncestorIds" a WHERE a."ItemId" = bi."Id" AND a."ParentItemId" = "#,
            )
            .push_bind(guid_to_db(filter.parent_id))
            .push(")");
        } else if filter.physical_children_only {
            // Physical children only (delete-cascade): NEVER merge FerrofinLinkedChildren, so
            // deleting a box-set/playlist removes only the container, not the items it
            // references (linked children are references, not owned children).
            qb.push(r#" AND bi."ParentId" = "#)
                .push_bind(guid_to_db(filter.parent_id));
        } else {
            // Direct children: the physical `ParentId`, plus manually linked
            // members (C# `Folder.GetChildren` merges `LinkedChildren`). Only
            // box-sets and playlists carry `LinkedChildren` rows, so the `IN`
            // subquery is empty for ordinary folders and this stays identical to
            // a plain `ParentId` equality for non-collection browses.
            qb.push(r#" AND (bi."ParentId" = "#)
                .push_bind(guid_to_db(filter.parent_id))
                .push(
                    r#" OR bi."Id" IN (SELECT "ChildId" FROM "LinkedChildren" WHERE "ParentId" = "#,
                )
                .push_bind(guid_to_db(filter.parent_id))
                .push(r#" AND "ChildType" = 0)"#);
            // …and, on an adopted Jellyfin database, the children of the
            // library's physical folders. A `CollectionFolder` there is
            // virtual — nothing carries its id as `ParentId` — so the equality
            // above matches nothing and this is the whole answer (C#
            // `CollectionFolder.GetActualChildren`, which unions
            // `GetPhysicalFolders().SelectMany(c => c.Children)`). Empty, and
            // so a no-op, on a Ferrofin-written database.
            if !filter.parent_physical_folder_ids.is_empty() {
                qb.push(" OR ");
                push_in_list(
                    qb,
                    r#"bi."ParentId""#,
                    &to_guid_strings(&filter.parent_physical_folder_ids),
                );
            }
            // …and the `AggregateFolder`'s virtual children, when the parent is
            // the `UserRootFolder` (C#
            // `UserRootFolder.GetEligibleChildrenForRecursiveChildren`, which
            // concatenates `LibraryManager.RootFolder.VirtualChildren`).
            //
            // Narrowed to the plug-in-folder types on purpose:
            // `AddVirtualChild` has exactly ONE call site in v12.2
            // (LibraryManager.cs:1146, the playlists folder), and the
            // aggregate's other children — the physical library folders,
            // `%AppDataPath%/collections`, the recordings folder — must not
            // leak into the user root's children.
            if let Some(aggregate) = filter.virtual_child_parent_id {
                qb.push(r#" OR (bi."ParentId" = "#)
                    .push_bind(guid_to_db(aggregate))
                    .push(r#" AND bi."Type" IN ("#);
                let mut first = true;
                for kind in [
                    BaseItemKind::PlaylistsFolder,
                    BaseItemKind::ManualPlaylistsFolder,
                ] {
                    if let Some(name) = stored_type_name(kind) {
                        if !first {
                            qb.push(", ");
                        }
                        first = false;
                        qb.push_bind(name.to_owned());
                    }
                }
                qb.push("))");
            }
            qb.push(")");
        }
    }

    if let Some(parent) = filter.descendant_of_id {
        append_linked_descendant_predicate(qb, filter, parent);
    }

    if let Some(path) = non_blank(filter.path.as_ref()) {
        qb.push(r#" AND bi."Path" = "#).push_bind(path.to_owned());
    }
    if let Some(key) = non_blank(filter.presentation_unique_key.as_ref()) {
        qb.push(r#" AND bi."PresentationUniqueKey" = "#)
            .push_bind(key.to_owned());
    }

    if let Some(rating) = filter.min_community_rating {
        qb.push(r#" AND bi."CommunityRating" >= "#)
            .push_bind(rating);
    }
    if let Some(rating) = filter.min_critic_rating {
        qb.push(r#" AND bi."CriticRating" >= "#).push_bind(rating);
    }
    if let Some(n) = filter.min_index_number {
        qb.push(r#" AND bi."IndexNumber" >= "#)
            .push_bind(i64::from(n));
    }
    if let Some((parent, index)) = filter.min_parent_and_index_number {
        qb.push(r#" AND ((bi."ParentIndexNumber" = "#)
            .push_bind(i64::from(parent))
            .push(r#" AND bi."IndexNumber" >= "#)
            .push_bind(i64::from(index))
            .push(r#") OR bi."ParentIndexNumber" > "#)
            .push_bind(i64::from(parent))
            .push(")");
    }
    if let Some(n) = filter.index_number {
        qb.push(r#" AND bi."IndexNumber" = "#)
            .push_bind(i64::from(n));
    }
    if let Some(n) = filter.parent_index_number {
        qb.push(r#" AND bi."ParentIndexNumber" = "#)
            .push_bind(i64::from(n));
    }
    if let Some(n) = filter.parent_index_number_not_equals {
        qb.push(r#" AND (bi."ParentIndexNumber" <> "#)
            .push_bind(i64::from(n))
            .push(r#" OR bi."ParentIndexNumber" IS NULL)"#);
    }

    append_date_predicates(qb, filter);

    // --- identity / external ids ---
    if let Some(id) = non_blank(filter.external_series_id.as_ref()) {
        qb.push(r#" AND bi."ExternalSeriesId" = "#)
            .push_bind(id.to_owned());
    }
    if let Some(id) = non_blank(filter.external_id.as_ref()) {
        qb.push(r#" AND bi."ExternalId" = "#)
            .push_bind(id.to_owned());
    }

    append_name_predicates(qb, filter, &tags, &exclude_tags);

    append_user_data_predicates(qb, filter, history);
    append_media_attribute_predicates(qb, filter);
    append_stream_language_predicates(qb, filter);
    append_item_value_predicates(qb, filter, &tags, &exclude_tags);
    append_people_predicates(qb, filter);

    if let Some(has) = filter.has_overview {
        if has {
            qb.push(r#" AND (bi."Overview" IS NOT NULL AND bi."Overview" <> '')"#);
        } else {
            qb.push(r#" AND (bi."Overview" IS NULL OR bi."Overview" = '')"#);
        }
    }
    // `HasOfficialRating` rolls up (`TranslateQuery.cs:761-768`): a series or
    // box set with no rating of its own is rated when an item below it or
    // linked to it is.
    if let Some(has) = filter.has_official_rating {
        qb.push(if has { " AND " } else { " AND NOT " });
        push_item_or_descendant_matching(qb, &|qb, alias| {
            qb.push(format!(
                r#"{alias}."OfficialRating" IS NOT NULL AND {alias}."OfficialRating" <> ''"#
            ));
        });
    }
    // `OfficialRatings` takes the same roll-up (`TranslateQuery.cs:684-688`).
    if !filter.official_ratings.is_empty() {
        qb.push(" AND ");
        push_item_or_descendant_matching(qb, &|qb, alias| {
            push_in_list(
                qb,
                &format!(r#"{alias}."OfficialRating""#),
                &filter.official_ratings,
            );
        });
    }

    // `e.TrailerTypes!.Any(w => trailerTypes.Contains(w.Id))`
    // (`TranslateQuery.cs:427-431`).
    if !filter.trailer_types.is_empty() {
        let types: Vec<i64> = filter
            .trailer_types
            .iter()
            .map(|t| i64::from(ferrofin_db::enums::trailer_type::to_i32(*t)))
            .collect();
        qb.push(
            r#" AND EXISTS (SELECT 1 FROM "BaseItemTrailerTypes" tt WHERE tt."ItemId" = bi."Id" AND "#,
        );
        push_in_list(qb, r#"tt."Id""#, &types);
        qb.push(")");
    }
    // `HasDeadParentId` (`TranslateQuery.cs:970-974`): the item names a parent
    // no row but the placeholder has.
    if filter.has_dead_parent_id == Some(true) {
        qb.push(
            r#" AND bi."ParentId" IS NOT NULL AND NOT EXISTS (SELECT 1 FROM "BaseItems" parent
                WHERE parent."Id" = bi."ParentId" AND parent."Id" <> "#,
        )
        .push_bind(PLACEHOLDER_ID)
        .push(")");
    }
    if let Some(has) = filter.has_owner_id {
        if has {
            qb.push(" AND NOT ").push(NO_OWNER);
        } else {
            qb.push(" AND ").push(NO_OWNER);
        }
    } else if filter.owner_ids.is_empty()
        && filter.extra_types.is_empty()
        && !filter.include_owned_items
    {
        // Exclude alternate versions + owned non-extra items from general
        // queries — 12.1 `BaseItemRepository.ApplyAlternateVersionFiltering`:
        // a row is hidden only while its primary exists *in the same library*
        // (`TopParentId`), so a version whose primary is gone, or was moved to
        // another library, is listed again as an item of its own. (12.0 hid
        // every row with a `PrimaryVersionId`; on the owner's library that was
        // 144 episodes.) A resume query keeps the alternates so the version
        // that was actually played surfaces instead of collapsing onto the
        // primary. The subquery is a primary-key probe per candidate row, and
        // `IS` keeps EF's null-equal semantics for two library-less rows.
        if filter.is_resumable == Some(true) {
            qb.push(" AND (")
                .push(NO_OWNER)
                .push(r#" OR bi."ExtraType" IS NOT NULL)"#);
        } else {
            qb.push(ALTERNATE_VERSION_HIDDEN)
                .push(" AND (")
                .push(NO_OWNER)
                .push(r#" OR bi."ExtraType" IS NOT NULL)"#);
        }
    }
    if !filter.owner_ids.is_empty() {
        qb.push(r#" AND bi."OwnerId" IS NOT NULL AND "#);
        push_in_list(qb, r#"bi."OwnerId""#, &to_guid_strings(&filter.owner_ids));
    }

    // ExtraTypes: restrict to items whose stored `ExtraType` discriminant is one
    // of the requested extra types. C# `BaseItemRepository.TranslateQuery` casts
    // each `ExtraType` to its integer value and matches `e.ExtraType`; the
    // discriminants are stored verbatim as `INTEGER` here, so the cast is the
    // enum's `i32` value (`ExtraType::Trailer.json_value()`, …).
    if !filter.extra_types.is_empty() {
        qb.push(r#" AND bi."ExtraType" IS NOT NULL AND "#);
        let values: Vec<i64> = filter
            .extra_types
            .iter()
            .map(|e| i64::from(e.json_value()))
            .collect();
        push_in_list(qb, r#"bi."ExtraType""#, &values);
    }

    append_provider_predicates(qb, filter);

    if !filter.years.is_empty() {
        qb.push(" AND ");
        let years: Vec<i64> = filter.years.iter().map(|y| i64::from(*y)).collect();
        push_in_list(qb, r#"bi."ProductionYear""#, &years);
    }

    // IsVirtualItem also covers IsMissing (C# `filter.IsVirtualItem ?? filter.IsMissing`).
    if let Some(virt) = filter.is_virtual_item.or(filter.is_missing) {
        // A search matches by name, which no index serves, and its `isMissing=false`
        // (jellyfin-web sends it) pulled the type-and-library probe onto the
        // `TopParentId`-led `IsVirtualItem` index: 12 ms against 8 ms on
        // `IX_BaseItems_Type_TopParentId_StartDate` on the benchmark corpus (gl-976). The
        // `+` keeps the equality off the index; plan pinned by
        // `a_search_probes_type_and_library_not_the_virtual_item_index`.
        qb.push(if non_blank(filter.search_term.as_ref()).is_some() {
            r#" AND +bi."IsVirtualItem" = "#
        } else {
            r#" AND bi."IsVirtualItem" = "#
        })
        .push_bind(virt);
    }

    if let Some(special) = filter.is_special_season {
        // EF Core keeps C#'s null semantics: `IndexNumber != 0` holds for a null one.
        qb.push(if special {
            r#" AND bi."IndexNumber" = 0"#
        } else {
            r#" AND bi."IndexNumber" IS NOT 0"#
        });
    }

    if !filter.media_types.is_empty() {
        qb.push(" AND ");
        // `+` as for the type: unpinned, a `MediaType`-led index reads every
        // audio or video item on the server for one series' or album's, or for a
        // handful of `Ids`. With `Ids` only for a grouped query: it changes the
        // order an ungrouped one returns the rows that tie in.
        let by_id = !filter.item_ids.is_empty() && group_by_presentation_unique_key(filter);
        let column = if filter.drive_from_parent_subtree || by_id {
            r#"+bi."MediaType""#
        } else {
            r#"bi."MediaType""#
        };
        push_in_list(qb, column, &media_type_names(filter));
    }

    if !filter.item_ids.is_empty() {
        qb.push(" AND ");
        push_in_list(qb, r#"bi."Id""#, &to_guid_strings(&filter.item_ids));
    }
    if !filter.exclude_item_ids.is_empty() {
        qb.push(" AND NOT ");
        push_in_list(qb, r#"bi."Id""#, &to_guid_strings(&filter.exclude_item_ids));
    }

    append_ancestor_predicates(qb, filter);

    if let Some(key) = non_blank(filter.series_presentation_unique_key.as_ref()) {
        qb.push(r#" AND bi."SeriesPresentationUniqueKey" = "#)
            .push_bind(key.to_owned());
    }

    // The `IsDead*` filters only narrow when explicitly `true` (C# `?? false`).
    if filter.is_dead_person == Some(true) {
        qb.push(r#" AND NOT EXISTS (SELECT 1 FROM "Peoples" p WHERE p."Name" = bi."Name")"#);
    }
    if filter.is_dead_genre == Some(true) {
        append_is_dead_item_value(qb, &[ItemValueType::Genre]);
    }
    if filter.is_dead_studio == Some(true) {
        append_is_dead_item_value(qb, &[ItemValueType::Studios]);
    }
    if filter.is_dead_artist == Some(true) {
        append_is_dead_item_value(qb, &[ItemValueType::Artist, ItemValueType::AlbumArtist]);
    }

    if let Some(season) = filter.aired_during_season {
        if season < 1 {
            qb.push(r#" AND bi."ParentIndexNumber" = "#)
                .push_bind(i64::from(season));
        } else {
            let after = format!("\"AirsAfterSeasonNumber\":{season}");
            let before = format!("\"AirsBeforeSeasonNumber\":{season}");
            qb.push(r#" AND (bi."ParentIndexNumber" = "#)
                .push_bind(i64::from(season))
                .push(r#" OR (bi."Data" IS NOT NULL AND (bi."Data" LIKE "#)
                .push_bind(format!("%{after}%"))
                .push(r#" OR bi."Data" LIKE "#)
                .push_bind(format!("%{before}%"))
                .push(")))");
        }
    }
}

/// `DescendantQueryHelper`'s descendant set as a sub-select of ids, split at
/// its three binds: the closure roots' JSON id array, the link roots' JSON id
/// array, then the parent itself, which the set leaves out. The ids under the
/// closure roots (two `AncestorIds` levels) and the link roots' linked
/// children. The browse ([`append_linked_descendant_predicate`]) and the Next
/// Up keys statement (`next_up_service::next_up_series_keys_sql`) share it.
///
/// `CROSS JOIN … INDEXED BY` is a plan pin, and both parts of it are needed: on
/// PostgreSQL it becomes one lookup for each folder. As a plain join, a plan made
/// for no particular folders reads all of `AncestorIds`. SQLite looks each folder
/// up either way.
pub(crate) const LINKED_DESCENDANT_IDS: [&str; 3] = [
    r#"WITH
        closure_roots("Id") AS (SELECT value FROM json_each("#,
    r#")), link_roots("Id") AS (SELECT value FROM json_each("#,
    r#")), closure_direct("Id") AS (
            SELECT a."ItemId" FROM closure_roots root
            CROSS JOIN "AncestorIds" a INDEXED BY "IX_AncestorIds_ParentItemId"
            ON a."ParentItemId" = root."Id"
        ), all_descendants("Id") AS (
            SELECT "Id" FROM closure_direct
            UNION
            SELECT a."ItemId" FROM closure_direct d
            CROSS JOIN "AncestorIds" a INDEXED BY "IX_AncestorIds_ParentItemId"
            ON a."ParentItemId" = d."Id"
            UNION
            SELECT link."ChildId" FROM "LinkedChildren" link
            JOIN link_roots root ON root."Id" = link."ParentId"
        ) SELECT "Id" FROM all_descendants WHERE "Id" <> "#,
];

/// The binds of [`LINKED_DESCENDANT_IDS`], in order.
pub(crate) fn linked_descendant_binds(roots: &DescendantQueryRoots) -> [String; 3] {
    [
        serde_json::json!(to_guid_strings(&roots.closure_roots)).to_string(),
        serde_json::json!(to_guid_strings(&roots.link_roots)).to_string(),
        guid_to_db(roots.parent_id),
    ]
}

/// Composes the resolved closure and linked membership with every outer filter.
/// The repository loads only root folders; leaf IDs stay in this sub-select,
/// and the same resolved query supplies count, sort and page statements.
fn append_linked_descendant_predicate(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    parent: Uuid,
) {
    let Some(roots) = filter
        .descendant_roots
        .as_ref()
        .filter(|r| r.parent_id == parent)
    else {
        // An unresolved logical filter must not silently turn into a global
        // browse. Repository/count entry points resolve it before translation.
        qb.push(" AND 0 = 1");
        return;
    };
    qb.push(r#" AND bi."Id" IN ("#);
    for (sql, bind) in LINKED_DESCENDANT_IDS
        .iter()
        .zip(linked_descendant_binds(roots))
    {
        qb.push(*sql).push_bind(bind);
    }
    qb.push(")");
}

/// Pushes v12 `VersionsMatchingDimension` (`TranslateQuery.cs:73-79`): the
/// `PrimaryVersionId` of every alternate version satisfying `bound`, which
/// `push_bound` appends over the alternate's `BaseItems` row aliased `v`.
/// Anchored on the partial `PrimaryVersionId` index, so it reads only the few
/// items that are second files. `PrimaryVersionId IS NOT NULL` also keeps a
/// `NOT IN` over it free of SQL's NULL trap.
fn push_versions_matching_dimension(
    qb: &mut QueryBuilder<'_>,
    push_bound: impl FnOnce(&mut QueryBuilder<'_>),
) {
    qb.push(
        r#"SELECT v."PrimaryVersionId" FROM "BaseItems" v WHERE v."PrimaryVersionId" IS NOT NULL AND "#,
    );
    push_bound(qb);
}

/// Appends `MinWidth` / `MinHeight` / `MaxWidth` / `MaxHeight`
/// (v12 `TranslateQuery.cs:169-196`). An item's resolution is the best its
/// version group offers: a lower bound is met when the item or any alternate
/// version meets it, an upper bound only when the item does and no alternate
/// version breaches it.
fn append_dimension_bounds(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    for (column, bound) in [("Width", filter.min_width), ("Height", filter.min_height)] {
        let Some(bound) = bound.map(i64::from) else {
            continue;
        };
        qb.push(format!(r#" AND (bi."{column}" >= "#))
            .push_bind(bound)
            .push(r#" OR bi."Id" IN ("#);
        push_versions_matching_dimension(qb, |qb| {
            qb.push(format!(r#"v."{column}" >= "#)).push_bind(bound);
        });
        qb.push("))");
    }
    for (column, bound) in [("Width", filter.max_width), ("Height", filter.max_height)] {
        let Some(bound) = bound.map(i64::from) else {
            continue;
        };
        qb.push(format!(r#" AND (bi."{column}" <= "#))
            .push_bind(bound)
            .push(r#" AND bi."Id" NOT IN ("#);
        push_versions_matching_dimension(qb, |qb| {
            qb.push(format!(r#"v."{column}" > "#)).push_bind(bound);
        });
        qb.push("))");
    }
}

/// The `IsHD` / `Is4K` buckets a query selects (v12 `includeSD` /
/// `includeHD` / `include4K`).
#[derive(Debug, Clone, Copy)]
struct ResolutionBuckets {
    /// `IsHD = false`.
    standard_def: bool,
    /// `IsHD = true`.
    high_def: bool,
    /// `Is4K = true`.
    ultra_hd: bool,
}

/// One `IsHD` / `Is4K` bucket, for placing an alternate version in it.
#[derive(Debug, Clone, Copy)]
enum Resolution {
    /// Known width below HD.
    Standard,
    /// HD width or wider.
    High,
    /// 4K width or height.
    Ultra,
}

impl Resolution {
    /// v12's `VersionsMatchingDimension` bound for this bucket, over an
    /// alternate aliased `v` (`TranslateQuery.cs:121-123`).
    fn version_bound(self) -> String {
        match self {
            Self::Standard => format!(r#"v."Width" > 0 AND v."Width" < {HD_WIDTH}"#),
            Self::High => format!(r#"v."Width" >= {HD_WIDTH}"#),
            Self::Ultra => format!(r#"(v."Width" >= {UHD_WIDTH} OR v."Height" >= {UHD_HEIGHT})"#),
        }
    }
}

/// Pushes `{id} IN` (or `NOT IN`) the primaries with an alternate version in
/// `bucket`.
fn push_versions_in_bucket(qb: &mut QueryBuilder<'_>, id: &str, negated: bool, bucket: Resolution) {
    let op = if negated { "NOT IN" } else { "IN" };
    qb.push(format!(" {id} {op} ("));
    push_versions_matching_dimension(qb, |qb| {
        qb.push(bucket.version_bound());
    });
    qb.push(")");
}

/// Pushes the selected buckets, OR-ed, for the row aliased `row` whose id is
/// the expression `id` — one bucket per v12 arm (`TranslateQuery.cs:131-142`):
///
/// - SD: the row (`Width` known and below HD) or an alternate is SD, and no
///   alternate is HD or 4K;
/// - HD: the row or an alternate is HD-wide, the row itself is not 4K, and no
///   alternate is 4K;
/// - 4K: the row or an alternate is 4K.
///
/// The HD arm's "not itself 4K" is a `CASE … THEN 0 ELSE 1`, the form EF
/// lowers it to: an unprobed row (NULL dimensions) reads as not 4K rather
/// than as an unknown that drops the row.
fn push_resolution_buckets(
    qb: &mut QueryBuilder<'_>,
    buckets: ResolutionBuckets,
    row: &str,
    id: &str,
) {
    use Resolution::{High, Standard, Ultra};
    let row_is_4k = format!(r#"{row}."Width" >= {UHD_WIDTH} OR {row}."Height" >= {UHD_HEIGHT}"#);
    let mut separator = "(";
    if buckets.standard_def {
        qb.push(format!(
            r#"{separator}((({row}."Width" > 0 AND {row}."Width" < {HD_WIDTH}) OR"#
        ));
        push_versions_in_bucket(qb, id, false, Standard);
        qb.push(") AND");
        push_versions_in_bucket(qb, id, true, High);
        qb.push(" AND");
        push_versions_in_bucket(qb, id, true, Ultra);
        qb.push(")");
        separator = " OR ";
    }
    if buckets.high_def {
        qb.push(format!(r#"{separator}(({row}."Width" >= {HD_WIDTH} OR"#));
        push_versions_in_bucket(qb, id, false, High);
        qb.push(format!(") AND CASE WHEN {row_is_4k} THEN 0 ELSE 1 END AND"));
        push_versions_in_bucket(qb, id, true, Ultra);
        qb.push(")");
        separator = " OR ";
    }
    if buckets.ultra_hd {
        qb.push(format!("{separator}({row_is_4k} OR"));
        push_versions_in_bucket(qb, id, false, Ultra);
        qb.push(")");
    }
    qb.push(")");
}

/// Appends the `IsHD` / `Is4K` resolution filter (v12
/// `TranslateQuery.cs:95-167`). A non-folder is bucketed on the best its
/// version group offers ([`push_resolution_buckets`]); a folder matches when
/// any closure descendant (`Children`, the `AncestorIds` rows naming it) or
/// any directly linked child (`LinkedChildren`, every link type, as upstream)
/// falls in a selected bucket, bucketed exactly as a top-level item. Selecting
/// no bucket (`Is4K = false` alone) matches nothing, as upstream.
///
/// `+`: the same plan pin as [`push_is_played`] on both `IsFolder` disjuncts,
/// so a browse of three or more kinds keeps its `(Type, TopParentId)` seek
/// instead of a `MULTI-INDEX OR` over every row of every library in scope.
fn append_resolution_predicate(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    let buckets = ResolutionBuckets {
        standard_def: filter.is_hd == Some(false),
        high_def: filter.is_hd == Some(true),
        ultra_hd: filter.is_4k == Some(true),
    };
    if !(buckets.standard_def || buckets.high_def || buckets.ultra_hd) {
        qb.push(" AND 0");
        return;
    }
    qb.push(r#" AND ((+bi."IsFolder" = 0 AND "#);
    push_resolution_buckets(qb, buckets, "bi", r#"bi."Id""#);
    qb.push(
        r#") OR (+bi."IsFolder" = 1 AND (EXISTS (SELECT 1 FROM "AncestorIds" a JOIN "BaseItems" c ON c."Id" = a."ItemId" WHERE a."ParentItemId" = bi."Id" AND "#,
    );
    push_resolution_buckets(qb, buckets, "c", r#"a."ItemId""#);
    qb.push(
        r#") OR EXISTS (SELECT 1 FROM "LinkedChildren" lc JOIN "BaseItems" c ON c."Id" = lc."ChildId" WHERE lc."ParentId" = bi."Id" AND "#,
    );
    push_resolution_buckets(qb, buckets, "c", r#"lc."ChildId""#);
    qb.push("))))");
}

/// Appends `IncludeItemTypes` / `ExcludeItemTypes` as `Type` in/not-in lists.
///
/// With an `Ids` list or a person filter in the query the `Type` column is
/// written `+bi."Type"` so no `Type`-led index can serve it: 12.0 dropped
/// `IX_BaseItems_Id_Type_IsFolder_IsVirtualItem`, and without it a single
/// `Type` equality ties with the `Id` primary key in the planner's costing and
/// wins — a scan of every row of that type (3,001 movies on the bench corpus)
/// instead of a handful of key lookups. The `Ids` list is always the selective
/// side, so the pin loses nothing. A person's credits
/// ([`append_people_predicates`]) are the same kind of list: unpinned, one
/// type in one library walks a `Type`-led index for the order it gives for
/// free (`…_PresentationUniqueKey` for the grouping, `…_SortName` for a
/// `SortName` page) and tests every row against the list. The set that
/// [`InternalItemsQuery::drive_from_parent_subtree`] asks for is one more.
fn append_type_filters(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    let credits_listed =
        non_blank(filter.person.as_ref()).is_some() || !filter.person_ids.is_empty();
    let column =
        if filter.item_ids.is_empty() && !credits_listed && !filter.drive_from_parent_subtree {
            r#"bi."Type""#
        } else {
            r#"+bi."Type""#
        };
    if filter.include_item_types.is_empty() {
        let excludes = stored_type_names(&filter.exclude_item_types);
        if !excludes.is_empty() {
            qb.push(" AND NOT ");
            push_in_list(qb, column, &excludes);
        }
    } else {
        let includes = stored_type_names(&filter.include_item_types);
        qb.push(" AND ");
        push_in_list(qb, column, &includes);
    }
}

/// The `IsAiring` predicate on the item table aliased `alias` (v12.2
/// `TranslateQuery.cs:433-443`): `true` keeps what is on at `now`
/// (`StartDate <= now && EndDate >= now`), `false` what is not
/// (`StartDate > now || EndDate < now`, the negation jellyfin/jellyfin#17588
/// fixed in v12.0-rc5). `now` is already in the stored date format.
pub(crate) fn push_is_airing(qb: &mut QueryBuilder<'_>, alias: &str, is_airing: bool, now: &str) {
    if is_airing {
        qb.push(format_args!(r#" AND {alias}."StartDate" <= "#))
            .push_bind(now.to_owned())
            .push(format_args!(r#" AND {alias}."EndDate" >= "#))
            .push_bind(now.to_owned());
    } else {
        qb.push(format_args!(r#" AND ({alias}."StartDate" > "#))
            .push_bind(now.to_owned())
            .push(format_args!(r#" OR {alias}."EndDate" < "#))
            .push_bind(now.to_owned())
            .push(")");
    }
}

/// Appends the date-range predicates, including the `HasAired` sugar that maps to
/// an end-date bound relative to now.
fn append_date_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    let now = chrono::Utc::now();
    let mut min_end = filter.min_end_date;
    let mut max_end = filter.max_end_date;
    match filter.has_aired {
        Some(true) => max_end = Some(now),
        Some(false) => min_end = Some(now),
        None => {}
    }
    if let Some(d) = min_end {
        qb.push(r#" AND bi."EndDate" >= "#)
            .push_bind(datetime_to_db(d));
    }
    if let Some(d) = max_end {
        qb.push(r#" AND bi."EndDate" <= "#)
            .push_bind(datetime_to_db(d));
    }
    if let Some(d) = filter.min_start_date {
        qb.push(r#" AND bi."StartDate" >= "#)
            .push_bind(datetime_to_db(d));
    }
    if let Some(d) = filter.max_start_date {
        qb.push(r#" AND bi."StartDate" <= "#)
            .push_bind(datetime_to_db(d));
    }
    if let Some(d) = filter.min_premiere_date {
        qb.push(r#" AND bi."PremiereDate" >= "#)
            .push_bind(datetime_to_db(d));
    }
    if let Some(d) = filter.max_premiere_date {
        qb.push(r#" AND bi."PremiereDate" <= "#)
            .push_bind(datetime_to_db(d));
    }
    if let Some(d) = filter.min_date_created {
        qb.push(r#" AND bi."DateCreated" >= "#)
            .push_bind(datetime_to_db(d));
    }
    // Two independent bounds, as upstream's two `Where` clauses: a request
    // carrying both is held to each.
    for d in [
        filter.min_date_last_saved,
        filter.min_date_last_saved_for_user,
    ]
    .into_iter()
    .flatten()
    {
        qb.push(r#" AND (bi."DateLastSaved" IS NOT NULL AND bi."DateLastSaved" >= "#)
            .push_bind(datetime_to_db(d))
            .push(")");
    }
    if let Some(is_airing) = filter.is_airing {
        push_is_airing(qb, "bi", is_airing, &datetime_to_db(now));
    }
    if filter.is_unaired == Some(true) {
        qb.push(r#" AND bi."PremiereDate" >= "#)
            .push_bind(datetime_to_db(now));
    } else if filter.is_unaired == Some(false) {
        qb.push(r#" AND bi."PremiereDate" < "#)
            .push_bind(datetime_to_db(now));
    }
}

/// Appends the exact-name and name-range predicates (`Name`, `NameContains`,
/// `NameStartsWith`, `NameStartsWithOrGreater`, `NameLessThan`).
fn append_name_predicates(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    _tags: &[String],
    _exclude_tags: &[String],
) {
    if let Some(name) = non_blank(filter.name.as_ref()) {
        qb.push(r#" AND bi."CleanName" = "#)
            .push_bind(get_clean_value(name));
    }

    // Batch form of the exact-name match: `CleanName IN (…)`. Used to resolve a
    // whole page of by-name items (people, years) in one query instead of N.
    let clean_names: Vec<String> = filter
        .names
        .iter()
        .filter_map(|n| non_blank(Some(n)))
        .map(get_clean_value)
        .collect();
    if !clean_names.is_empty() {
        qb.push(" AND ");
        push_in_list(qb, r#"bi."CleanName""#, &clean_names);
    }

    if let Some(contains) = non_blank(filter.name_contains.as_ref()) {
        let clean = get_clean_value(contains);
        let original = lower_invariant(contains);
        qb.push(" AND (")
            .push(trigram_pin([&clean, &original]))
            .push(r#"bi."CleanName" LIKE "#)
            .push_bind(format!("%{}%", clean.trim_matches('%')))
            .push(r#" OR ferrofin_lower_invariant(bi."OriginalTitle") LIKE "#)
            .push_bind(format!("%{}%", original.trim_matches('%')))
            .push(")");
    }

    if filter.collapse_box_set_items != Some(true) {
        append_name_ranges(qb, filter);
    }
}

/// The plan pin of a predicate that looks for `terms` in the names of an item, one
/// `LIKE` for each: a `+` for the first of them. PostgreSQL's index of the names
/// (`ferrofin_db`'s `postgres::search_index`) finds a term by the groups of three
/// letters in it. For a term that has none it reads the whole index, which takes longer
/// than reading the items, and one `LIKE` that no index serves keeps it from that.
///
/// Letters and digits of ASCII, because in a database of the locale `C` the index holds
/// no others.
fn trigram_pin<'a>(terms: impl IntoIterator<Item = &'a String>) -> &'static str {
    let has_trigram = |term: &String| {
        let mut threes = term.as_bytes().windows(3);
        threes.any(|three| three.iter().all(u8::is_ascii_alphanumeric))
    };
    if terms.into_iter().all(has_trigram) {
        ""
    } else {
        "+"
    }
}

/// v12.4 `TranslateQuery`'s `SearchTerm` predicate, which a browse
/// ([`append_predicates`]) and a by-name list's outer query
/// (`item_repository::append_by_name_filters`, `GetItemValues`) both run
/// (gl-957): `CleanName` contains the cleaned term, or `OriginalTitle` is
/// `LIKE '%term%'`.
///
/// Upstream's wildcard branch is unreachable: it tests the cleaned term for a
/// `SearchWildcardTerms` character (`% _ [ ] ^`), and `GetCleanValue` turns
/// every one of them into a space. So the cleaned term holds no `LIKE`
/// wildcard, and its `LIKE` is the literal contains upstream's `Contains` is
/// (both sides lower-cased). The `OriginalTitle` side lower-cases both sides
/// (Unicode), where upstream's SQLite `LIKE` folds ASCII case only; that
/// difference is kept and recorded in the divergence lists.
///
/// With `provider_search` (the search providers' candidate statement,
/// [`build_search_provider_query`], for `GET /Items` and `GET /Search/Hints`)
/// it is v12.4
/// `SqlSearchProvider.SearchAsync`'s predicate instead: the term is trimmed,
/// `CleanName` matches it cleaned once stripped of its diacritics (so "¡ ¿",
/// which strips to " ", finds the names of more than one word, where cleaned
/// as given it would find every row), and
/// `SortName` also matches the term put through `GetSortName(term, true,
/// config)`, when that is not blank.
/// `SortName` drops `-` and `'`, so "spiderman" finds "Spider-Man". Upstream
/// matches `OriginalTitle` with the term stripped of its diacritics; here the
/// term with them matches too, so "élodie" finds an `OriginalTitle` "Élodie" as
/// well as "Elodie" (a recorded divergence).
pub(crate) fn push_search_term(qb: &mut QueryBuilder<'_>, term: &str, provider_search: bool) {
    let raw = if provider_search { term.trim() } else { term };
    // Upstream's `rawSearchTerm`: the provider cleans it, not the term (gl-2209).
    let stripped = provider_search.then(|| remove_diacritics(raw));
    let clean = get_clean_value(stripped.as_deref().unwrap_or(raw));
    let original = lower_invariant(raw);
    let stripped = stripped.as_deref();
    let stripped_lower = stripped
        .map(lower_invariant)
        .filter(|lower| *lower != original);
    let shape = stripped
        .map(create_sort_name)
        .filter(|shape| !shape.trim().is_empty());
    let terms = [&clean, &original].into_iter();
    qb.push(" AND (")
        .push(trigram_pin(terms.chain(&stripped_lower).chain(&shape)))
        .push(r#"bi."CleanName" LIKE "#)
        .push_bind(format!("%{clean}%"))
        .push(r#" OR (bi."OriginalTitle" IS NOT NULL AND ferrofin_lower_invariant(bi."OriginalTitle") LIKE "#)
        .push_bind(format!("%{original}%"))
        .push(")");
    if let Some(lower) = stripped_lower {
        qb.push(r#" OR ferrofin_lower_invariant(bi."OriginalTitle") LIKE "#)
            .push_bind(format!("%{lower}%"));
    }
    if let Some(shape) = shape {
        qb.push(r#" OR bi."SortName" LIKE "#)
            .push_bind(format!("%{shape}%"));
    }
    qb.push(")");
}

/// `SqlSearchProvider.DefaultSearchLimit`: the candidates a provider query
/// with no limit returns.
pub(crate) const DEFAULT_SEARCH_LIMIT: i32 = 100;

/// The stored type names a search that names media types and no kind seeks
/// (jellyfin-web's video search): those of the kinds that store the media types
/// ([`crate::kinds::kinds_storing_media_type`]), less the excluded ones, each once.
/// The media type alone walks every row that has it, every movie and episode for a
/// video, and drops each on its kind (gl-2359). `None` when kinds are included, no
/// media type is named, or one is stored by no fixed kinds; an empty list when every
/// such kind is excluded, which matches no row. Pinned by
/// `a_media_type_search_provider_statement_seeks_the_kinds_that_store_it`.
fn media_search_type_names(
    query: &ferrofin_traits::library::SearchProviderQuery,
) -> Option<Vec<String>> {
    if !query.include_item_types.is_empty() || query.media_types.is_empty() {
        return None;
    }
    let mut kinds = Vec::new();
    for media in &query.media_types {
        kinds.extend_from_slice(crate::kinds::kinds_storing_media_type(*media)?);
    }
    let excluded = stored_type_names(&query.exclude_item_types);
    let mut names = stored_type_names(&kinds);
    names.retain(|name| !excluded.contains(name));
    names.sort_unstable();
    names.dedup();
    Some(names)
}

/// v12.4 `SqlSearchProvider.SearchAsync`'s statement: the ids it scores, their
/// scores and whether each is a playlist, best first, ties in `Id` order, at
/// most `limit`. With `access` it returns as many more as it matched playlists:
/// the caller leaves out those the user may not see, and then cuts to `limit`
/// (gl-2251).
///
/// `clean` is the trimmed term stripped of its diacritics and put through
/// `GetCleanValue`. The rows are the placeholder-free, non-virtual ones the
/// provider predicate matches ([`push_search_term`] with `provider_search`),
/// within `query`'s types (`ApplyTypeFilter`: the included kinds, else not the
/// excluded ones, each only when some kind maps to a stored type), media types
/// (`ApplyMediaTypeFilter`; with no kind included the statement also names the
/// kinds that store those media types, [`media_search_type_names`], in place of
/// the excluded ones, which matches the same rows) and parent (its child or
/// descendant), and, with `access`, what
/// `ApplyAccessFiltering` lets its user see: [`append_ancestor_predicates`]'
/// library scope, by-name kinds exempted, then [`push_access_filter`]'s
/// parental, version and owner rules. `ExcludeVersionsOfMatchedPrimaries` then
/// drops a version whose primary is among those rows, which is why they are
/// materialised first.
///
/// The score is upstream's `CASE`: 100 for `CleanName` equal to `clean`, 80
/// when it starts with it, 75 when it holds `clean` and a space, 50 otherwise
/// (a match on `OriginalTitle` or `SortName` alone). `CleanName` and `clean`
/// are both lower case and hold no `LIKE` wildcard, so `substr` and `instr`
/// compare as EF's `StartsWith` and `Contains` translations do.
pub(crate) fn build_search_provider_query(
    query: &ferrofin_traits::library::SearchProviderQuery,
    clean: &str,
    access: Option<&InternalItemsQuery>,
    limit: i32,
) -> QueryBuilder<'static> {
    let media_kinds = media_search_type_names(query);
    let mut qb = QueryBuilder::new(
        r#"WITH matched AS MATERIALIZED (SELECT bi."Id", bi."PrimaryVersionId", CASE WHEN bi."CleanName" = "#,
    );
    qb.push_bind(clean.to_owned())
        .push(r#" THEN 100 WHEN substr(bi."CleanName", 1, "#)
        .push_bind(i32::try_from(clean.chars().count()).unwrap_or(i32::MAX))
        .push(") = ")
        .push_bind(clean.to_owned())
        .push(r#" THEN 80 WHEN instr(bi."CleanName", "#)
        .push_bind(format!("{clean} "))
        .push(r#") > 0 THEN 75 ELSE 50 END AS "Score", bi."Type" = "#)
        .push_bind(stored_type_name(BaseItemKind::Playlist).unwrap_or_default())
        .push(r#" AS "IsPlaylist" FROM "BaseItems" bi WHERE bi."Id" <> "#)
        .push_bind(PLACEHOLDER_ID)
        // `+` when kinds are included or a media type's kinds are sought, as in the
        // item query: as a seek term it picks a `Type`-led index that reads the rows
        // in `PresentationUniqueKey` order, one table page after another at random
        // (gl-2240). Guide programmes are all virtual, so a search that may list
        // them skips them in the index. Pinned by
        // `a_typed_search_provider_statement_seeks_type_and_library`,
        // `a_media_type_search_provider_statement_seeks_the_kinds_that_store_it` and
        // `an_untyped_search_provider_statement_seeks_the_libraries`.
        .push(
            if media_kinds.is_none()
                && (query.include_item_types.is_empty()
                    || query
                        .include_item_types
                        .contains(&BaseItemKind::LiveTvProgram))
            {
                r#" AND bi."IsVirtualItem" = 0"#
            } else {
                r#" AND +bi."IsVirtualItem" = 0"#
            },
        );
    push_search_term(&mut qb, &query.search_term, true);

    if let Some(kinds) = &media_kinds {
        qb.push(" AND ");
        push_in_list(&mut qb, r#"bi."Type""#, kinds);
    } else if query.include_item_types.is_empty() {
        let excluded = stored_type_names(&query.exclude_item_types);
        if !excluded.is_empty() {
            qb.push(" AND NOT ");
            push_in_list(&mut qb, r#"bi."Type""#, &excluded);
        }
    } else {
        let included = stored_type_names(&query.include_item_types);
        if !included.is_empty() {
            qb.push(" AND ");
            push_in_list(&mut qb, r#"bi."Type""#, &included);
        }
    }
    if !query.media_types.is_empty() {
        let media: Vec<String> = query
            .media_types
            .iter()
            .copied()
            .map(media_type_name)
            .collect();
        qb.push(" AND ");
        // `+` beside the kinds: as a seek term the media type draws the plan back to
        // its own index, and with it to every row of that media type.
        let column = if media_kinds.is_some() {
            r#"+bi."MediaType""#
        } else {
            r#"bi."MediaType""#
        };
        push_in_list(&mut qb, column, &media);
    }
    if let Some(parent) = query.parent_id.filter(|id| !id.is_nil()) {
        let parent = guid_to_db(parent);
        qb.push(r#" AND (bi."ParentId" = "#)
            .push_bind(parent.clone())
            .push(
                r#" OR EXISTS (SELECT 1 FROM "AncestorIds" a WHERE a."ItemId" = bi."Id" AND a."ParentItemId" = "#,
            )
            .push_bind(parent)
            .push("))");
    }
    if let Some(access) = access {
        append_ancestor_predicates(&mut qb, access);
        push_access_filter(&mut qb, access, &[], TopParentTerm::Seek);
    }
    qb.push(
        r#") SELECT m."Id", m."Score", m."IsPlaylist" FROM matched m WHERE m."PrimaryVersionId" IS NULL OR NOT EXISTS (SELECT 1 FROM matched p WHERE p."Id" = m."PrimaryVersionId") ORDER BY m."Score" DESC, m."Id" LIMIT "#,
    )
    .push(limit.max(0));
    if access.is_some() {
        qb.push(r#" + (SELECT COUNT(*) FROM matched WHERE "IsPlaylist")"#);
    }
    qb
}

/// The three letter-range filters run on the substituted BoxSet row in a
/// recursive collapsed query (pinned ApplyGroupingFilter/ApplyNameFilters).
/// A by-name list's outer query runs them too (`GetItemValues`).
pub(crate) fn append_name_ranges(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    if let Some(prefix) = non_blank(filter.name_starts_with.as_ref()) {
        push_name_starts_with(qb, prefix);
    }
    if let Some(bound) = non_blank(filter.name_starts_with_or_greater.as_ref()) {
        qb.push(r#" AND lower(bi."SortName") >= "#)
            .push_bind(lower_invariant(bound));
    }
    if let Some(bound) = non_blank(filter.name_less_than.as_ref()) {
        qb.push(r#" AND lower(bi."SortName") < "#)
            .push_bind(lower_invariant(bound));
    }
}

/// v12.2 `ApplyNameFilters`' `NameStartsWith` over the `bi` row:
/// `SortName!.ToLower().StartsWith(term.ToLowerInvariant())`. Pinned EF
/// translates the row's `ToLower` to SQLite `lower`; the term takes the
/// model's `ToLowerInvariant`. `StartsWith` is literal, so `%` and `_` match
/// only themselves. A browse and a by-name list (`GetItemValues`' outer
/// query) both run it.
pub(crate) fn push_name_starts_with(qb: &mut QueryBuilder<'_>, prefix: &str) {
    let prefix = lower_invariant(prefix);
    qb.push(r#" AND substr(lower(bi."SortName"), 1, length("#)
        .push_bind(prefix.clone())
        .push(")) = ")
        .push_bind(prefix);
}

/// Keep substitution inside SQL: collapsing precedes sorting, counting and
/// paging, and can return a collection stored outside the queried library.
fn build_box_set_query(
    backend: Backend,
    filter: &InternalItemsQuery,
    shape: QueryShape,
) -> QueryBuilder<'static> {
    let (mut qb, history) = start_statement(
        backend,
        filter,
        r#"WITH candidate_ids AS MATERIALIZED (
        SELECT bi."Id" FROM "BaseItems" bi WHERE "#,
    );
    if group_by_presentation_unique_key(filter) {
        push_group_head(&mut qb);
        append_predicates_with(&mut qb, filter, history);
        push_group_tail(&mut qb);
    } else {
        qb.push(r#"bi."Id" <> "#).push_bind(PLACEHOLDER_ID);
        append_predicates_with(&mut qb, filter, history);
    }
    let box_set = stored_type_name(BaseItemKind::BoxSet).expect("box set type");
    // The candidates are read once: SQLite writes a list out again wherever it is
    // read, and refuses a statement that has opened 1,000 tables (gl-2342).
    // `collapsed_ids` names a set once for each of its members, so it is only read
    // with `IN`.
    qb.push(
        r#"), collapsed_ids AS MATERIALIZED (
        SELECT COALESCE(link."ParentId", bi."Id") AS "Id" FROM candidate_ids c
        JOIN "BaseItems" bi ON bi."Id" = c."Id"
        LEFT JOIN "LinkedChildren" link ON link."ChildId" = bi."Id" AND link."ChildType" = 0
            AND EXISTS (SELECT 1 FROM "BaseItems" parent
                WHERE parent."Id" = link."ParentId" AND parent."Type" = "#,
    )
    .push_bind(box_set)
    .push(")");
    let types: Vec<_> = filter
        .collapse_box_set_item_types
        .iter()
        .filter_map(|kind| stored_type_name(*kind))
        .collect();
    let all_types = filter.collapse_box_set_item_types.is_empty();
    if !all_types {
        qb.push(" AND ");
        push_in_list(&mut qb, r#"bi."Type""#, &types);
    }
    qb.push(r#" WHERE link."ParentId" IS NOT NULL OR bi."Type" <> "#)
        .push_bind(box_set);
    if !all_types {
        qb.push(" OR NOT (");
        push_in_list(&mut qb, r#"bi."Type""#, &types);
        qb.push(")");
    }
    qb.push(") ");
    qb.push(match shape {
        QueryShape::FullRows | QueryShape::CountedRows => "SELECT bi.*",
        QueryShape::IdsOnly => r#"SELECT bi."Id""#,
        QueryShape::IdAndCleanName => r#"SELECT bi."Id", bi."CleanName""#,
        QueryShape::GroupedCount => "SELECT COUNT(*)",
        QueryShape::EpisodeOrder => EPISODE_ORDER_SELECT,
        QueryShape::Count | QueryShape::TypeCounts => unreachable!("raw count shapes do not group"),
    });
    if shape == QueryShape::CountedRows {
        // [`QueryShape::GroupedCount`]'s count, in the page statement: the
        // candidates are grouped and linked once, for the page and its total.
        qb.push(
            r#", (SELECT COUNT(*) FROM "BaseItems" bi WHERE bi."Id" IN (SELECT "Id" FROM collapsed_ids)"#,
        );
        append_name_ranges(&mut qb, filter);
        qb.push(r#") AS ""#).push(PAGE_TOTAL).push(r#"""#);
    }
    qb.push(r#" FROM "BaseItems" bi WHERE bi."Id" IN (SELECT "Id" FROM collapsed_ids)"#);
    append_name_ranges(&mut qb, filter);
    if shape != QueryShape::GroupedCount {
        append_order_by(&mut qb, filter);
        append_paging(&mut qb, filter);
    }
    qb
}

/// Appends the media-attribute predicates: subtitle presence, chapter
/// images, the plugin analysis pass's not-offered anti-join, image types,
/// owned-extra presence (trailer / theme song / theme video / special
/// feature), then the `Data`-blob matches ([`append_data_blob_predicates`]).
///
/// Ports of C# `TranslateQuery`'s `HasSubtitles`, `HasChapterImages`,
/// `ImageTypes` and the owned-extra filters; the anti-join
/// (`not_offered_to_plugin`) is Ferrofin's own.
fn append_media_attribute_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    // Subtitle presence (v12 `TranslateQuery.cs:897-918`, criteria
    // `HasSubtitles`): an item matches on its own subtitle streams or an
    // alternate version's, a folder on a matching item anywhere below it.
    // Upstream's negated form is the exact complement of the positive one
    // (`!IsFolder && !own && !versions || IsFolder && !folders`), and every
    // column and id the roll-up reads is NOT NULL, so `NOT (…)` is that
    // complement in SQL too.
    if let Some(want) = filter.has_subtitles {
        qb.push(if want { " AND " } else { " AND NOT " });
        push_item_version_or_folder_matching(qb, MediaTable::Streams, &|qb, alias| {
            qb.push(format!(
                r#"{alias}."StreamType" = {}"#,
                i32::from(MediaStreamTypeEntity::Subtitle)
            ));
        });
    }
    // Chapter pictures (`TranslateQuery.cs:946-968`, criteria
    // `HasChapterImages`): the same roll-up over the chapter rows.
    if let Some(want) = filter.has_chapter_images {
        qb.push(if want { " AND " } else { " AND NOT " });
        push_item_version_or_folder_matching(qb, MediaTable::Chapters, &|qb, alias| {
            qb.push(format!(r#"{alias}."ImagePath" IS NOT NULL"#));
        });
    }
    // The plugin media-analysis pass's anti-join (Ferrofin's own; Jellyfin has
    // no such pass): the items not offered to this plugin yet. One primary-key
    // probe per row, as the table's key leads with `ItemId`
    // (`not_offered_items_probe_the_offered_key` pins it).
    if let Some(plugin) = filter.not_offered_to_plugin {
        qb.push(
            r#" AND NOT EXISTS (SELECT 1 FROM "FerrofinPluginOfferedItems" po
                WHERE po."ItemId" = bi."Id" AND po."PluginId" = "#,
        )
        .push_bind(guid_to_db(plugin))
        .push(")");
    }

    // Image presence: an `EXISTS` over the item's image rows whose `ImageType`
    // discriminant is in the requested set (C# `BaseItemRepository.TranslateQuery`:
    // `e.Images!.Any(w => imgTypes.Contains(w.ImageType))`). The dynamic image
    // providers sample their collage sources with `ImageTypes = [Primary]`.
    if !filter.image_types.is_empty() {
        let discs: Vec<i64> = filter
            .image_types
            .iter()
            .map(|t| i64::from(crate::item_repository::image_type_to_disc(*t)))
            .collect();
        qb.push(
            r#" AND EXISTS (SELECT 1 FROM "BaseItemImageInfos" ii
                WHERE ii."ItemId" = bi."Id" AND "#,
        );
        push_in_list(qb, r#"ii."ImageType""#, &discs);
        qb.push(")");
    }

    // Owned extras (`TranslateQuery.cs:1210-1274`): `ExtraType` discriminants
    // match `extra_type_from_disc` (2 = Trailer, 8 = ThemeSong, 9 = ThemeVideo);
    // a special feature is any other extra but `Unknown` (0).
    for (want, extra_type) in [
        (
            filter.has_special_feature,
            r#"x."ExtraType" NOT IN (0, 2, 8, 9)"#,
        ),
        (filter.has_trailer, r#"x."ExtraType" = 2"#),
        (filter.has_theme_song, r#"x."ExtraType" = 8"#),
        (filter.has_theme_video, r#"x."ExtraType" = 9"#),
    ] {
        if let Some(want) = want {
            qb.push(if want { " AND " } else { " AND NOT " });
            push_item_or_descendant_matching(qb, &|qb, alias| {
                push_extra_owner(qb, alias, extra_type);
            });
        }
    }

    append_data_blob_predicates(qb, filter);
}

/// The filters matched inside the serialized `Data` blob, by ordinal
/// substring as C# does: video types, 3D and placeholders (rolled up), series
/// statuses and box-set library folders.
fn append_data_blob_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    // `"VideoType":"<t>"` or `"IsoType":"<t>"` in `Data` (a disc is a folder
    // rip or an image), and `Video3DFormat`, rolled up like `HasOfficialRating`
    // (`TranslateQuery.cs:1181-1199`).
    if !filter.video_types.is_empty() {
        qb.push(" AND ");
        push_item_or_descendant_matching(qb, &|qb, alias| {
            qb.push("(");
            for (i, vt) in filter.video_types.iter().enumerate() {
                if i > 0 {
                    qb.push(" OR ");
                }
                let name = vt.json_name();
                qb.push(format!(r#"instr({alias}."Data", "#))
                    .push_bind(format!("\"VideoType\":\"{name}\""))
                    .push(format!(r#") > 0 OR instr({alias}."Data", "#))
                    .push_bind(format!("\"IsoType\":\"{name}\""))
                    .push(") > 0");
            }
            qb.push(")");
        });
    }
    if let Some(want) = filter.is_3d {
        qb.push(if want { " AND " } else { " AND NOT " });
        push_item_or_descendant_matching(qb, &|qb, alias| {
            qb.push(format!(r#"instr({alias}."Data", 'Video3DFormat') > 0"#));
        });
    }
    // `e.Data!.Contains("IsPlaceHolder\":true")`, rolled up like
    // `HasOfficialRating` (`TranslateQuery.cs:1201-1208`).
    if let Some(want) = filter.is_place_holder {
        qb.push(if want { " AND " } else { " AND NOT " });
        push_item_or_descendant_matching(qb, &|qb, alias| {
            qb.push(format!(r#"instr({alias}."Data", "#))
                .push_bind("IsPlaceHolder\":true")
                .push(") > 0");
        });
    }
    // `seriesStatus.Any(f => e.Data!.Contains(f))` (`TranslateQuery.cs:1167-1172`):
    // the status name anywhere in `Data`. EF's `Contains` is `instr`, so the
    // match is ordinal.
    if !filter.series_statuses.is_empty() {
        qb.push(" AND (");
        for (index, status) in filter.series_statuses.iter().enumerate() {
            if index > 0 {
                qb.push(" OR ");
            }
            qb.push(r#"instr(bi."Data", "#)
                .push_bind(crate::library_scan::series_status_name(*status))
                .push(") > 0");
        }
        qb.push(")");
    }
    // `boxsetFolders.Any(f => e.Data!.Contains(f))`, each folder id in its "N"
    // form (`TranslateQuery.cs:1174-1179`).
    if !filter.box_set_library_folders.is_empty() {
        qb.push(" AND (");
        for (index, folder) in filter.box_set_library_folders.iter().enumerate() {
            if index > 0 {
                qb.push(" OR ");
            }
            qb.push(r#"instr(bi."Data", "#)
                .push_bind(folder.simple().to_string())
                .push(") > 0");
        }
        qb.push(")");
    }
}

/// v12.4 `FolderAwareFilterExtensions.WhereItemOrDescendantMatches`: the row
/// matches when it satisfies `condition`, or an item below it (`AncestorIds`)
/// or linked to it (`LinkedChildren`, any link type) does. `condition` pushes
/// the predicate over a `BaseItems` alias.
///
/// The set is uncorrelated, so SQLite builds it once per statement and probes
/// it by id; `direct` is `MATERIALIZED` because it is read three times, and
/// inlined it would scan `BaseItems` for each. `NOT` in front is
/// `WhereNeitherItemNorDescendantMatches`, exact because no id in the set is
/// NULL (every column it reads is `NOT NULL`).
fn push_item_or_descendant_matching(
    qb: &mut QueryBuilder<'_>,
    condition: &dyn Fn(&mut QueryBuilder<'_>, &str),
) {
    qb.push(
        r#"(bi."Id" IN (WITH direct("Id") AS MATERIALIZED (SELECT d."Id" FROM "BaseItems" d WHERE "#,
    );
    condition(qb, "d");
    qb.push(
        r#") SELECT "Id" FROM direct
        UNION SELECT a."ParentItemId" FROM "AncestorIds" a WHERE a."ItemId" IN (SELECT "Id" FROM direct)
        UNION SELECT lc."ParentId" FROM "LinkedChildren" lc WHERE lc."ChildId" IN (SELECT "Id" FROM direct)))"#,
    );
}

/// The `condition` v12.4 hands the item-or-descendant roll-up for an extras
/// filter (`TranslateQuery.cs:1210-1274`): `{alias}` owns an extra matching
/// `extra_type` (over alias `x`), or is the primary of a version that does
/// (`WithPrimaryVersions`: an extra named after a version belongs to that
/// version). The owners are read once into `o`, and each owner's row is
/// sought by id for its `PrimaryVersionId`.
fn push_extra_owner(qb: &mut QueryBuilder<'_>, alias: &str, extra_type: &str) {
    qb.push(format!(
        r#"{alias}."Id" IN (WITH o("Id") AS MATERIALIZED (SELECT x."OwnerId" FROM "BaseItems" x WHERE x."OwnerId" IS NOT NULL AND {extra_type})
        SELECT "Id" FROM o
        UNION ALL SELECT v."PrimaryVersionId" FROM "BaseItems" v WHERE v."PrimaryVersionId" IS NOT NULL AND v."Id" IN (SELECT "Id" FROM o))"#
    ));
}

/// The language code standing for "undetermined": a list carrying it also
/// matches a stream with no language at all (v12 DescendantQueryHelper.cs:285,
/// `// und = undetermined`). Compared ordinally, so only the lower-case code
/// turns the empty-language arm on.
const UNDETERMINED_LANGUAGE: &str = "und";

/// Appends 12.1's stream-language filters — `SubtitleLanguages`, then
/// `AudioLanguages` — each as its own `AND`-ed predicate (v12
/// `BaseItemRepository.TranslateQuery.cs:920-944`): an item matches when one
/// of its own streams of that type, or one of an alternate version's, is in
/// any listed language; a folder matches when such an item sits anywhere
/// below it (see [`push_item_version_or_folder_matching`]). Then the four
/// single-language `HasNo*TrackWithLanguage` filters (`:826-895`), each the
/// complement of the same roll-up for its stream type and, for the internal
/// and external subtitle forms, its side of `IsExternal`. Their language is
/// matched under every code a stream in it can carry
/// (`GetStreamLanguageCodes`), any casing of `und` as `und`.
///
/// The lists are matched exactly as stored — no such codes and no case
/// folding, so the `StreamType`/`Language` index serves the `IN`. Empty lists
/// and blank languages push nothing: the statement is byte-identical to one
/// without the filters.
fn append_stream_language_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    for (languages, stream_type) in [
        (&filter.subtitle_languages, MediaStreamTypeEntity::Subtitle),
        (&filter.audio_languages, MediaStreamTypeEntity::Audio),
    ] {
        if languages.is_empty() {
            continue;
        }
        qb.push(" AND ");
        push_item_version_or_folder_matching(qb, MediaTable::Streams, &|qb, alias| {
            push_stream_match(qb, alias, stream_type, languages);
        });
    }
    // The single-language absence filters (`TranslateQuery.cs:826-895`): an
    // item matches when neither it nor an alternate version has such a
    // stream, a folder when no item below it has one. Upstream's form is the
    // exact complement of the roll-up, as for `HasSubtitles = false`.
    for (language, stream_type, external) in [
        (
            &filter.has_no_audio_track_with_language,
            MediaStreamTypeEntity::Audio,
            None,
        ),
        (
            &filter.has_no_internal_subtitle_track_with_language,
            MediaStreamTypeEntity::Subtitle,
            Some(false),
        ),
        (
            &filter.has_no_external_subtitle_track_with_language,
            MediaStreamTypeEntity::Subtitle,
            Some(true),
        ),
        (
            &filter.has_no_subtitle_track_with_language,
            MediaStreamTypeEntity::Subtitle,
            None,
        ),
    ] {
        let Some(language) = non_blank(language.as_ref()) else {
            continue;
        };
        let languages = crate::localization_manager::media_stream_language_codes(language);
        qb.push(" AND NOT ");
        push_item_version_or_folder_matching(qb, MediaTable::Streams, &|qb, alias| {
            push_stream_match(qb, alias, stream_type, &languages);
            if let Some(external) = external {
                qb.push(format!(
                    r#" AND {alias}."IsExternal" = {}"#,
                    i32::from(external)
                ));
            }
        });
    }
}

/// The per-item media table a v12 `FolderMatchCriteria` reads: the stream
/// rows for `HasSubtitles` and `HasMediaStreamType`, the chapter rows for
/// `HasChapterImages` (`DescendantQueryHelper.MatchingMediaOwnerIds`).
#[derive(Clone, Copy)]
enum MediaTable {
    Streams,
    Chapters,
}

impl MediaTable {
    fn name(self) -> &'static str {
        match self {
            Self::Streams => "MediaStreamInfos",
            Self::Chapters => "Chapters",
        }
    }
}

/// Pushes the stream rows a v12 `HasMediaStreamType(type, languages)` criteria
/// selects, over the `MediaStreamInfos` row aliased `alias` — the shared
/// definition at v12 `DescendantQueryHelper.cs:280-294`:
/// `StreamType == type && (languages.Contains(Language) ||
/// (languages.Contains("und") && string.IsNullOrEmpty(Language)))`.
///
/// Internal and external streams both count (`IsExternal = null`).
fn push_stream_match(
    qb: &mut QueryBuilder<'_>,
    alias: &str,
    stream_type: MediaStreamTypeEntity,
    languages: &[String],
) {
    qb.push(format!(
        r#"{alias}."StreamType" = {} AND ("#,
        i32::from(stream_type)
    ));
    push_in_list(qb, &format!(r#"{alias}."Language""#), languages);
    if languages.iter().any(|l| l == UNDETERMINED_LANGUAGE) {
        qb.push(format!(
            r#" OR {alias}."Language" IS NULL OR {alias}."Language" = ''"#
        ));
    }
    qb.push(")");
}

/// Pushes v12's item-or-version-or-folder roll-up for a media criteria
/// (`BaseItemRepository.TranslateQuery.cs:920-944`):
///
/// ```text
/// (!IsFolder && (own media matches || Id in PrimaryVersionIdsMatching))
///   || (IsFolder && Id in FolderIdsMatching)
/// ```
///
/// `matches` pushes the criteria over an alias of `table`'s rows. The
/// non-folder arm reads the item's own rows, then the primaries whose
/// alternate version matches ([`push_primary_versions_matching`]). The
/// folder arm is `DescendantQueryHelper.GetFolderIdsMatching`
/// (`DescendantQueryHelper.cs:177-217`): every closure ancestor of a matching
/// item or of a primary reported for it, every container that links to one of
/// those at any depth (`ResolveLinkParents`, `:323-374`, whose frontier loop is
/// the recursive `link_parents` CTE — `UNION` stops a cyclic link on the
/// resolved set exactly as the loop does), those containers' ancestors, and
/// one more closure hop over both chains, which reaches the `UserRootFolder`.
/// Alternate-version links (`LocalAlternateVersion` / `LinkedAlternateVersion`)
/// are second files, not children, so they are never walked.
///
/// Both sub-selects are uncorrelated, so SQLite evaluates each once per
/// statement, and only when a row reaches its arm. `hierarchy` is made
/// `DISTINCT` (a set either way): every matching item contributes each of its
/// ancestors, and the link walk and the last closure hop then seek once per
/// folder rather than once per item — on the 20k-item bench library,
/// `audioLanguages=und` resolves its folders in 32 ms instead of 75.
/// `HasSubtitles`, the `HasNo*TrackWithLanguage` filters and
/// `HasChapterImages` take the same shape.
///
/// `+`: the same plan pin as [`push_is_played`] on both `IsFolder` disjuncts,
/// so a browse of three or more kinds keeps its `(Type, TopParentId)` seek
/// instead of a `MULTI-INDEX OR` over every row of every library in scope.
fn push_item_version_or_folder_matching(
    qb: &mut QueryBuilder<'_>,
    table: MediaTable,
    matches: &dyn Fn(&mut QueryBuilder<'_>, &str),
) {
    let media = table.name();
    let container_link = format!(
        r#"lc."ChildType" NOT IN ({}, {})"#,
        i32::from(LinkedChildType::LocalAlternateVersion),
        i32::from(LinkedChildType::LinkedAlternateVersion)
    );
    qb.push(format!(
        r#"((+bi."IsFolder" = 0 AND (EXISTS (SELECT 1 FROM "{media}" ms WHERE ms."ItemId" = bi."Id" AND "#
    ));
    matches(qb, "ms");
    qb.push(r#") OR bi."Id" IN ("#);
    push_primary_versions_matching(qb, table, matches);
    qb.push(format!(
        r#"))) OR (+bi."IsFolder" = 1 AND bi."Id" IN (WITH RECURSIVE matched("Id") AS (SELECT ms."ItemId" FROM "{media}" ms WHERE "#
    ));
    matches(qb, "ms");
    qb.push(" UNION ");
    push_primary_versions_matching(qb, table, matches);
    qb.push(format!(
        r#"), hierarchy("Id") AS (
            SELECT DISTINCT a."ParentItemId" FROM "AncestorIds" a WHERE a."ItemId" IN (SELECT "Id" FROM matched)
        ), link_parents("Id") AS (
            SELECT lc."ParentId" FROM "LinkedChildren" lc
            WHERE {container_link} AND (lc."ChildId" IN (SELECT "Id" FROM matched) OR lc."ChildId" IN (SELECT "Id" FROM hierarchy))
            UNION
            SELECT lc."ParentId" FROM link_parents f
            JOIN "LinkedChildren" lc ON lc."ChildId" = f."Id" WHERE {container_link}
            UNION
            SELECT lc."ParentId" FROM link_parents f
            JOIN "AncestorIds" a ON a."ItemId" = f."Id"
            JOIN "LinkedChildren" lc ON lc."ChildId" = a."ParentItemId" WHERE {container_link}
        ), link_ancestors("Id") AS (
            SELECT a."ParentItemId" FROM "AncestorIds" a WHERE a."ItemId" IN (SELECT "Id" FROM link_parents)
        ) SELECT "Id" FROM hierarchy
        UNION SELECT "Id" FROM link_parents
        UNION SELECT "Id" FROM link_ancestors
        UNION SELECT a."ParentItemId" FROM "AncestorIds" a
            WHERE a."ItemId" IN (SELECT "Id" FROM hierarchy) OR a."ItemId" IN (SELECT "Id" FROM link_ancestors))))"#
    ));
}

/// Pushes v12 `DescendantQueryHelper.GetPrimaryVersionIdsMatching`
/// (`DescendantQueryHelper.cs:231-253`): the `PrimaryVersionId` of every
/// alternate version whose own rows of `table` match. Anchored on the
/// alternates, so the partial `IX_BaseItems_PrimaryVersionId` keeps it to the
/// few items that are second files, each costing one seek into the table.
fn push_primary_versions_matching(
    qb: &mut QueryBuilder<'_>,
    table: MediaTable,
    matches: &dyn Fn(&mut QueryBuilder<'_>, &str),
) {
    qb.push(format!(
        r#"SELECT v."PrimaryVersionId" FROM "BaseItems" v WHERE v."PrimaryVersionId" IS NOT NULL AND EXISTS (SELECT 1 FROM "{}" ms WHERE ms."ItemId" = v."Id" AND "#,
        table.name()
    ));
    matches(qb, "ms");
    qb.push(")");
}

/// Appends the `UserData`-backed predicates (favorite / favorite-or-liked / liked
/// / played / resumable) scoped to the query's user — the C# `TranslateQuery`
/// blocks at `BaseItemRepository.TranslateQuery.cs:514-603` (v12).
///
/// `IsPlayed` is [`push_is_played`]: a leaf's own state, a folder's roll-up.
/// A query for listed ids tests each leaf by itself
/// ([`push_leaf_is_played_per_row`]).
fn append_user_data_predicates(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    history: History,
) {
    let Some(user_id) = filter.user_id() else {
        return;
    };
    let uid = guid_to_db(user_id);

    if let Some(want) = filter.is_favorite {
        push_user_data_exists(qb, &uid, r#"ud."IsFavorite" = 1"#, want);
    }
    if let Some(want) = filter.is_favorite_or_liked {
        push_user_data_exists(qb, &uid, r#"ud."IsFavorite" = 1"#, want);
    }
    if let Some(want) = filter.is_liked {
        // `UserItemData.MinLikeValue` is 6.5 on the 0-10 rating scale, not 7 — a
        // 6.5 rating is "liked" upstream.
        push_user_data_exists(qb, &uid, r#"ud."Rating" >= 6.5"#, want);
    }
    if let Some(want) = filter.is_played {
        let leaf = |qb: &mut QueryBuilder<'_>, alias: &str, uid: &str| {
            if filter.item_ids.is_empty() {
                push_leaf_is_played(qb, alias, uid, history);
            } else {
                push_leaf_is_played_per_row(qb, alias, uid);
            }
        };
        push_is_played_filter(qb, &uid, filter, want, leaf, history);
    }
    if let Some(want) = filter.is_resumable {
        push_resumable_predicate(qb, &uid, want, filter, history);
    }
}

/// How a statement reads what the user's history says about versions and started items.
#[derive(Clone, Copy, PartialEq, Eq)]
enum History {
    /// By a subquery at each place that asks for it.
    Subqueries,
    /// From the lists it starts with ([`push_history_lists`]).
    Lists,
}

/// `select` as the start of a statement, after the lists of the user's history where
/// `filter` asks for it more than once: `IsResumable` true, and on PostgreSQL `IsPlayed`
/// too, which asks up to eight times. SQLite's `IsPlayed` keeps its subqueries (owner
/// decision 2026-12-26). A query for listed ids tests each item's played state by itself
/// ([`push_leaf_is_played_per_row`]).
fn start_statement(
    backend: Backend,
    filter: &InternalItemsQuery,
    select: &str,
) -> (QueryBuilder<'static>, History) {
    let lists_played =
        backend == Backend::Postgres && filter.is_played.is_some() && filter.item_ids.is_empty();
    let user_id = filter
        .user_id()
        .filter(|_| lists_played || filter.is_resumable == Some(true));
    let Some(user_id) = user_id else {
        return (QueryBuilder::new(select), History::Subqueries);
    };
    let mut qb = QueryBuilder::new("WITH ");
    push_history_lists(&mut qb, &guid_to_db(user_id));
    match select.strip_prefix("WITH ") {
        Some(own_lists) => qb.push(", ").push(own_lists),
        None => qb.push(" ").push(select),
    };
    (qb, History::Lists)
}

/// The lists a statement asks for again and again, each made once: the ids of
/// [`push_played_groups`] (`played_groups`) and of [`push_in_progress_ids`]
/// (`progress`). Neither holds a NULL: `NOT IN` a list with one is true of no row.
///
/// The user's own played rows are not a third one. They are read from an index, and
/// PostgreSQL knows their number but not a list's: with 7,700 of them, 16 clients wait
/// 29 ms instead of 22 for the films they can resume.
fn push_history_lists(qb: &mut QueryBuilder<'_>, uid: &str) {
    qb.push(r#""played_groups"("PrimaryVersionId") AS MATERIALIZED "#);
    push_played_groups(qb, uid, History::Subqueries);
    qb.push(r#", "progress"("ItemId") AS MATERIALIZED "#);
    push_in_progress_ids(qb, uid, History::Subqueries);
}

/// v12.2 `BuildIsPlayedFilter` (`TranslateQuery.cs:38-48`) on the row
/// `alias`, the one predicate the `IsPlayed` filter and the
/// `IsPlayed`/`IsUnplayed` sort keys share: "Folders (Series, Seasons,
/// BoxSets, albums, ...) carry no played state of their own and count as
/// played once no descendant is left unplayed", so a folder's own `UserData`
/// row is never read; a leaf is [`push_leaf_is_played`]. A folder with no
/// accessible leaf at all is played. Never NULL, so `NOT` inverts it.
///
/// `+`: a plan pin on both `IsFolder` terms. Unpinned, a browse of three or
/// more kinds turns the two disjuncts into a `MULTI-INDEX OR` over
/// `IX_BaseItems_TopParentId_IsFolder_…`, whose two halves are every row of
/// every library in scope, instead of its `(Type, TopParentId)` seek.
pub(crate) fn push_is_played(
    qb: &mut QueryBuilder<'_>,
    alias: &str,
    user_id: &str,
    filter: &InternalItemsQuery,
) {
    push_is_played_with(
        qb,
        alias,
        user_id,
        filter,
        |qb, alias, uid| push_leaf_is_played(qb, alias, uid, History::Subqueries),
        History::Subqueries,
    );
}

/// The `IsPlayed` filter on `bi`: [`push_is_played_with`], or its negation.
///
/// Where the filter leaves folders out (the "latest" rows), "not played" asks
/// the leaf alone. The half for folders matches no row there, but PostgreSQL
/// plans its three walks of a folder's descendants for every statement: 25 ms of
/// planning against 16 for the latest episodes of the home screen. "Played" keeps
/// both halves, because the leaf's lists by themselves are something SQLite can
/// seek by, which would be another plan.
fn push_is_played_filter(
    qb: &mut QueryBuilder<'_>,
    user_id: &str,
    filter: &InternalItemsQuery,
    want: bool,
    leaf: impl Fn(&mut QueryBuilder<'_>, &str, &str),
    history: History,
) {
    qb.push(if want { " AND " } else { " AND NOT " });
    if !want && filter.is_folder == Some(false) {
        leaf(qb, "bi", user_id);
    } else {
        push_is_played_with(qb, "bi", user_id, filter, leaf, history);
    }
}

/// [`push_is_played`] with `leaf` testing a leaf's own state, and `history` the
/// leaves below a folder.
fn push_is_played_with(
    qb: &mut QueryBuilder<'_>,
    alias: &str,
    user_id: &str,
    filter: &InternalItemsQuery,
    leaf: impl Fn(&mut QueryBuilder<'_>, &str, &str),
    history: History,
) {
    qb.push(format!(r#"((+{alias}."IsFolder" = 1 AND NOT "#));
    push_has_unplayed_leaf(qb, alias, user_id, filter, history);
    qb.push(format!(r#") OR (+{alias}."IsFolder" = 0 AND "#));
    leaf(qb, alias, user_id);
    qb.push("))");
}

/// v12 `BuildLeafIsPlayedFilter` (`TranslateQuery.cs:50-67`) on `alias`: the
/// item has a played row of its own, OR it is the primary of a version group
/// in which any version (itself included) has one, OR it is a version whose
/// group's primary is such a primary. Alternates are hidden from general
/// queries, so this is what lets the version that was actually watched mark
/// the title played. Same uncorrelated-`IN` shape as
/// [`push_user_data_exists`]: each list is materialized once per statement.
/// [`push_leaf_is_played_per_row`] tests the same rule one row at a time; a
/// change to the rule changes both.
fn push_leaf_is_played(qb: &mut QueryBuilder<'_>, alias: &str, user_id: &str, history: History) {
    qb.push(format!(
        r#"({alias}."Id" IN (SELECT ud."ItemId" FROM "UserData" ud WHERE ud."UserId" = "#
    ))
    .push_bind(user_id.to_owned())
    .push(format!(r#" AND ud."Played" = 1) OR {alias}."Id" IN "#));
    push_played_groups(qb, user_id, history);
    qb.push(format!(
        r#" OR ({alias}."PrimaryVersionId" IS NOT NULL AND {alias}."PrimaryVersionId" IN "#
    ));
    push_played_groups(qb, user_id, history);
    qb.push("))");
}

/// `playedGroupIds` of v12 `BuildLeafIsPlayedFilter`: the primaries of every
/// version group holding a played row of the user's, whichever version
/// carries it. From the statement's list where it has one.
fn push_played_groups(qb: &mut QueryBuilder<'_>, user_id: &str, history: History) {
    if history == History::Lists {
        qb.push(r#"(SELECT "PrimaryVersionId" FROM "played_groups")"#);
        return;
    }
    qb.push(
        r#"(SELECT v."PrimaryVersionId" FROM "BaseItems" v WHERE v."PrimaryVersionId" IS NOT NULL AND "#,
    );
    push_version_group_played(qb, user_id, r#"v."PrimaryVersionId""#);
    qb.push(")");
}

/// The test `playedGroupIds` puts on each version `v` of v12
/// `BuildLeafIsPlayedFilter`: the user has a played row on the version or on
/// its primary, whose id is `primary`.
fn push_version_group_played(qb: &mut QueryBuilder<'_>, user_id: &str, primary: &str) {
    qb.push(r#"EXISTS (SELECT 1 FROM "UserData" ud WHERE ud."UserId" = "#)
        .push_bind(user_id.to_owned())
        .push(format!(
            r#" AND ud."Played" = 1 AND (ud."ItemId" = v."Id" OR ud."ItemId" = {primary}))"#
        ));
}

/// [`push_leaf_is_played`]'s rule (v12 `BuildLeafIsPlayedFilter`: a played
/// row of its own, the primary of a played group, or a version of one) tested
/// on the one row `alias`. Each `x IN (SELECT …)` arm is written as the
/// semi-join it is, a correlated `EXISTS`, so a row costs a few seeks: its own
/// `(UserId, Played, ItemId)` rows, and its version group through the partial
/// `IX_BaseItems_PrimaryVersionId`. Nothing is built from the user's whole
/// watch history.
///
/// Only for small anchored row sets, where the lists cost more to build than
/// the rows cost to test: one folder's descendants or children
/// ([`build_is_played_query`]), the newest series' recent episodes
/// ([`build_latest_tv_episodes_query`]), a library's newest rows, read
/// until the caller has enough ([`push_newest_first_arms`], which names what
/// a caller who never has enough pays), and a query for listed ids
/// ([`append_user_data_predicates`]: the similar-items filter pass, a
/// client's `Ids`); the counts' per-row test,
/// [`push_is_played_by`], is per row for the same reason. A client may list
/// any number of ids, and no count switches the form back: past some hundreds
/// of tested rows the lists win again, by a tenth or so at 7,490
/// ([`build_latest_tv_episodes_query`] has the figures). The `IsPlayed`
/// filter of every other query, and the `IsPlayed` and `IsUnplayed` sort keys
/// of all of them (no caller in the server sorts listed ids by one; for a
/// client that does, the key builds the lists), keep the list form,
/// which suits the large result sets they range over.
fn push_leaf_is_played_per_row(qb: &mut QueryBuilder<'_>, alias: &str, user_id: &str) {
    qb.push(format!(
        r#"(EXISTS (SELECT 1 FROM "UserData" ud WHERE ud."ItemId" = {alias}."Id" AND ud."UserId" = "#
    ))
    .push_bind(user_id.to_owned())
    .push(format!(
        r#" AND ud."Played" = 1) OR EXISTS (SELECT 1 FROM "BaseItems" v WHERE v."PrimaryVersionId" = {alias}."Id" AND "#
    ));
    // The primary is named by the outer row's column, which the condition on `v` just before it
    // makes the same value, for any outer row. Naming that row twice keeps PostgreSQL from
    // testing every version on the server once instead.
    push_version_group_played(qb, user_id, &format!(r#"{alias}."Id""#));
    qb.push(format!(
        r#") OR ({alias}."PrimaryVersionId" IS NOT NULL AND EXISTS (SELECT 1 FROM "BaseItems" v WHERE v."PrimaryVersionId" = {alias}."PrimaryVersionId" AND "#
    ));
    push_version_group_played(qb, user_id, &format!(r#"{alias}."PrimaryVersionId""#));
    qb.push(")))");
}

/// v12.4 `DescendantQueryHelper.IsPlayedBy` on the row whose id is `id`, the
/// played test of every played/total count (`ItemCountService.cs:417, :620,
/// :738`): a played row of its own, or of a version linked under it
/// (`LinkedChildren` types 2 and 3). A version listed on its own (its primary
/// in another library, or gone) is played by its own rows alone, as it
/// renders (`GetResumeUserDataBatch` leaves a queried version its own data);
/// the `IsPlayed` filter's [`push_leaf_is_played`] also credits it its
/// group's plays, as upstream's `BuildLeafIsPlayedFilter` does.
///
/// Correlated seeks per row, so the counted rows drive: the leaf's own
/// `(UserId, Played, ItemId)` rows, then its version links by `ParentId`.
/// Why per row: with the version-group rule this replaced, measured alone on
/// a copy of the bench corpus database (a 4,031-row history), a 39-leaf
/// series' played count alone took 0.33 ms in the list form, against 0.06 ms
/// for one statement counting both per row.
/// This rule's own cost on that corpus is unmeasured; the release
/// measurement reads it.
pub(crate) fn push_is_played_by(qb: &mut QueryBuilder<'_>, id: &str, user_id: &str) {
    qb.push(format!(
        r#"(EXISTS (SELECT 1 FROM "UserData" ud WHERE ud."ItemId" = {id} AND ud."UserId" = "#
    ))
    .push_bind(user_id.to_owned())
    // `CROSS JOIN`: the item's few links stay the outer loop, never the
    // user's played rows. The user is in the `ON` because PostgreSQL's text
    // looks a row up by that alone.
    .push(r#" AND ud."Played" = 1) OR EXISTS (SELECT 1 FROM "LinkedChildren" vl CROSS JOIN "UserData" vu ON vu."ItemId" = vl."ChildId" AND vu."UserId" = "#)
    .push_bind(user_id.to_owned())
    .push(format!(
        r#" AND vu."Played" = 1 WHERE vl."ParentId" = {id} AND vl."ChildType" IN ({}, {})))"#,
        i32::from(LinkedChildType::LocalAlternateVersion),
        i32::from(LinkedChildType::LinkedAlternateVersion)
    ));
}

/// The ids [`push_leaf_is_played`] holds for, as one uncorrelated list: the
/// user's own played rows, the played groups' primaries, and every version of
/// those primaries.
fn push_played_leaf_ids(qb: &mut QueryBuilder<'_>, user_id: &str, history: History) {
    qb.push(r#"(SELECT ud."ItemId" FROM "UserData" ud WHERE ud."UserId" = "#)
        .push_bind(user_id.to_owned())
        .push(r#" AND ud."Played" = 1 UNION SELECT g."PrimaryVersionId" FROM "#);
    push_played_groups(qb, user_id, history);
    qb.push(r#" g UNION SELECT v2."Id" FROM "BaseItems" v2 WHERE v2."PrimaryVersionId" IN "#);
    push_played_groups(qb, user_id, history);
    qb.push(")");
}

/// v12.2 `BuildHasDescendantFilter` (`QueryBuilding.cs:707-721`) over the
/// unplayed leaves of `BuildIsPlayedFilter`: `alias` has an
/// [`ACCESSIBLE_LEAF`] that passes the parental restrictions and is not
/// [`push_leaf_is_played`] in its `AncestorIds` closure, among its
/// `LinkedChildren` (a box set's or playlist's members), or in the closure of
/// a linked child (a series in a collection).
///
/// Correlated per folder, unlike [`push_folders_with_leaf`]: the unplayed
/// leaves have no `UserData` row to drive from. Each arm seeks the folder's
/// own rows (`IX_AncestorIds_ParentItemId`, the `LinkedChildren` key) and
/// stops at the first unplayed leaf; `CROSS JOIN` keeps the leaf a primary-key
/// probe, so the planner never starts from every leaf in the library (the
/// pin [`push_folder_is_resumable`] measures).
fn push_has_unplayed_leaf(
    qb: &mut QueryBuilder<'_>,
    alias: &str,
    user_id: &str,
    filter: &InternalItemsQuery,
    history: History,
) {
    let unplayed_leaf = |qb: &mut QueryBuilder<'_>| {
        qb.push(ACCESSIBLE_LEAF);
        append_parental_restrictions(qb, filter, "l");
        qb.push(" AND NOT ");
        push_leaf_is_played(qb, "l", user_id, history);
    };
    qb.push(format!(
        r#"(EXISTS (SELECT 1 FROM "AncestorIds" a
            CROSS JOIN "BaseItems" l ON l."Id" = a."ItemId"
            WHERE a."ParentItemId" = {alias}."Id" AND "#
    ));
    unplayed_leaf(qb);
    qb.push(format!(
        r#") OR EXISTS (SELECT 1 FROM "LinkedChildren" lc
            CROSS JOIN "BaseItems" l ON l."Id" = lc."ChildId"
            WHERE lc."ParentId" = {alias}."Id" AND "#
    ));
    unplayed_leaf(qb);
    qb.push(format!(
        r#") OR EXISTS (SELECT 1 FROM "LinkedChildren" lc
            CROSS JOIN "AncestorIds" a ON a."ParentItemId" = lc."ChildId"
            CROSS JOIN "BaseItems" l ON l."Id" = a."ItemId"
            WHERE lc."ParentId" = {alias}."Id" AND "#
    ));
    unplayed_leaf(qb);
    qb.push("))");
}

/// The in-progress `UserData` rows of the user: `PlaybackPositionTicks > 0`
/// (v12 `TranslateQuery.cs:558-559`, `inProgress`). Read from the statement's
/// list where it has one ([`push_history_lists`]), otherwise emitted as an
/// uncorrelated `SELECT` so SQLite materializes the user's list once and
/// drives the outer query through the `BaseItems` primary key — the IN form
/// [`push_user_data_exists`] measures at 105× the correlated `EXISTS`.
fn push_in_progress_ids(qb: &mut QueryBuilder<'_>, uid: &str, history: History) {
    if history == History::Lists {
        qb.push(r#"(SELECT "ItemId" FROM "progress")"#);
        return;
    }
    qb.push(r#"(SELECT ud."ItemId" FROM "UserData" ud WHERE ud."UserId" = "#)
        .push_bind(uid.to_owned())
        .push(r#" AND ud."PlaybackPositionTicks" > 0)"#);
}

/// Every id [`push_resumable_predicate`]'s `want == true` arm can match, once
/// each: the user's in-progress items (its non-folder arm), and the
/// `AncestorIds` parents of the user's in-progress leaves and of the leaves
/// [`push_played_leaf_ids`] lists (the two arms of
/// [`push_folder_is_resumable`], less the tests on the leaf and on the
/// folder's kind). Read from the user's history and, for the played version
/// groups, the alternate versions ([`push_played_groups`]), so it never walks
/// the library's items.
///
/// `DISTINCT` over `UNION ALL`, not `UNION`: SQLite 3.54 runs every
/// `UNION` as a merge that sorts each arm with its duplicates, here every
/// parent of every leaf, where `DISTINCT` drops a duplicate as it is read
/// (for a 4,889-row history the statement takes 2.6 ms with `UNION`, 2.2 with
/// `DISTINCT`).
///
/// `INDEXED BY` on the played leaves is a plan pin: with the `CROSS JOIN` it becomes one
/// lookup for each leaf on PostgreSQL, which otherwise reads all of `AncestorIds` for a
/// long history. The leaves in progress are few, and it looks those up by itself.
///
/// `has_folder`: one row, or none where no folder of the kinds `folders` is in the
/// libraries `filter` names (a library of films). With none the played leaves are not
/// read, which is most of the work after a long history.
fn push_resume_candidates(
    qb: &mut QueryBuilder<'_>,
    uid: &str,
    folders: &[String],
    filter: &InternalItemsQuery,
    history: History,
) {
    qb.push(r#"(SELECT DISTINCT "ItemId" FROM (SELECT ip."ItemId" FROM "#);
    push_in_progress_ids(qb, uid, history);
    qb.push(r#" ip UNION ALL SELECT a."ParentItemId" FROM "#);
    push_in_progress_ids(qb, uid, history);
    qb.push(r#" ip CROSS JOIN "AncestorIds" a ON a."ItemId" = ip."ItemId" UNION ALL SELECT a."ParentItemId" FROM "#);
    push_any_item(qb, &KIND_LOOKUP, folders, filter);
    qb.push(" AS has_folder CROSS JOIN ");
    push_played_leaf_ids(qb, uid, history);
    qb.push(
        r#" pl CROSS JOIN "AncestorIds" a INDEXED BY "sqlite_autoindex_AncestorIds_1"
        ON a."ItemId" = pl."ItemId") listed)"#,
    );
}

/// Every id a resume query can match when no folder can
/// ([`resumable_folder_kinds`]), once each: the user's in-progress items
/// ([`push_in_progress_ids`]), a handful. `DISTINCT`: one `UserData` row per
/// custom data key.
///
/// `has_item`: one row, or none where no item of the media types (jellyfin-web
/// asks every home screen for books) or of the kinds is in the libraries. With
/// none the loops inside it never start, so the user's rows are not read; read
/// regardless, they cost that request 0.65 ms against 0.22 for a 4,886-row
/// history (no index holds the position, so the read grows with the history:
/// 1.1 ms for audio over 12,886 rows, where testing every track took 3.1). It is
/// a table of its own because SQLite makes the same test inside `resumed` (`AND
/// EXISTS (…)`) a join that walks every item of the media type for every row
/// (19 ms).
fn push_resume_leaves(
    qb: &mut QueryBuilder<'_>,
    uid: &str,
    filter: &InternalItemsQuery,
    history: History,
) {
    let named = if names_leaf_media(filter) {
        Some((&MEDIA_TYPE_LOOKUP, media_type_names(filter)))
    } else if filter.include_item_types.is_empty() {
        None
    } else {
        Some((&KIND_LOOKUP, stored_type_names(&filter.include_item_types)))
    };
    if let Some((lookup, values)) = named {
        push_any_item(qb, lookup, &values, filter);
        qb.push(" AS has_item CROSS JOIN ");
    }
    qb.push(r#"(SELECT DISTINCT "ItemId" FROM "#);
    push_in_progress_ids(qb, uid, history);
    qb.push(")");
}

/// How [`push_any_item`] looks an item up by its stored kind.
const KIND_LOOKUP: [&str; 2] = ["Type", "IX_BaseItems_Type_TopParentId_Id"];

/// How [`push_any_item`] looks an item up by its media type.
const MEDIA_TYPE_LOOKUP: [&str; 2] = [
    "MediaType",
    "IX_BaseItems_MediaType_TopParentId_IsVirtualItem_PresentationUniqueKey",
];

/// `(SELECT 1 …)`: one row when an item whose `column` is one of `values` is
/// in the libraries `filter` names; anywhere on the server, when it names none
/// or lets by-name items through beside them ([`scoped_by_name_types`]).
///
/// Each value is looked up by itself, and `INDEXED BY` makes that one lookup
/// on PostgreSQL too. For the plain `WHERE … LIMIT 1` it expects to meet such
/// an item soon and reads the table, all of it when there is none: 26 ms for
/// 85,142 items, on every request for books on a server without them. The
/// `BETWEEN` says nothing the `=` has not. It makes PostgreSQL expect few such
/// items, where for a third of them it would read all of an index that begins
/// with another column (1 ms, before PostgreSQL 18).
fn push_any_item(
    qb: &mut QueryBuilder<'_>,
    [column, index]: &[&str; 2],
    values: &[String],
    filter: &InternalItemsQuery,
) {
    qb.push("(SELECT 1 FROM json_each(")
        .push_bind(serde_json::json!(values).to_string())
        .push(format!(
            r#") AS k CROSS JOIN "BaseItems" m INDEXED BY "{index}"
            ON m."{column}" = k.value AND m."{column}"
            BETWEEN CAST(k.value AS TEXT) AND CAST(k.value AS TEXT)"#
        ));
    if !filter.top_parent_ids.is_empty() && scoped_by_name_types(filter).is_empty() {
        qb.push(" AND ");
        push_in_list(
            qb,
            r#"m."TopParentId""#,
            &to_guid_strings(&filter.top_parent_ids),
        );
    }
    qb.push(" LIMIT 1)");
}

/// `DescendantQueryHelper.IsCountableLeaf` (v12 `DescendantQueryHelper.cs:21-22`):
/// real leaf media — neither a folder nor a virtual (missing / unaired) item —
/// on the `l` alias.
const COUNTABLE_LEAF: &str = r#"l."IsFolder" = 0 AND l."IsVirtualItem" = 0"#;

/// [`COUNTABLE_LEAF`] as `GetAccessFilteredLeafItemsQuery(context, user)`
/// (v12.2 `QueryBuilding.cs:691-702`) returns it without `includeOwnedItems`:
/// `ApplyAccessFiltering` (`:459-483`) drops owned non-extras and, through
/// `ApplyAlternateVersionFiltering`, a version only while its primary exists
/// in the same library ([`ALTERNATE_VERSION_HIDDEN`]'s rule): a version whose
/// primary is gone is a leaf of its own. The caller appends parental
/// restrictions for the same leaf. `TopParentIds` is empty on the fresh
/// `InternalItemsQuery(user)`.
const ACCESSIBLE_LEAF: &str = r#"l."IsFolder" = 0 AND l."IsVirtualItem" = 0
    AND (l."PrimaryVersionId" IS NULL OR NOT EXISTS (SELECT 1 FROM "BaseItems" p
         WHERE p."Id" = l."PrimaryVersionId" AND p."TopParentId" IS l."TopParentId"))
    AND (l."OwnerId" IS NULL OR l."OwnerId" = '00000000-0000-0000-0000-000000000000'
         OR l."ExtraType" IS NOT NULL)"#;

/// Pushes `bi."Id" IN (<the folders with a leaf descendant in `leaf_set`>)`:
/// the `AncestorIds` arm of v12 `BuildHasDescendantFilter`
/// (v12.2 `QueryBuilding.cs:707-721`), driven from the user's `UserData` rows that
/// satisfy `ud_cond` rather than correlated per folder — the user's played /
/// in-progress rows times their ancestors is a few hundred to a few thousand
/// pairs, materialized once, where the per-folder walk costs every folder its
/// descendants.
///
/// The `LinkedChildren` arm (`:718-720`) is not emitted: the only kinds this
/// predicate is ever applied to are `Series` and `Season`
/// (`_resumableFolderKinds`), and neither has linked children — the arm can
/// never match for them.
fn push_folders_with_leaf(
    qb: &mut QueryBuilder<'_>,
    uid: &str,
    leaf_set: &str,
    ud_cond: &str,
    filter: &InternalItemsQuery,
) {
    qb.push(format!(
        r#"bi."Id" IN (SELECT a."ParentItemId" FROM "UserData" ud
            JOIN "BaseItems" l ON l."Id" = ud."ItemId" AND {leaf_set}
            JOIN "AncestorIds" a ON a."ItemId" = ud."ItemId"
            WHERE ud."UserId" = "#
    ))
    .push_bind(uid.to_owned())
    .push(format!(" AND {ud_cond}"));
    append_parental_restrictions(qb, filter, "l");
    qb.push(")");
}

/// Pushes the v12 `folderIsResumableFilter` minus its leading `IsFolder`
/// (`TranslateQuery.cs:569-575`): the row is a `Series` or a `Season` and
/// either a leaf descendant is in progress, or it has both a played and an
/// unplayed leaf descendant (partially watched). No percentage threshold;
/// `Played` does not exclude a leaf from the in-progress test.
///
/// Alternate versions keep their own progress, so they count towards the
/// in-progress check ([`COUNTABLE_LEAF`], `includeOwnedItems: true`); towards
/// the played/unplayed one ([`ACCESSIBLE_LEAF`]) only a version whose primary
/// is not in its library does.
fn push_folder_is_resumable(
    qb: &mut QueryBuilder<'_>,
    uid: &str,
    filter: &InternalItemsQuery,
    history: History,
) {
    qb.push("(");
    push_in_list(
        qb,
        r#"bi."Type""#,
        &stored_type_names(&RESUMABLE_FOLDER_KINDS),
    );
    qb.push(" AND (");
    push_folders_with_leaf(
        qb,
        uid,
        COUNTABLE_LEAF,
        r#"ud."PlaybackPositionTicks" > 0"#,
        filter,
    );
    qb.push(" OR (");
    // The played arm (v12.2 `TranslateQuery.cs:574-577`,
    // `BuildLeafIsPlayedFilter`): a leaf counts as played across its version
    // group, so a play recorded on a hidden alternate reaches the primary.
    // `CROSS JOIN` pins the drive from the materialized played-leaf list
    // through the leaf's primary key, then its closure; as an `IN` test the
    // planner walks every leaf in the library (`IsFolder=?`) instead.
    qb.push(r#"bi."Id" IN (SELECT a."ParentItemId" FROM "#);
    push_played_leaf_ids(qb, uid, history);
    qb.push(
        r#" pl CROSS JOIN "BaseItems" l ON l."Id" = pl."ItemId"
            CROSS JOIN "AncestorIds" a ON a."ItemId" = l."Id"
            WHERE "#,
    )
    .push(ACCESSIBLE_LEAF);
    append_parental_restrictions(qb, filter, "l");
    qb.push(")");
    // "Has an unplayed leaf descendant" is the one arm that cannot be driven
    // from the user's rows (the leaf has none), so it walks the folder's
    // descendants — evaluated only for the folders the played arm let through,
    // and stopping at the first unplayed leaf. `CROSS JOIN` pins the walk to
    // `IX_AncestorIds_ParentItemId` → the leaf's primary key: left to itself
    // the planner starts from every leaf in the library
    // (`IX_BaseItems_IsFolder_…`, `IsFolder=?`) and probes the closure per
    // leaf per folder — 1.3 s for the unfiltered Resume count on the bench
    // library, 2 ms pinned.
    qb.push(
        r#" AND EXISTS (SELECT 1 FROM "AncestorIds" a
                CROSS JOIN "BaseItems" l ON l."Id" = a."ItemId"
                WHERE a."ParentItemId" = bi."Id" AND "#,
    )
    .push(ACCESSIBLE_LEAF);
    append_parental_restrictions(qb, filter, "l");
    qb.push(" AND NOT ");
    push_leaf_is_played(qb, "l", uid, history);
    qb.push("))))");
}

/// Appends the v12 `IsResumable` predicate
/// (`BaseItemRepository.TranslateQuery.cs:552-603`).
///
/// A non-folder is resumable when it has an in-progress `UserData` row — per
/// version: a resume query surfaces the version that was actually played,
/// which may be an alternate, so each version is matched on its own progress
/// rather than coalesced onto the primary. A `Series` or `Season` is resumable
/// under [`push_folder_is_resumable`]. This is why v12 counts a partially
/// watched show's seasons and the show itself among the resumable items, where
/// 10.11.8 counted leaves only.
///
/// `want == true` additionally keeps, of several in-progress versions of one
/// item, only the most recently played (`:586-602`) — id as the tiebreaker;
/// `want == false` operates on primaries only (`:604-613`).
///
/// `+`: the same plan pin as [`push_is_played`] on the two `IsFolder`
/// disjuncts of each `want` arm, so a browse of three or more kinds keeps its
/// `(Type, TopParentId)` seek instead of a `MULTI-INDEX OR` over every row of
/// every library in scope. ([`build_query`] reads a `want == true` page with
/// a user from its candidates instead, so the pin on that arm serves the
/// statements built elsewhere from [`append_predicates`].) The `want == true`
/// dedupe term needs none: its other disjuncts on `bi` are not indexable, so
/// it can never become an index OR. (The one inside it, over the versions `s`,
/// is meant to be.)
fn push_resumable_predicate(
    qb: &mut QueryBuilder<'_>,
    uid: &str,
    want: bool,
    filter: &InternalItemsQuery,
    history: History,
) {
    if want {
        qb.push(r#" AND ((+bi."IsFolder" = 0 AND bi."Id" IN "#);
        push_in_progress_ids(qb, uid, history);
        qb.push(r#") OR (+bi."IsFolder" = 1 AND "#);
        push_folder_is_resumable(qb, uid, filter, history);
        qb.push("))");
        // "When several versions of the same item are in progress, keep only
        // the most recently played one, use id as tiebreaker. Only in-progress
        // siblings can eliminate a candidate: a version without progress has
        // a NULL max LastPlayedDate, which is never greater and never ties.
        // Restricting the sibling scan to the in-progress set keeps this
        // bounded by the user's Continue Watching count instead of forcing a
        // full BaseItems scan (COALESCE keys are non-indexable) per row. Items
        // in no version group at all have no sibling that could eliminate
        // them, so short-circuit the scan for those." (`:586-602`)
        //
        // The siblings are found by their primary and by their own key, two
        // seeks in place of upstream's `COALESCE(…) = COALESCE(…)`, which reads
        // every started item for each version: with 787 started versions the
        // statement takes 4 ms instead of 76 on SQLite.
        //
        // The short-circuit and the first of the two seeks read
        // `IX_BaseItems_PrimaryVersionId`, partial on `PrimaryVersionId IS NOT
        // NULL`, exactly as v12's (`BaseItemConfiguration.cs:64-68`).
        // `IS` is EF's `==` on two nullable dates (both NULL ties); `>` is
        // plain (NULL never greater). `s."Id" < bi."Id"` is `Guid.CompareTo`:
        // .NET compares the fields as unsigned in declaration order, which is
        // the text order of the uppercase hyphenated form stored here.
        qb.push(r#" AND (bi."IsFolder" = 1"#)
            .push(r#" OR (bi."PrimaryVersionId" IS NULL AND NOT EXISTS (SELECT 1 FROM "BaseItems" x WHERE x."PrimaryVersionId" = bi."Id"))"#)
            .push(r#" OR NOT EXISTS (SELECT 1 FROM "BaseItems" s WHERE s."Id" <> bi."Id" AND s."Id" IN "#);
        push_in_progress_ids(qb, uid, history);
        qb.push(r#" AND (s."PrimaryVersionId" = COALESCE(bi."PrimaryVersionId", bi."Id") OR (s."PrimaryVersionId" IS NULL AND s."Id" = COALESCE(bi."PrimaryVersionId", bi."Id")))"#);
        // `inProgress.Where(u => u.ItemId == <alias>.Id).Max(u => u.LastPlayedDate)`.
        let push_max_played = |qb: &mut QueryBuilder<'_>, alias: &str| {
            qb.push(format!(
                r#"(SELECT MAX(pu."LastPlayedDate") FROM "UserData" pu
                    WHERE pu."ItemId" = {alias}."Id" AND pu."UserId" = "#
            ))
            .push_bind(uid.to_owned())
            .push(r#" AND pu."PlaybackPositionTicks" > 0)"#);
        };
        qb.push(" AND (");
        push_max_played(qb, "s");
        qb.push(" > ");
        push_max_played(qb, "bi");
        qb.push(" OR (");
        push_max_played(qb, "s");
        qb.push(" IS ");
        push_max_played(qb, "bi");
        // Closes the tie arm, the date test, the sibling scan and the whole
        // dedupe term.
        qb.push(r#" AND s."Id" < bi."Id"))))"#);
    } else {
        // Not-resumable queries operate on primaries only: the id set is the
        // in-progress versions' primaries (`:606-608`), and v12 has already
        // dropped every alternate from the query (`:796-807`). Ferrofin's
        // grouped browse keeps alternates for its collapse (see
        // `append_predicates`), so the row's own primary is what is tested —
        // an in-progress alternate must not resurface as its group's last
        // representative.
        qb.push(r#" AND ((+bi."IsFolder" = 1 AND NOT "#);
        push_folder_is_resumable(qb, uid, filter, history);
        qb.push(
            r#") OR (+bi."IsFolder" = 0 AND COALESCE(bi."PrimaryVersionId", bi."Id") NOT IN (SELECT COALESCE(x."PrimaryVersionId", x."Id") FROM "UserData" ud JOIN "BaseItems" x ON x."Id" = ud."ItemId" WHERE ud."UserId" = "#,
        )
        .push_bind(uid.to_owned())
        .push(r#" AND ud."PlaybackPositionTicks" > 0)))"#);
    }
}

/// Appends `AND [NOT] EXISTS (SELECT 1 FROM UserData ud WHERE ud.ItemId = bi.Id
/// AND ud.UserId = <uid> AND <cond>)`.
pub(crate) fn push_user_data_exists(
    qb: &mut QueryBuilder<'_>,
    user_id: &str,
    cond: &str,
    want: bool,
) {
    // `bi."Id" [NOT] IN (<uncorrelated subquery over the user's rows>)`, NOT a
    // correlated `EXISTS`: the IN form lets SQLite materialize the tiny
    // per-user list once and drive the outer query through the BaseItems PK,
    // where the EXISTS could not drive the plan at all — every user-data
    // filter forced a full `SCAN bi` with per-row probes (3.9 ms/request on
    // the 9.8k-item bench DB regardless of result size), which is what
    // collapsed /UserItems/Resume to a 22 s p50 at its calibrated 464 req/s.
    // Measured there: 1.364 ms → 0.013 ms (105×); plan `SCAN bi` →
    // `SEARCH bi (Id=?)`. NOT IN is NULL-safe here because UserData.ItemId
    // is NOT NULL (primary-key component in the pinned Jellyfin schema).
    qb.push(if want {
        r#" AND bi."Id" IN "#
    } else {
        r#" AND bi."Id" NOT IN "#
    })
    .push(r#"(SELECT ud."ItemId" FROM "UserData" ud WHERE ud."UserId" = "#)
    .push_bind(user_id.to_owned())
    .push(format!(" AND {cond})"));
}

/// Appends the credited-person predicates: `person` (by name) and `person_ids`
/// (a person's filmography), so `/Items?PersonIds=<id>` returns everything
/// that person is credited on (port of C# `WhereContainsPerson` / the `people`
/// sub-query). A non-empty `person_types` restricts the matching credit to
/// those types in both arms
/// (`personTypes.Length == 0 || personTypes.Contains(…PersonType)`).
///
/// Each arm is a semi-join, as upstream's `Any` is, written uncorrelated:
/// `bi."Id" IN (<the person's credited items>)`. SQLite builds the list once
/// from `IX_Peoples_Name` and the map's `PeopleId` index, then seeks the items
/// by id ([`append_type_filters`] pins `Type` off its indexes for it). As a
/// correlated `EXISTS` the plan walked every item in scope and probed its
/// credits row by row; a movie recommendation's "directed by" statement on a
/// 3,000-movie library, measured alone, took about 9 ms against 0.6 ms
/// (gl-1945).
fn append_people_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    let push_person_types = |qb: &mut QueryBuilder<'_>| {
        if !filter.person_types.is_empty() {
            qb.push(" AND ");
            push_in_list(qb, r#"pp."PersonType""#, &filter.person_types);
        }
    };
    if let Some(name) = non_blank(filter.person.as_ref()) {
        qb.push(
            r#" AND bi."Id" IN (SELECT pm."ItemId" FROM "Peoples" pp
                JOIN "PeopleBaseItemMap" pm ON pm."PeopleId" = pp."Id"
                WHERE pp."Name" = "#,
        );
        qb.push_bind(name.to_owned());
        push_person_types(qb);
        qb.push(")");
    }
    if !filter.person_ids.is_empty() {
        // `PersonIds` carries browsable `Person` *item* ids (deterministic,
        // per-name), but the map's `PeopleId` is the per-(name,type) `Peoples`
        // row id — a different value. So match a credit either directly (the id
        // *is* a `PeopleId`, e.g. grains that coincide) OR by bridging the
        // requested item id → its `Person` name → the credited `Peoples.Name`.
        // Without the name bridge a person's filmography comes back empty.
        // `pp."Id"`, the same value as `pm."PeopleId"` through the join, keeps
        // both disjuncts on `Peoples` (a `MULTI-INDEX OR` over its id and name
        // indexes); split across the two tables, the `OR` scanned the map.
        let ids = to_guid_strings(&filter.person_ids);
        qb.push(
            r#" AND bi."Id" IN (SELECT pm."ItemId" FROM "Peoples" pp
                JOIN "PeopleBaseItemMap" pm ON pm."PeopleId" = pp."Id"
                WHERE ("#,
        );
        push_in_list(qb, r#"pp."Id""#, &ids);
        qb.push(r#" OR pp."Name" IN (SELECT "Name" FROM "BaseItems" WHERE "#);
        push_in_list(qb, r#""Id""#, &ids);
        qb.push("))");
        push_person_types(qb);
        qb.push(")");
    }
}

/// Appends the `ItemValues`-backed predicates: genres, genre ids, studios, studio
/// ids, artist ids, album-artist ids, contributing-artist ids, tags, and
/// exclude-tags.
///
/// Each is an `EXISTS`/`NOT EXISTS` over `ItemValuesMap ⨝ ItemValues` filtered by
/// the value `Type` discriminant (mirrors the C# `e.ItemValues!.Any(…)`).
fn append_item_value_predicates(
    qb: &mut QueryBuilder<'_>,
    filter: &InternalItemsQuery,
    tags: &[String],
    exclude_tags: &[String],
) {
    if !filter.genres.is_empty() {
        let cleans: Vec<String> = filter.genres.iter().map(|g| get_clean_value(g)).collect();
        push_item_value_exists(qb, &[ItemValueType::Genre], &cleans, true);
    }
    if !filter.genre_ids.is_empty() {
        push_referenced_item(qb, &[ItemValueType::Genre], &filter.genre_ids, false);
    }
    if !filter.studio_ids.is_empty() {
        push_referenced_item(qb, &[ItemValueType::Studios], &filter.studio_ids, false);
    }
    for (types, ids) in [
        (
            &[ItemValueType::Artist, ItemValueType::AlbumArtist][..],
            &filter.artist_ids,
        ),
        (&[ItemValueType::AlbumArtist], &filter.album_artist_ids),
        (&[ItemValueType::Artist], &filter.contributing_artist_ids),
    ] {
        if ids.is_empty() {
            continue;
        }
        if filter.drive_from_parent_subtree {
            // The same items as below, as a set the statement is driven by:
            // `IX_ItemValues_Type_CleanValue`, the value's items, then
            // `BaseItems` by id.
            qb.push(
                r#" AND bi."Id" IN (SELECT ivm."ItemId" FROM "ItemValuesMap" ivm JOIN "ItemValues" iv ON iv."ItemValueId" = ivm."ItemValueId" WHERE "#,
            );
            push_named_as(qb, types, ids);
        } else {
            push_referenced_item(qb, types, ids, false);
        }
    }
    // A contributing artist is credited on the item (`Artist`) but is not one
    // of its album artists (TranslateQuery.cs:627-640) — the artist page's
    // "Appears On" section.
    if !filter.contributing_artist_ids.is_empty() {
        push_referenced_item(
            qb,
            &[ItemValueType::AlbumArtist],
            &filter.contributing_artist_ids,
            true,
        );
    }
    if !filter.exclude_artist_ids.is_empty() {
        push_referenced_item(
            qb,
            &[ItemValueType::Artist, ItemValueType::AlbumArtist],
            &filter.exclude_artist_ids,
            true,
        );
    }
    if !filter.album_ids.is_empty() {
        qb.push(r#" AND bi."ParentId" IS NOT NULL AND "#);
        push_in_list(qb, r#"bi."ParentId""#, &to_guid_strings(&filter.album_ids));
    }
    if !tags.is_empty() {
        let cleans: Vec<String> = tags.iter().map(|t| get_clean_value(t)).collect();
        push_item_value_exists(qb, &[ItemValueType::Tags], &cleans, true);
    }
    if !exclude_tags.is_empty() {
        let cleans: Vec<String> = exclude_tags.iter().map(|t| get_clean_value(t)).collect();
        push_item_value_exists(qb, &[ItemValueType::Tags], &cleans, false);
    }
}

/// Appends an `EXISTS`/`NOT EXISTS` over the item's `ItemValues` of the given
/// discriminant types whose `CleanValue` is in `clean_values`.
fn push_item_value_exists(
    qb: &mut QueryBuilder<'_>,
    types: &[ItemValueType],
    clean_values: &[String],
    want: bool,
) {
    qb.push(if want {
        " AND EXISTS "
    } else {
        " AND NOT EXISTS "
    });
    qb.push(
        r#"(SELECT 1 FROM "ItemValuesMap" ivm JOIN "ItemValues" iv ON iv."ItemValueId" = ivm."ItemValueId" WHERE ivm."ItemId" = bi."Id" AND "#,
    );
    push_in_list(qb, r#"iv."Type""#, &item_value_type_ints(types));
    qb.push(" AND ");
    push_in_list(qb, r#"iv."CleanValue""#, clean_values);
    qb.push(")");
}

/// Appends a "referenced item" predicate: keep items whose `ItemValues` (of the
/// given types) reference the *clean names* of the items identified by `ids`.
///
/// Port of C# `WhereReferencedItem` — the by-id form resolves the referenced
/// items' `CleanName` via a sub-select rather than binding the names directly.
fn push_referenced_item(
    qb: &mut QueryBuilder<'_>,
    types: &[ItemValueType],
    ids: &[Uuid],
    exclude: bool,
) {
    qb.push(if exclude {
        " AND NOT EXISTS "
    } else {
        " AND EXISTS "
    });
    qb.push(
        r#"(SELECT 1 FROM "ItemValuesMap" ivm JOIN "ItemValues" iv ON iv."ItemValueId" = ivm."ItemValueId" WHERE ivm."ItemId" = bi."Id" AND "#,
    );
    push_named_as(qb, types, ids);
}

/// Appends that an item value `iv` of the given types is the clean name of one
/// of the items `ids`, and closes the sub-select that reads `iv`.
fn push_named_as(qb: &mut QueryBuilder<'_>, types: &[ItemValueType], ids: &[Uuid]) {
    push_in_list(qb, r#"iv."Type""#, &item_value_type_ints(types));
    qb.push(r#" AND iv."CleanValue" IN (SELECT ref."CleanName" FROM "BaseItems" ref WHERE "#);
    push_in_list(qb, r#"ref."Id""#, &to_guid_strings(ids));
    qb.push("))");
}

/// Appends the `IsDead*` by-name predicate: the by-name item's `Name` no longer
/// appears as any `ItemValues` value of the given types.
fn append_is_dead_item_value(qb: &mut QueryBuilder<'_>, types: &[ItemValueType]) {
    qb.push(r#" AND NOT EXISTS (SELECT 1 FROM "ItemValues" iv WHERE iv."Value" = bi."Name" AND "#);
    push_in_list(qb, r#"iv."Type""#, &item_value_type_ints(types));
    qb.push(")");
}

/// Appends provider-id presence predicates (`HasImdbId` / `HasTmdbId` /
/// `HasTvdbId`) as `EXISTS` over `BaseItemProviders`.
fn append_provider_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    for (flag, provider) in [
        (filter.has_imdb_id, "imdb"),
        (filter.has_tmdb_id, "tmdb"),
        (filter.has_tvdb_id, "tvdb"),
    ] {
        if let Some(has) = flag {
            qb.push(if has { " AND EXISTS " } else { " AND NOT EXISTS " })
                .push(
                    r#"(SELECT 1 FROM "BaseItemProviders" p WHERE p."ItemId" = bi."Id" AND lower(p."ProviderId") = "#,
                )
                .push_bind(provider.to_owned())
                .push(")");
        }
    }

    // Exact provider-id value match (`AnyProviderIdEquals`): the row qualifies if
    // it has a `BaseItemProviders` entry whose key AND value equal any requested
    // pair (case-insensitive), matching the C# `GetProviderId(..) == value` filter.
    if !filter.any_provider_id_equals.is_empty() {
        qb.push(
            r#" AND EXISTS (SELECT 1 FROM "BaseItemProviders" p WHERE p."ItemId" = bi."Id" AND ("#,
        );
        let mut first = true;
        for (key, value) in &filter.any_provider_id_equals {
            if !first {
                qb.push(" OR ");
            }
            first = false;
            qb.push(r#"(lower(p."ProviderId") = "#)
                .push_bind(key.to_lowercase())
                .push(r#" AND lower(p."ProviderValue") = "#)
                .push_bind(value.to_lowercase())
                .push(")");
        }
        qb.push("))");
    }

    // `ExcludeProviderIds`, `HasAnyProviderId` and `HasAnyProviderIds`
    // (`TranslateQuery.cs:1057-1070`, `JellyfinQueryHelperExtensions`).
    if let Some(ids) = &filter.exclude_provider_ids {
        push_provider_match(qb, ids.iter().map(|(k, v)| (k.as_str(), v.as_str())), true);
    }
    if let Some(ids) = &filter.has_any_provider_id {
        push_provider_match(qb, ids.iter().map(|(k, v)| (k.as_str(), v.as_str())), false);
    }
    if let Some(ids) = &filter.has_any_provider_ids {
        // `Flatten`: a provider with no values asks for any value of it.
        let pairs = ids.iter().flat_map(|(provider, values)| {
            let values: Vec<&str> = if values.is_empty() {
                vec![""]
            } else {
                values.iter().map(String::as_str).collect()
            };
            values
                .into_iter()
                .map(move |value| (provider.as_str(), value))
        });
        push_provider_match(qb, pairs, false);
    }
}

/// v12.2 `WhereProviderMatch` (`JellyfinQueryHelperExtensions.cs:212-247`):
/// one `EXISTS` over the item's provider rows, `NOT EXISTS` when `invert`. A
/// pair with an empty value asks for any value of the provider
/// (`ProviderId IN …`); the others match `ProviderId:ProviderValue` exactly,
/// as EF's ordinal comparison does. No pairs push nothing. The pairs are
/// sorted so a map's iteration order never changes the statement.
fn push_provider_match<'a>(
    qb: &mut QueryBuilder<'_>,
    pairs: impl Iterator<Item = (&'a str, &'a str)>,
    invert: bool,
) {
    let mut any_value: Vec<String> = Vec::new();
    let mut exact: Vec<String> = Vec::new();
    for (provider, value) in pairs {
        if value.is_empty() {
            any_value.push(provider.to_owned());
        } else {
            exact.push(format!("{provider}:{value}"));
        }
    }
    if any_value.is_empty() && exact.is_empty() {
        return;
    }
    any_value.sort_unstable();
    exact.sort_unstable();
    qb.push(if invert {
        " AND NOT EXISTS "
    } else {
        " AND EXISTS "
    })
    .push(r#"(SELECT 1 FROM "BaseItemProviders" p WHERE p."ItemId" = bi."Id" AND ("#);
    if !any_value.is_empty() {
        push_in_list(qb, r#"p."ProviderId""#, &any_value);
    }
    if !exact.is_empty() {
        if !any_value.is_empty() {
            qb.push(" OR ");
        }
        push_in_list(qb, r#"p."ProviderId" || ':' || p."ProviderValue""#, &exact);
    }
    qb.push("))");
}

/// The stored type names of the by-name kinds this query can return.
///
/// Port of `BaseItemRepository.GetItemByNameTypesInQuery` + `IsTypeInQuery`: a
/// kind counts when it is not excluded and either no include set was given or
/// it is in that set. The order is upstream's (Person, Genre, MusicGenre,
/// MusicArtist, Studio).
fn item_by_name_types_in_query(filter: &InternalItemsQuery) -> Vec<String> {
    let in_query = |kind: BaseItemKind| {
        !filter.exclude_item_types.contains(&kind)
            && (filter.include_item_types.is_empty() || filter.include_item_types.contains(&kind))
    };
    [
        BaseItemKind::Person,
        BaseItemKind::Genre,
        BaseItemKind::MusicGenre,
        BaseItemKind::MusicArtist,
        BaseItemKind::Studio,
    ]
    .into_iter()
    .filter(|kind| in_query(*kind))
    .filter_map(|kind| stored_type_name(kind).map(str::to_owned))
    .collect()
}

/// A by-name row remains visible only while related media sits in the scoped
/// user's libraries and satisfies their parental restrictions
/// (`ApplyItemByNameAccessFiltering`). Skipped when nothing is hidden from the
/// user, as upstream gates it on `UserHasContentRestrictions`.
fn append_by_name_access(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery, kinds: &[String]) {
    if !filter.user_has_content_restrictions {
        return;
    }
    for (kind, values) in [
        (BaseItemKind::Person, &[][..]),
        (BaseItemKind::Genre, &[ItemValueType::Genre][..]),
        (BaseItemKind::MusicGenre, &[ItemValueType::Genre][..]),
        (BaseItemKind::Studio, &[ItemValueType::Studios][..]),
        (
            BaseItemKind::MusicArtist,
            &[ItemValueType::Artist, ItemValueType::AlbumArtist][..],
        ),
    ] {
        let Some(name) = stored_type_name(kind) else {
            continue;
        };
        if !kinds.iter().any(|value| value == name) {
            continue;
        }
        qb.push(r#" AND (bi."Type" <> "#)
            .push_bind(name.to_owned())
            .push(" OR EXISTS (");
        if kind == BaseItemKind::Person {
            qb.push(
                r#"SELECT 1 FROM "Peoples" p
                CROSS JOIN "PeopleBaseItemMap" m ON m."PeopleId" = p."Id"
                CROSS JOIN "BaseItems" related ON related."Id" = m."ItemId"
                WHERE p."Name" = bi."Name""#,
            );
        } else {
            qb.push(
                r#"SELECT 1 FROM "ItemValues" v
                CROSS JOIN "ItemValuesMap" m ON m."ItemValueId" = v."ItemValueId"
                CROSS JOIN "BaseItems" related ON related."Id" = m."ItemId"
                WHERE v."CleanValue" = bi."CleanName" AND "#,
            );
            push_in_list(
                qb,
                r#"v."Type""#,
                &values
                    .iter()
                    .map(|value| i64::from(i32::from(*value)))
                    .collect::<Vec<_>>(),
            );
        }
        qb.push(" AND ");
        push_in_list(
            qb,
            r#"+related."TopParentId""#,
            &to_guid_strings(&filter.top_parent_ids),
        );
        // IncludeOwnedItems is true upstream: credits on alternate versions count.
        append_parental_restrictions(qb, filter, "related");
        // Each name is tested by itself, as SQLite does it. Without the `OFFSET` PostgreSQL may
        // read the items of every name first, which takes longer for few names and for many.
        // `push_value_exists` says why there is a `LIMIT` too.
        qb.push(" LIMIT -1 OFFSET 0))");
    }
}

/// The by-name kinds a top-parent scope lets through beside its libraries'
/// rows (see [`append_ancestor_predicates`]): the ones the caller asked for
/// by name or with `include_items_by_name`.
fn scoped_by_name_types(filter: &InternalItemsQuery) -> Vec<String> {
    item_by_name_types_in_query(filter)
        .into_iter()
        .filter(|name| {
            filter.include_items_by_name.unwrap_or(false)
                || filter
                    .include_item_types
                    .iter()
                    .any(|kind| stored_type_name(*kind) == Some(name.as_str()))
        })
        .collect()
}

/// Whether a search in `access`' scope leaves by-name rows out for want of
/// media the user can see ([`append_by_name_access`]).
pub(crate) fn restricts_by_name_rows(access: &InternalItemsQuery) -> bool {
    access.user_has_content_restrictions && !scoped_by_name_types(access).is_empty()
}

/// Appends the ancestor / top-parent predicates.
///
/// `AncestorIds` is an `EXISTS` over the `AncestorIds` closure table; top-parent
/// is a direct `TopParentId` in-list, widened for the by-name types when the
/// caller asked for them.
fn append_ancestor_predicates(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    if !filter.top_parent_ids.is_empty() {
        // C# `BaseItemRepository.TranslateQuery`
        // (v10.11.8 `Jellyfin.Server.Implementations/Item/BaseItemRepository.cs`):
        //   if (enableItemsByName && includedItemByNameTypes.Count > 0)
        //       e => includedItemByNameTypes.Contains(e.Type)
        //            || queryTopParentIds.Any(w => w == e.TopParentId)
        // A by-name row (Genre/MusicGenre/Studio/Person/MusicArtist) has NO
        // `TopParentId` — it belongs to no library — so without this exemption
        // any user-scoped query silently drops every genre, studio and person.
        // `/Search/Hints` is exactly such a query.
        let by_name = scoped_by_name_types(filter);
        if by_name.is_empty() {
            qb.push(r#" AND bi."TopParentId" IS NOT NULL AND "#);
            push_in_list(
                qb,
                r#"bi."TopParentId""#,
                &to_guid_strings(&filter.top_parent_ids),
            );
        } else {
            qb.push(" AND (");
            push_in_list(qb, r#"bi."Type""#, &by_name);
            qb.push(r#" OR (bi."TopParentId" IS NOT NULL AND "#);
            push_in_list(
                qb,
                r#"bi."TopParentId""#,
                &to_guid_strings(&filter.top_parent_ids),
            );
            qb.push("))");
            append_by_name_access(qb, filter, &by_name);
        }
    }
    if !filter.ancestor_ids.is_empty() {
        qb.push(if filter.drive_from_parent_subtree {
            r#" AND bi."Id" IN (SELECT a."ItemId" FROM "AncestorIds" a WHERE "#
        } else {
            r#" AND EXISTS (SELECT 1 FROM "AncestorIds" a WHERE a."ItemId" = bi."Id" AND "#
        });
        push_in_list(
            qb,
            r#"a."ParentItemId""#,
            &to_guid_strings(&filter.ancestor_ids),
        );
        qb.push(")");
    }
    // Keep folder-like items (box sets, playlists) whose manual linked
    // children descend from any of the requested ancestors — the Collections
    // tab's re-rooted query (C# TranslateQuery `LinkedChildAncestorIds` over
    // `context.LinkedChildren`; the manual links live in Ferrofin's
    // `LinkedChildren`).
    if !filter.linked_child_ancestor_ids.is_empty() {
        qb.push(
            r#" AND EXISTS (SELECT 1 FROM "LinkedChildren" lc
                JOIN "AncestorIds" la ON la."ItemId" = lc."ChildId"
                WHERE lc."ParentId" = bi."Id" AND "#,
        );
        push_in_list(
            qb,
            r#"la."ParentItemId""#,
            &to_guid_strings(&filter.linked_child_ancestor_ids),
        );
        qb.push(")");
    }
}

/// Pushes C# `OrderMapper.MapSearchRelevanceOrder` — the match-quality rank a
/// search puts ahead of every other sort key.
///
/// `0` an exact `CleanName`, `1` the term followed by a word break, `2` any
/// other prefix, `3` a match found anywhere else (including one that only hit
/// `OriginalTitle`). `substr(…) = ?` is the `StartsWith` translation: it needs
/// no `LIKE` escaping, so a term carrying `%`/`_` still ranks literally.
fn push_search_relevance(qb: &mut QueryBuilder<'_>, term: &str) {
    let clean = get_clean_value(term);
    let with_space = format!("{clean} ");
    let clean_len = i32::try_from(clean.chars().count()).unwrap_or(i32::MAX);
    let space_len = clean_len.saturating_add(1);

    qb.push(r#"CASE WHEN bi."CleanName" = "#)
        .push_bind(clean.clone())
        .push(r#" THEN 0 WHEN substr(bi."CleanName", 1, "#)
        .push_bind(space_len)
        .push(") = ")
        .push_bind(with_space)
        .push(r#" THEN 1 WHEN substr(bi."CleanName", 1, "#)
        .push_bind(clean_len)
        .push(") = ")
        .push_bind(clean)
        .push(" THEN 2 ELSE 3 END ASC");
}

/// SQLite's unary `+`, prefixed to an `ORDER BY` term to stop an index from
/// satisfying that ordering. The term stops being a bare column reference, so
/// the planner must sort — `WHERE`-clause index seeks are unaffected.
///
/// This exists because of `FerrofinIX_BaseItems_SortName_Name` (migration
/// `0018`). That index makes `ORDER BY SortName ASC, Name ASC` an ordered index
/// walk instead of "read every row, sort, take the page" — measured 8.4× on the
/// 100-item mixed browse. But an index walk also *fixes* the order of rows that
/// TIE on the sort key, and Jellyfin (which has no such index) leaves those in
/// whatever order its sort produced. Two orderings therefore have to keep the
/// sort:
///
/// - **descending** `SortName`: the index is walked backwards, so ties come out
///   reversed (126 of 9,679 positions on the bench library);
/// - **`ORDER BY SortName` with no `Name` tiebreaker** — the no-`sortBy`
///   default, and every key that falls back to the `SortName` column: `SortName`
///   alone is not a total order here (7,093 of 9,862 rows are people/studios/
///   genres with a NULL `SortName`), and the index reorders 7,189 positions.
///
/// `Name` (`CleanName`) is pinned for a different index: see [`pins_sort_plan`].
///
/// The ascending `(SortName, Name)` ordering is the one case proven identical:
/// all 9,679 rows come back in the same order with and without the index,
/// because SQLite's sorter and the index agree on rowid order within a tie.
const SORT_PLAN_PIN: &str = "+";

/// Whether the leading `ORDER BY` term must carry [`SORT_PLAN_PIN`].
///
/// True when the term is the bare `BaseItems."SortName"` column *and* the
/// ordering is not the proven-identical ascending `(SortName, Name)` shape.
/// A key that renders as anything else (`DateCreated`, a correlated user-data
/// sub-select, `ferrofin_random()`, …) can never be served by
/// `FerrofinIX_BaseItems_SortName_Name`, so it is left alone.
///
/// `Name` (`CleanName`) is pinned too, keeping the sort it had while it fell
/// back to `SortName`: unpinned, `IX_BaseItems_Type_CleanName` turns a typed
/// browse into an index walk that reads every row of that type, in every
/// library, to fill a page of one.
fn pins_sort_plan(by: ItemSortBy, order: SortOrder, filter: &InternalItemsQuery) -> bool {
    if by == ItemSortBy::SortName && order == SortOrder::Ascending {
        return false;
    }
    by == ItemSortBy::Name || orders_by_sort_name_column(by, filter)
}

/// Whether [`push_order_expression`] renders `by` as the bare
/// `bi."SortName"` column (rather than a correlated sub-select or another
/// column).
fn orders_by_sort_name_column(by: ItemSortBy, filter: &InternalItemsQuery) -> bool {
    // The `ItemValues`-correlated keys are sub-selects of their own, and so
    // are `SeriesDatePlayed` and `DatePlayed`, with or without a user.
    if matches!(
        by,
        ItemSortBy::Artist
            | ItemSortBy::AlbumArtist
            | ItemSortBy::Studio
            | ItemSortBy::SeriesDatePlayed
            | ItemSortBy::DatePlayed
    ) {
        return false;
    }
    // The other user-data keys become correlated sub-selects when a user is
    // present; without one they fall through to the column like everything else.
    if filter.user_id().is_some()
        && matches!(
            by,
            ItemSortBy::PlayCount
                | ItemSortBy::IsPlayed
                | ItemSortBy::IsUnplayed
                | ItemSortBy::IsFavoriteOrLiked
        )
    {
        return false;
    }
    order_column(by, filter.user_id().is_some()) == r#"bi."SortName""#
}

/// Appends the `ORDER BY` clause from `filter.order_by`, mapping each
/// [`ItemSortBy`] to its column (subset of C# `OrderMapper.MapOrderByField`),
/// with `SortName` as the default / tiebreaker when there is no search.
///
/// A non-blank `filter.search_term` takes the v12.2 `ApplyOrder` search
/// branch: the relevance rank leads, then the caller's keys exactly as without
/// a search (`ThenBy(e.Name)` after a leading `SortName` included), and no
/// final `SortName` tiebreaker — upstream guards it with `!hasSearch`, so with
/// no `sortBy` the relevance rank is the whole ordering. (10.11.8 evaluated
/// `[(SortName, Ascending), ..order_by]` here; upstream dropped that prepend,
/// which had made an explicit `sortBy` inert among equal-relevance hits.)
/// Ranking in SQL rather than after the fact is what makes the `LIMIT` keep
/// the *best* matches instead of the alphabetically first ones.
pub(crate) fn append_order_by(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    let ordered: Vec<&(ItemSortBy, SortOrder)> = filter
        .order_by
        .iter()
        .filter(|(by, _)| *by != ItemSortBy::Default)
        .collect();

    let search_term = filter
        .search_term
        .as_deref()
        .map(str::trim)
        .filter(|term| !term.is_empty());

    qb.push(" ORDER BY ");

    // A box set listing in its own `Default` order: the members' positions in
    // the container's linked children lead, whatever else is asked.
    if let Some(container) = filter.linked_order_of {
        qb.push(r#"(SELECT lc."SortOrder" FROM "LinkedChildren" lc WHERE lc."ParentId" = "#)
            .push_bind(guid_to_db(container))
            .push(r#" AND lc."ChildId" = bi."Id" LIMIT 1) ASC, "#);
    }

    // `UserRootFolder.GetEligibleChildrenForRecursiveChildren` (UserRootFolder.cs:96-102)
    // does `list.AddRange(LibraryManager.RootFolder.VirtualChildren)` — it
    // APPENDS the aggregate's plug-in folders after its own children rather
    // than merging them into a sort. Measured on 10.11.8, `/Items?parentId=
    // {userRoot}` answers `[Collections, Movies, Music, ParityCRUD, Recordings,
    // Shows, Playlists]` — Playlists LAST although its `SortName` ("playlists")
    // sorts before "shows (synth)". Expressed as a leading ordering term
    // because the concat is a SQL `OR` disjunct here, so without it the row
    // sorts inline.
    //
    // (`GET /Library/MediaFolders` is the opposite and already agrees:
    // LibraryController.cs:547-551 concatenates the same two sets and then
    // `.OrderBy(i => i.SortName)`, so there the playlists folder IS inline.)
    //
    // `virtual_child_parent_id` is set only for a browse of the user root or of
    // the aggregate itself, so no other statement gains this term.
    if let Some(aggregate) = filter.virtual_child_parent_id {
        qb.push(r#"(CASE WHEN bi."ParentId" = "#)
            .push_bind(guid_to_db(aggregate))
            .push(" THEN 1 ELSE 0 END), ");
    }

    if let Some(term) = search_term {
        push_search_relevance(qb, term);
        // The relevance rank leads, so no index can serve what follows and
        // nothing is pinned.
        if !ordered.is_empty() {
            qb.push(", ");
            push_caller_keys(qb, &ordered, filter, false);
        }
        return;
    }

    if ordered.is_empty() {
        // C# `ApplyOrder` returns `query.OrderBy(e => e.SortName)` here and adds
        // no tiebreaker, so rows that tie on `SortName` come back in whatever
        // order the engine's sort produced. `+` keeps that sort — see
        // [`SORT_PLAN_PIN`].
        qb.push(SORT_PLAN_PIN);
        qb.push(r#"bi."SortName""#);
        return;
    }

    // C# `ApplyOrder`: with no search, any `SeriesDatePlayed` key hands the
    // whole ordering to `ApplySeriesDatePlayedOrder`, which orders by the
    // series' played date in that key's direction, then `SortName` ascending,
    // and drops every other key (`QueryBuilding.cs:314-316, 415-419`).
    if let Some((_, order)) = ordered
        .iter()
        .find(|(by, _)| *by == ItemSortBy::SeriesDatePlayed)
    {
        push_series_date_played(qb, filter);
        qb.push(match order {
            SortOrder::Ascending => " ASC",
            SortOrder::Descending | SortOrder::Unrecognized(_) => " DESC",
        });
        qb.push(r#", bi."SortName" ASC"#);
        return;
    }

    // Only the leading term can be satisfied by an index, so it is the only one
    // that ever carries the plan pin.
    let pin_leading_term = pins_sort_plan(ordered[0].0, ordered[0].1, filter);
    push_caller_keys(qb, &ordered, filter, pin_leading_term);
    // C# "Add SortName as final tiebreaker" — only without a search, and only
    // when no key is already `SortName` or `Name`.
    if ordered
        .iter()
        .all(|(by, _)| !matches!(by, ItemSortBy::SortName | ItemSortBy::Name))
    {
        qb.push(r#", bi."SortName" ASC"#);
    }
}

/// Pushes the caller's (non-`Default`) sort keys — the body of C#
/// `ApplyOrder`'s `if (orderBy.Length > 0)` block, shared by the search and
/// the plain branch. `ordered` must not be empty, and the caller has already
/// pushed any separator the first key needs. `pin_leading_term` prefixes the
/// first key with [`SORT_PLAN_PIN`].
fn push_caller_keys(
    qb: &mut QueryBuilder<'_>,
    ordered: &[&(ItemSortBy, SortOrder)],
    filter: &InternalItemsQuery,
    pin_leading_term: bool,
) {
    for (index, (by, order)) in ordered.iter().enumerate() {
        if index > 0 {
            qb.push(", ");
        } else if pin_leading_term {
            qb.push(SORT_PLAN_PIN);
        }
        push_order_expression(qb, *by, filter);
        qb.push(match order {
            SortOrder::Ascending => " ASC",
            SortOrder::Descending | SortOrder::Unrecognized(_) => " DESC",
        });
        // C# `ApplyOrder`:
        //     if (firstOrdering.OrderBy is ItemSortBy.Default or ItemSortBy.SortName)
        //         orderedQuery = ascending ? ThenBy(e => e.Name)
        //                                  : ThenByDescending(e => e.Name);
        //     foreach (var item in orderBy.Skip(1)) { … }
        //
        // The tiebreaker sits INSIDE the first-ordering block, BEFORE the loop
        // over the remaining keys — so it is the SECOND term, not the last.
        // Appending it after every key silently reorders any multi-key sort:
        // `SortBy=SortName,ProductionYear` (jellyfin-web's default Movies view)
        // becomes `SortName, ProductionYear, Name` where upstream is
        // `SortName, Name, ProductionYear`. Because `Name` is near-unique,
        // upstream's third term is effectively inert and ours is not.
        //
        // It fires only for a leading `SortName` (`append_order_by` has
        // already dropped `Default`), never for a leading `Name` — which
        // upstream maps to `CleanName`, not `SortName`.
        if index == 0 && *by == ItemSortBy::SortName {
            qb.push(match order {
                SortOrder::Ascending => r#", bi."Name" ASC"#,
                SortOrder::Descending | SortOrder::Unrecognized(_) => r#", bi."Name" DESC"#,
            });
        }
    }
}

/// Pushes the `SeriesDatePlayed` key: the newest `LastPlayedDate` among the
/// played rows of the items whose `SeriesPresentationUniqueKey` is the row's
/// `PresentationUniqueKey` — the requesting user's rows, or everyone's when
/// there is no user. `NULL` for a series none of whose items was finished.
///
/// The shape is upstream's `ApplySeriesDatePlayedOrder` (v12.2
/// `QueryBuilding.cs:392-413`): the played rows are grouped by series key in
/// ONE pass and the result joined on the key, not a `MAX()` walked per series
/// row. Here the grouped set is a non-correlated `MATERIALIZED` CTE
/// (`series_plays`) that SQLite builds once per statement and searches per
/// row through an automatic index on the key (a plain sub-select ran as a
/// co-routine inside the correlated look-up); the `EXPLAIN QUERY PLAN` test in
/// `tests/item_repository.rs` holds that plan. The series key columns lead
/// with `Type` in every index, so a per-series lookup could not seek them.
fn push_series_date_played(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    qb.push(
        r#"(WITH series_plays AS MATERIALIZED (
            SELECT ep."SeriesPresentationUniqueKey" AS "SeriesKey",
                   MAX(ud."LastPlayedDate") AS "LastPlayed"
            FROM "UserData" ud
                CROSS JOIN "BaseItems" ep ON ep."Id" = ud."ItemId"
            WHERE ud."Played" = 1"#,
    );
    if let Some(user_id) = filter.user_id() {
        qb.push(r#" AND ud."UserId" = "#)
            .push_bind(guid_to_db(user_id));
    }
    qb.push(
        r#" AND ep."SeriesPresentationUniqueKey" IS NOT NULL
            GROUP BY ep."SeriesPresentationUniqueKey")
        SELECT series_plays."LastPlayed" FROM series_plays
        WHERE series_plays."SeriesKey" = bi."PresentationUniqueKey")"#,
    );
}

/// Pushes the ORDER BY expression for one [`ItemSortBy`] key. The user-data
/// keys (`DatePlayed`, `PlayCount`, favorite state) are correlated
/// sub-selects scoped to the query's user (upstream `OrderMapper`'s
/// `UserData`-backed cases; `DatePlayed` reads every user's rows when there is
/// none), and the played keys are [`push_is_played`]; everything else is a
/// plain column.
fn push_order_expression(qb: &mut QueryBuilder<'_>, by: ItemSortBy, filter: &InternalItemsQuery) {
    // `SeriesDatePlayed` keys on every user's plays when there is no user
    // (`OrderMapper.cs:84-87`), so it is not one of the keys below.
    if by == ItemSortBy::SeriesDatePlayed {
        push_series_date_played(qb, filter);
        return;
    }
    // v12 `OrderMapper.cs:32-48`: "An item's played date is the newest of its
    // own progress and that of its alternate versions, which track progress
    // under their own ids. Matching both in one predicate ORs them together,
    // which no index can serve: the user's whole UserData table gets scanned
    // per sorted row. Two indexed lookups combined by MAX cost a seek each
    // instead." With no user it reads every user's rows
    // (`query.User is null ? UserData : …`).
    //
    // The OR form measured 107 ms of a 109 ms Resume request here (60
    // candidate rows × the user's ~5.4k rows). Two arms: the item's own rows,
    // and its alternates' rows — `alt` first, on the partial
    // `IX_BaseItems_PrimaryVersionId`, then theirs by the alternate's id. Each
    // `UserData` seek takes the user and the item
    // (`IX_UserData_UserId_ItemId_LastPlayedDate`), or the item alone
    // (`IX_UserData_ItemId_UserId_LastPlayedDate`) with no user; the test
    // `date_played_seeks_each_arm_by_item` pins both. `CROSS JOIN` pins the
    // arm's order: left to itself the planner re-drives the arm from
    // `IX_UserData_UserId` and walks the user's rows per candidate again
    // (300 ms).
    if by == ItemSortBy::DatePlayed {
        let push_user = |qb: &mut QueryBuilder<'_>| {
            if let Some(user_id) = filter.user_id() {
                qb.push(r#" AND oud."UserId" = "#)
                    .push_bind(guid_to_db(user_id));
            }
        };
        qb.push(
            r#"(SELECT MAX(d."LastPlayedDate") FROM (
                        SELECT oud."LastPlayedDate" FROM "UserData" oud
                            WHERE oud."ItemId" = bi."Id""#,
        );
        push_user(qb);
        qb.push(
            r#" UNION ALL
                        SELECT oud."LastPlayedDate" FROM "BaseItems" alt
                            CROSS JOIN "UserData" oud
                                ON oud."ItemId" = alt."Id""#,
        );
        push_user(qb);
        qb.push(r#" WHERE alt."PrimaryVersionId" = bi."Id") AS d)"#);
        return;
    }
    // The other user-data keys need the requesting user: upstream reads
    // `query.User!.Id` for them and throws without one (a Jellyfin bug not
    // ported), so here they fall through to SortName.
    if let Some(user_id) = filter.user_id() {
        let uid = guid_to_db(user_id);
        match by {
            // "Folders carry no played flag of their own, so these two keys go
            // through the same predicate the isPlayed filter uses rather than
            // through the stored-column lookup in OrderMapper"
            // (`QueryBuilding.cs:327-336`, `AsOrderKey(BuildIsPlayedFilter(…))`
            // and its `.Not()`): ascending puts `false` first.
            ItemSortBy::IsPlayed | ItemSortBy::IsUnplayed => {
                qb.push("CASE WHEN ");
                push_is_played(qb, "bi", &uid, filter);
                qb.push(if by == ItemSortBy::IsPlayed {
                    " THEN 1 ELSE 0 END"
                } else {
                    " THEN 0 ELSE 1 END"
                });
                return;
            }
            // `e.UserData.Where(f => f.UserId == user).OrderBy(f => f.CustomDataKey)
            // .FirstOrDefault().<column>` (`OrderMapper.cs:57-61`): the item's
            // own first row — alternates do not take part.
            ItemSortBy::PlayCount | ItemSortBy::IsFavoriteOrLiked => {
                let column = if by == ItemSortBy::PlayCount {
                    r#""PlayCount""#
                } else {
                    r#""IsFavorite""#
                };
                // `Select((bool?)f.IsFavorite).FirstOrDefault() ?? false`: an
                // item the user has no row for is not a favorite, so it ties
                // with one whose row says so.
                let nullable_flag = by == ItemSortBy::IsFavoriteOrLiked;
                if nullable_flag {
                    qb.push("COALESCE(");
                }
                qb.push(format!(
                    r#"(SELECT oud.{column} FROM "UserData" oud
                        WHERE oud."ItemId" = bi."Id" AND oud."UserId" = "#
                ))
                .push_bind(uid)
                .push(r#" ORDER BY oud."CustomDataKey" LIMIT 1)"#);
                if nullable_flag {
                    qb.push(", 0)");
                }
                return;
            }
            _ => {}
        }
    }
    // `OrderMapper`'s `ItemValues`-correlated keys: the first value of the type
    // by its clean (ordinal) text — `Studio`, `Artist`, `AlbumArtist`.
    //
    // `CROSS JOIN` is the join-order pin: the row's own map rows
    // (`IX_ItemValuesMap_ItemId`), then each value by its primary key, and the
    // handful sorted per row. Left to choose, SQLite drove the sub-select from
    // `IX_ItemValues_Type_CleanValue (Type=?)`, which hands it the `ORDER BY`
    // for free, and probed the map for every value of the type, per row: a
    // recursive `/Items` page sorted by artist cost 1.1 s on the gl-637 corpus.
    if let Some(value_type) = match by {
        ItemSortBy::Artist => Some(0),
        ItemSortBy::AlbumArtist => Some(1),
        ItemSortBy::Studio => Some(3),
        _ => None,
    } {
        qb.push(format!(
            r#"(SELECT iv."CleanValue" FROM "ItemValuesMap" ivm
                CROSS JOIN "ItemValues" iv ON iv."ItemValueId" = ivm."ItemValueId"
                WHERE ivm."ItemId" = bi."Id" AND iv."Type" = {value_type}
                ORDER BY iv."CleanValue" LIMIT 1)"#
        ));
        return;
    }
    qb.push(order_column(by, filter.user_id().is_some()));
}

fn order_column(by: ItemSortBy, _has_user: bool) -> &'static str {
    match by {
        // Not SQLite's `RANDOM()`: that draws from one process-wide PRNG behind
        // a global mutex, taken once per scanned row, which is what capped
        // random-ordered endpoints (`/Items/Suggestions`) at ~450 req/s before
        // collapsing the whole server into kernel lock-wait. Same uniform
        // per-row draw, from thread-local state — see `ferrofin_db::sqlite_random`.
        ItemSortBy::Random => ferrofin_db::sqlite_random::RANDOM_SQL_EXPR,
        ItemSortBy::Runtime => r#"bi."RunTimeTicks""#,
        ItemSortBy::DateCreated => r#"bi."DateCreated""#,
        ItemSortBy::DateLastContentAdded => r#"bi."DateLastMediaAdded""#,
        // Falls back to a Jan-1 date synthesized from ProductionYear when
        // PremiereDate is null (OrderMapper: `PremiereDate ?? MinValue.AddYears
        // (ProductionYear - 1)`) — filename-year-only libraries still sort.
        ItemSortBy::PremiereDate => {
            r#"COALESCE(bi."PremiereDate",
                CASE WHEN bi."ProductionYear" IS NOT NULL
                     THEN printf('%04d-01-01 00:00:00', bi."ProductionYear") END)"#
        }
        ItemSortBy::StartDate => r#"bi."StartDate""#,
        ItemSortBy::Album => r#"bi."Album""#,
        ItemSortBy::CommunityRating => r#"bi."CommunityRating""#,
        ItemSortBy::CriticRating => r#"bi."CriticRating""#,
        ItemSortBy::ProductionYear => r#"bi."ProductionYear""#,
        ItemSortBy::VideoBitRate => r#"bi."TotalBitrate""#,
        ItemSortBy::ParentIndexNumber => r#"bi."ParentIndexNumber""#,
        ItemSortBy::IndexNumber => r#"bi."IndexNumber""#,
        ItemSortBy::IsFolder => r#"bi."IsFolder""#,
        ItemSortBy::OfficialRating => r#"bi."InheritedParentalRatingValue""#,
        ItemSortBy::SeriesSortName => r#"bi."SeriesName""#,
        // `(ItemSortBy.Name, _) => e => e.CleanName`: a track's or episode's
        // `SortName` leads with its numbers, so "Track name" must not use it.
        ItemSortBy::Name => r#"bi."CleanName""#,
        // Everything else falls back to SortName (the join-backed keys
        // `Artist`, `AlbumArtist` and `Studio` are expressions of their own).
        // That includes `AiredEpisodeOrder`: `OrderMapper` has no arm for it,
        // and `AiredEpisodeOrderComparer` only runs in upstream's in-memory
        // sorts (a folder's children, a season's episodes, Next Up).
        _ => r#"bi."SortName""#,
    }
}

/// Appends `LIMIT`/`OFFSET` from `start_index`/`limit` (C# `ApplyQueryPaging`).
///
/// The count is a literal, never a bind: which index serves a page depends
/// on it (a known count makes sorting what a filter leaves cheaper than an
/// ordered walk), and the planner reads no bound value (`ferrofin_db`'s
/// `sqlite_plans`, which has the numbers). The offset plans nothing and
/// stays bound.
fn append_paging(qb: &mut QueryBuilder<'_>, filter: &InternalItemsQuery) {
    if let Some(limit) = filter.limit {
        qb.push(" LIMIT ").push(limit);
        let offset = filter.start_index.unwrap_or(0);
        if offset > 0 {
            qb.push(" OFFSET ").push_bind(i64::from(offset));
        }
    } else if let Some(offset) = filter.start_index.filter(|o| *o > 0) {
        // SQLite requires LIMIT before OFFSET; -1 means "no limit".
        qb.push(" LIMIT -1 OFFSET ").push_bind(i64::from(offset));
    }
}

/// Pushes `<column> IN (?, ?, …)` binding each value, or `1 = 0` for an empty
/// list (an empty `IN ()` is a SQL syntax error and, like C# `Contains` over an
/// empty set, matches nothing). The binds are padded to a power of two
/// ([`ferrofin_db::padded_in_list`]), so a list's text is one of a few lengths.
/// A list that would take the statement past [`MAX_LIST_BINDS`] binds one JSON
/// array instead (`IN (SELECT value FROM json_each(?))`), still read by key:
/// texts, or whole numbers ([`JSON_NUMBERS_IN_LIST`]), which is all that callers
/// have.
///
/// Values are cloned into the builder, so the source slice need not outlive it;
/// the cloned owned values (`String`/`i64`) satisfy the `'q` bound.
pub(crate) fn push_in_list<'q, T>(qb: &mut QueryBuilder<'q>, column: &str, values: &[T])
where
    T: Bind<'q> + serde::Serialize + Clone,
{
    if values.is_empty() {
        qb.push("1 = 0");
        return;
    }
    let padded = ferrofin_db::padded_in_list(values);
    // A list with no room for a bind per value goes as one JSON array
    // (gl-2226).
    if bind_count(qb) + padded.len() > MAX_LIST_BINDS
        && let Ok(json) = serde_json::to_string(values)
    {
        let list = if json.starts_with("[\"") {
            JSON_IN_LIST
        } else {
            JSON_NUMBERS_IN_LIST
        };
        qb.push(column).push(list).push_bind(json).push("))");
        return;
    }
    qb.push(column).push(" IN (");
    let mut sep = qb.separated(", ");
    for v in padded {
        sep.push_bind(v.clone());
    }
    qb.push(")");
}

/// The `i64` discriminants for a set of [`ItemValueType`]s, for `Type IN (…)`.
fn item_value_type_ints(types: &[ItemValueType]) -> Vec<i64> {
    types.iter().map(|t| i64::from(i32::from(*t))).collect()
}

/// Converts item ids to the canonical stored `Guid` `TEXT` form (UPPERCASE
/// hyphenated) for binds.
pub(crate) fn to_guid_strings(ids: &[Uuid]) -> Vec<String> {
    ids.iter().copied().map(guid_to_db).collect()
}

/// The stored `MediaType` name for a [`ferrofin_model::data::MediaType`]
/// (C# `mediaType.ToString()`).
pub(crate) fn media_type_name(media: ferrofin_model::data::MediaType) -> String {
    format!("{media:?}")
}

/// Returns the inner string when the option holds a non-blank value, else
/// [`None`] (mirrors the C# `!string.IsNullOrWhiteSpace` guards).
pub(crate) fn non_blank(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::{
        QueryShape, build_latest_movies_query, build_latest_music_albums_query,
        build_latest_tv_episodes_query, build_latest_tv_series_query, build_query,
    };
    use ferrofin_db::sql::{self, QueryBuilder};
    use ferrofin_model::data::{BaseItemKind, MediaType};
    use ferrofin_model::dto::SortOrder;
    use ferrofin_model::live_tv::ItemSortBy;
    use ferrofin_traits::options::InternalItemsQuery;

    /// `push_in_list` binds a list padded to a power of two, so its text is one
    /// of a few lengths whatever the count (gl-1243); an empty list matches
    /// nothing.
    #[rstest::rstest]
    #[case(0, "1 = 0")]
    #[case(1, "c IN (?)")]
    #[case(3, "c IN (?, ?, ?, ?)")]
    #[case(4, "c IN (?, ?, ?, ?)")]
    #[case(5, "c IN (?, ?, ?, ?, ?, ?, ?, ?)")]
    fn an_in_list_is_padded_to_a_power_of_two(#[case] count: i64, #[case] sql: &str) {
        let values: Vec<i64> = (0..count).collect();
        let mut qb = QueryBuilder::new("");
        super::push_in_list(&mut qb, "c", &values);
        assert_eq!(qb.sql(), sql);
    }

    /// `push_access_filter`'s text: no library term for an empty scope, a
    /// plain or `+` term by [`super::TopParentTerm`], and no version or owner
    /// term once owned items are included.
    #[test]
    fn the_access_filter_text_follows_its_scope_and_term() {
        use super::{TopParentTerm, push_access_filter};
        let text = |filter: &InternalItemsQuery, top_parents: &[uuid::Uuid], term| {
            let mut qb = QueryBuilder::new("");
            push_access_filter(&mut qb, filter, top_parents, term);
            qb.sql().to_owned()
        };
        let plain = InternalItemsQuery::default();
        let one = [uuid::Uuid::from_u128(1)];
        let versions = format!(
            "{} AND ({} OR bi.\"ExtraType\" IS NOT NULL)",
            super::ALTERNATE_VERSION_HIDDEN,
            super::NO_OWNER
        );
        assert_eq!(text(&plain, &[], TopParentTerm::Seek), versions);
        assert_eq!(
            text(&plain, &one, TopParentTerm::Seek),
            format!(" AND bi.\"TopParentId\" IN (?){versions}")
        );
        assert_eq!(
            text(&plain, &one, TopParentTerm::Residual),
            format!(" AND +bi.\"TopParentId\" IN (?){versions}")
        );
        let owned = InternalItemsQuery {
            include_owned_items: true,
            ..InternalItemsQuery::default()
        };
        assert_eq!(text(&owned, &[], TopParentTerm::Residual), "");
    }

    /// The closing sweep's dead genre and studio selections
    /// ([`crate::library_scan::dead_by_name_queries`]) seek the by-name rows
    /// by `Type` and each row's values by `IX_ItemValues_Type_Value`: never a
    /// scan, which on a large library's every validation would be the pass's
    /// whole cost.
    #[tokio::test]
    async fn the_dead_by_name_selections_seek_the_values_by_type_and_value() {
        let db = crate::test_support::test_db().await;
        for filter in crate::library_scan::dead_by_name_queries() {
            let builder = build_query(&filter, QueryShape::IdsOnly);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            assert!(
                plan.iter().any(|d| d.starts_with("SEARCH iv")
                    && d.contains("IX_ItemValues_Type_Value")
                    && d.contains("(Type=? AND Value=?)")),
                "{plan:?}"
            );
            assert!(!plan.iter().any(|d| d.starts_with("SCAN")), "{plan:?}");
        }
    }

    /// An `IsLocked=true` filter reads the locked rows through the partial
    /// `FerrofinIX_BaseItems_IsLocked`, never a walk of every item. Its
    /// statement writes the constant the index's `WHERE` names; bound, the
    /// planner could not tell that the index holds the rows.
    #[tokio::test]
    async fn a_locked_filter_seeks_the_partial_index() {
        let db = crate::test_support::test_db().await;
        let filter = InternalItemsQuery {
            is_locked: Some(true),
            limit: Some(50),
            ..InternalItemsQuery::default()
        };
        let builder = build_query(&filter, QueryShape::FullRows);
        let (sql, args) = builder.build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter().any(|d| d
                .starts_with("SEARCH bi USING INDEX FerrofinIX_BaseItems_IsLocked (IsLocked=?)")),
            "{plan:?}"
        );
    }

    /// A page writes its count into the statement and binds its offset
    /// (`append_paging`): the planner needs the one and never reads the other.
    #[test]
    fn a_page_writes_its_count_and_binds_its_offset() {
        let sql = build_query(
            &InternalItemsQuery {
                limit: Some(50),
                start_index: Some(100),
                ..InternalItemsQuery::default()
            },
            QueryShape::FullRows,
        )
        .sql()
        .to_owned();
        assert!(
            sql.ends_with(&format!(" LIMIT 50 OFFSET ?{}", super::KEYS_PAGE)),
            "{sql}"
        );
    }

    /// A page without a positive limit stays the full-row statement
    /// ([`super::KEYS_PAGE`]).
    #[test]
    fn a_page_without_a_positive_limit_reads_full_rows() {
        for (limit, start_index) in [
            (None, None),
            (None, Some(10)),
            (Some(0), None),
            (Some(-1), Some(10)),
        ] {
            let sql = build_query(
                &InternalItemsQuery {
                    limit,
                    start_index,
                    ..InternalItemsQuery::default()
                },
                QueryShape::FullRows,
            )
            .sql()
            .to_owned();
            assert!(sql.starts_with("SELECT bi.* FROM \"BaseItems\""), "{sql}");
            assert!(!sql.contains(super::KEYS_PAGE), "{sql}");
        }
    }

    /// An ungrouped page sorts its rows' keys and then reads the page's rows
    /// ([`super::KEYS_PAGE`], gl-2152), and the subquery that sorts them is
    /// planned step for step as the full-row page was: the same driving index,
    /// the same sort. That is what keeps rows that tie on every key in today's
    /// order. Today's page is the ids statement with the full-row projection,
    /// which the change leaves alone. The matrix: kinds, scopes (all
    /// libraries, one, the two a library view binds, a folder), orders and
    /// filters (broad and selective; ids, a box set's or playlist's members in
    /// stored or linked order, a virtual child's parent), with a user and
    /// without.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // the matrix of page shapes
    async fn a_keys_page_keeps_the_page_loop() {
        let db = crate::test_support::test_db().await;
        let user = std::sync::Arc::new(
            crate::test_support::seed_user_with_defaults(&db, uuid::Uuid::from_u128(0x2152)).await,
        );
        let plan = async |sql: String, args| -> Vec<String> {
            QueryBuilder::with_arguments(format!("EXPLAIN QUERY PLAN {sql}"), args)
                .build()
                .fetch_all(db.pool())
                .await
                .unwrap_or_else(|e| panic!("{e}: {sql}"))
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect()
        };
        let (asc, desc) = (SortOrder::Ascending, SortOrder::Descending);
        let orders: Vec<Vec<(ItemSortBy, SortOrder)>> = vec![
            vec![],
            vec![(ItemSortBy::SortName, asc)],
            vec![(ItemSortBy::SortName, desc)],
            vec![(ItemSortBy::Name, asc)],
            vec![(ItemSortBy::Album, asc), (ItemSortBy::SortName, asc)],
            vec![
                (ItemSortBy::Artist, asc),
                (ItemSortBy::Album, asc),
                (ItemSortBy::SortName, asc),
            ],
            vec![(ItemSortBy::AlbumArtist, asc), (ItemSortBy::SortName, asc)],
            vec![(ItemSortBy::DateCreated, desc)],
            vec![
                (ItemSortBy::PremiereDate, desc),
                (ItemSortBy::SortName, asc),
            ],
            vec![
                (ItemSortBy::SortName, asc),
                (ItemSortBy::ProductionYear, asc),
            ],
            vec![(ItemSortBy::IsFolder, asc), (ItemSortBy::SortName, asc)],
            vec![(ItemSortBy::StartDate, asc)],
            vec![(ItemSortBy::CommunityRating, desc)],
            vec![(ItemSortBy::Runtime, asc)],
            vec![(ItemSortBy::PlayCount, desc)],
            vec![(ItemSortBy::DatePlayed, desc)],
            vec![(ItemSortBy::IsFavoriteOrLiked, desc)],
            vec![(ItemSortBy::SeriesSortName, asc)],
            vec![(ItemSortBy::Random, asc)],
            vec![(ItemSortBy::IsPlayed, asc)],
            vec![(ItemSortBy::Studio, asc)],
            vec![(ItemSortBy::SeriesDatePlayed, desc)],
            vec![
                (ItemSortBy::ParentIndexNumber, asc),
                (ItemSortBy::IndexNumber, asc),
            ],
            vec![(ItemSortBy::OfficialRating, asc)],
            vec![(ItemSortBy::CriticRating, desc)],
            vec![(ItemSortBy::ProductionYear, desc)],
            vec![(ItemSortBy::DateLastContentAdded, desc)],
            vec![(ItemSortBy::VideoBitRate, desc)],
        ];
        let library = uuid::Uuid::from_u128(0x2153);
        let scopes: Vec<(Vec<uuid::Uuid>, uuid::Uuid)> = vec![
            (Vec::new(), uuid::Uuid::nil()),
            (vec![library], uuid::Uuid::nil()),
            (
                vec![library, uuid::Uuid::from_u128(0x2154)],
                uuid::Uuid::nil(),
            ),
            (Vec::new(), uuid::Uuid::from_u128(0x2155)),
        ];
        let kinds = [
            vec![BaseItemKind::Audio],
            vec![BaseItemKind::MusicAlbum],
            vec![BaseItemKind::Photo, BaseItemKind::Video],
            vec![BaseItemKind::Movie],
            vec![BaseItemKind::Episode],
            vec![BaseItemKind::Series, BaseItemKind::Season],
            Vec::new(),
        ];
        let filters: Vec<InternalItemsQuery> = vec![
            InternalItemsQuery::default(),
            InternalItemsQuery {
                genre_ids: vec![uuid::Uuid::from_u128(0x2156)],
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                name_starts_with: Some("b".to_owned()),
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                years: vec![2001, 2002],
                is_virtual_item: Some(false),
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                is_favorite: Some(true),
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                is_played: Some(false),
                is_folder: Some(false),
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                search_term: Some("crimson".to_owned()),
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                item_ids: vec![uuid::Uuid::from_u128(0x2157), uuid::Uuid::from_u128(0x2158)],
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                descendant_of_id: Some(uuid::Uuid::from_u128(0x2159)),
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                descendant_of_id: Some(uuid::Uuid::from_u128(0x2159)),
                linked_order_of: Some(uuid::Uuid::from_u128(0x2159)),
                ..InternalItemsQuery::default()
            },
            InternalItemsQuery {
                virtual_child_parent_id: Some(uuid::Uuid::from_u128(0x2159)),
                ..InternalItemsQuery::default()
            },
        ];
        let mut shapes = Vec::new();
        for kind in &kinds {
            for (top_parent_ids, parent_id) in &scopes {
                for order_by in &orders {
                    for (n, base) in filters.iter().enumerate() {
                        for with_user in [false, true] {
                            let shape = format!(
                                "{kind:?} in {top_parent_ids:?} under {parent_id} \
                                 by {order_by:?}, filter {n}, user {with_user}"
                            );
                            shapes.push((
                                shape,
                                InternalItemsQuery {
                                    user: with_user.then(|| user.clone()),
                                    recursive: parent_id.is_nil(),
                                    parent_id: *parent_id,
                                    top_parent_ids: top_parent_ids.clone(),
                                    include_item_types: kind.clone(),
                                    order_by: order_by.clone(),
                                    limit: Some(100),
                                    start_index: (n % 2 == 1).then_some(300),
                                    ..base.clone()
                                },
                            ));
                        }
                    }
                }
            }
        }
        let mut pages = 0;
        for (shape, filter) in shapes {
            let page = build_query(&filter, QueryShape::FullRows);
            let (text, args) = page.build().into_parts();
            let text = text.as_str().to_owned();
            let grouped = super::group_by_presentation_unique_key(&filter);
            assert_eq!(
                text.contains(super::KEYS_PAGE),
                !grouped,
                "an ungrouped page sorts keys: {shape}"
            );
            if grouped {
                continue;
            }
            pages += 1;
            let keys = plan(text, args).await;
            let today = build_query(&filter, QueryShape::IdsOnly);
            let (today, args) = today.build().into_parts();
            let today_text =
                today
                    .as_str()
                    .replacen(r#"SELECT bi."Id" FROM"#, "SELECT bi.* FROM", 1);
            let mut expected = vec!["CO-ROUTINE page_rowids".to_owned()];
            expected.extend(plan(today_text, args).await);
            expected.push("SCAN page_rowids".to_owned());
            expected.push("SEARCH bi USING INTEGER PRIMARY KEY (rowid=?)".to_owned());
            assert_eq!(keys, expected, "{shape}");
        }
        // 17,248 shapes less the grouped ones.
        assert_eq!(pages, 11_088);
        let columns: i64 =
            sql::query_scalar(r"SELECT COUNT(*) FROM pragma_table_info('BaseItems')")
                .fetch_one(db.pool())
                .await
                .expect("columns");
        assert_eq!(
            usize::try_from(columns).ok(),
            Some(super::BASE_ITEMS_COLUMNS),
            "the keys page selects as many columns as bi.*"
        );
    }

    /// The movies arm of the grouped Latest (`build_latest_movies_query`), as
    /// the user-view manager sends it for a movies library and for the unscoped
    /// home row, and its `without_series` form, the movies half of a mixed
    /// library's `unknown` arm (whose shows half is the TV arm's statements,
    /// pinned in `latest_tv_repository`): the libraries' rows come off an index
    /// seek by top parent, never a scan of every item, and each library's walk
    /// tests played one row at a time (`HidePlayedInLatest`).
    #[rstest::rstest]
    #[case::movies_arm(false)]
    #[case::unknown_arm_movies_half(true)]
    #[tokio::test]
    async fn latest_movies_rows_seek_the_libraries(#[case] without_series: bool) {
        use ferrofin_model::data::MediaType;
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x8690)).await;
        let filter = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            is_played: Some(false),
            is_folder: Some(false),
            is_virtual_item: Some(false),
            media_types: vec![MediaType::Video, MediaType::Audio],
            top_parent_ids: vec![uuid::Uuid::from_u128(0x8691), uuid::Uuid::from_u128(0x8692)],
            limit: Some(20),
            ..InternalItemsQuery::default()
        };
        let builder = super::build_latest_movies_query(&filter, without_series);
        let (sql, args) = builder.build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter()
                .any(|d| d.starts_with("SEARCH bi USING ") && d.contains("TopParentId=?")),
            "{plan:#?}"
        );
        assert!(!plan.iter().any(|d| d.starts_with("SCAN bi")), "{plan:#?}");
        // One library at a time, newest first off a date-ordered index, and
        // merged: the stream's first rows come without a sort of them all.
        assert_eq!(
            plan.iter()
                .filter(
                    |d| d.starts_with("SEARCH bi USING INDEX IX_BaseItems_TopParentId_")
                        && d.contains("_DateCreated (TopParentId=?")
                )
                .count(),
            2,
            "{plan:#?}"
        );
        assert!(plan.iter().any(|d| d == "MERGE (UNION ALL)"), "{plan:#?}");
        assert!(
            !plan.iter().any(|d| d == "USE TEMP B-TREE FOR ORDER BY"),
            "{plan:#?}"
        );
        assert_eq!(
            plan.iter().filter(|d| *d == "SEARCH ud USING COVERING INDEX IX_UserData_UserId_Played_ItemId (UserId=? AND Played=? AND ItemId=?)").count(),
            2,
            "played is tested per row in each walk: {plan:#?}"
        );
        assert!(!plan.iter().any(|d| d.starts_with("SCAN")), "{plan:#?}");
    }

    /// `ties_by_id` puts the id right after the caller's keys, before any key that keeps the
    /// ties as stored, so a listing's order does not depend on its limit.
    #[tokio::test]
    async fn ties_by_id_end_the_order_of_every_listing() {
        use ferrofin_model::{dto::SortOrder, live_tv::ItemSortBy};
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x7)).await;
        for (kind, user, by_parent) in [
            (BaseItemKind::Season, None, false),
            (BaseItemKind::Audio, None, true),
            (BaseItemKind::Movie, Some(user), false),
        ] {
            let mut filter = InternalItemsQuery {
                include_item_types: vec![kind],
                order_by: vec![(ItemSortBy::DateCreated, SortOrder::Descending)],
                drive_from_parent_subtree: by_parent,
                limit: Some(7),
                ties_by_id: true,
                ..InternalItemsQuery::default()
            };
            if by_parent {
                filter.recursive = true;
                filter.parent_id = uuid::Uuid::from_u128(0x5);
            }
            if let Some(user) = user {
                filter.set_user(std::sync::Arc::new(user));
            }
            let query = super::build_query(&filter, super::QueryShape::IdsOnly);
            let order = query.sql().rsplit(" ORDER BY ").next().unwrap().to_owned();
            assert_eq!(
                order,
                r#"bi."DateCreated" DESC, bi."SortName" ASC, bi."Id" ASC LIMIT 7"#
            );
        }
    }

    /// A search with jellyfin-web's `isMissing=false` probes its types and libraries through
    /// `IX_BaseItems_Type_TopParentId_StartDate`, as before `IsMissing` became an
    /// `IsVirtualItem` filter: on the `TopParentId`-led `IsVirtualItem` index the benchmark's
    /// search page took 12 ms against 8 (gl-976). `GET /Items` and `GET /Search/Hints` ask the
    /// search providers for candidates first, a statement pinned by
    /// `a_typed_search_provider_statement_seeks_type_and_library`; this is `TranslateQuery`'s
    /// predicate, which a `GET /Items` search runs when they find none.
    #[tokio::test]
    async fn a_search_probes_type_and_library_not_the_virtual_item_index() {
        let db = crate::test_support::test_db().await;
        let filter = InternalItemsQuery {
            search_term: Some("crimson".to_owned()),
            is_missing: Some(false),
            recursive: true,
            include_item_types: vec![
                BaseItemKind::Movie,
                BaseItemKind::Series,
                BaseItemKind::Episode,
            ],
            top_parent_ids: vec![uuid::Uuid::from_u128(0x8691), uuid::Uuid::from_u128(0x8692)],
            limit: Some(800),
            ..InternalItemsQuery::default()
        };
        let builder = super::build_query(&filter, super::QueryShape::FullRows);
        let (sql, args) = builder.build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter()
                .any(|d| d.contains("USING INDEX IX_BaseItems_Type_TopParentId_StartDate")),
            "{plan:#?}"
        );
        assert!(
            !plan
                .iter()
                .any(|d| d.contains("IX_BaseItems_TopParentId_Type_IsVirtualItem")),
            "{plan:#?}"
        );
        // Without a search term the equality is not pinned: no other query's plan moves.
        let browse = InternalItemsQuery {
            search_term: None,
            ..filter
        };
        let built = super::build_query(&browse, super::QueryShape::FullRows);
        let sql = built.sql();
        assert!(
            sql.contains(r#" AND bi."IsVirtualItem" = "#)
                && !sql.contains(r#"+bi."IsVirtualItem""#),
            "{sql}"
        );
    }

    /// The search `GET /Items` runs when the providers found nothing seeks the
    /// virtual rows, the only ones it can still find, instead of reading the
    /// libraries a second time (gl-2240). A search without grouping, as one for
    /// songs alone, is the statement it was: the seek would reorder the rows that
    /// tie.
    #[rstest::rstest]
    #[case::web_videos(
        InternalItemsQuery {
            media_types: vec![ferrofin_model::data::MediaType::Video],
            exclude_item_types: vec![BaseItemKind::Movie, BaseItemKind::Episode],
            ..InternalItemsQuery::default()
        },
        "(MediaType=? AND TopParentId=? AND IsVirtualItem=?)"
    )]
    #[case::web_items(
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie, BaseItemKind::Series, BaseItemKind::Audio],
            is_missing: Some(false),
            ..InternalItemsQuery::default()
        },
        "(TopParentId=? AND Type=? AND IsVirtualItem=?)"
    )]
    #[case::songs(
        InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Audio],
            ..InternalItemsQuery::default()
        },
        "IX_BaseItems_Type_TopParentId_StartDate (Type=? AND TopParentId=?)"
    )]
    #[tokio::test]
    async fn a_search_left_with_virtual_items_seeks_them(
        #[case] filter: InternalItemsQuery,
        #[case] seek: &str,
    ) {
        let id = uuid::Uuid::from_u128;
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user_with_defaults(&db, id(0x71D1)).await;
        let filter = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            search_term: Some("crimson".to_owned()),
            search_only_virtual: true,
            recursive: true,
            top_parent_ids: vec![id(0x8691), id(0x8692)],
            limit: Some(100),
            ..filter
        };
        let builder = build_query(&filter, QueryShape::FullRows);
        let (sql, args) = builder.build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter()
                .any(|d| d.starts_with("SEARCH bi USING INDEX") && d.ends_with(seek)),
            "{plan:#?}"
        );
    }

    /// The `+` that keeps PostgreSQL from its index for a term of two letters
    /// ([`super::trigram_pin`]) changes no plan of SQLite.
    #[tokio::test]
    async fn a_short_term_is_searched_by_the_plan_of_a_long_one() {
        let db = crate::test_support::test_db().await;
        let mut plans = Vec::new();
        for (term, pinned) in [("crimson", false), ("cr", true)] {
            let provider = ferrofin_traits::library::SearchProviderQuery {
                search_term: term.to_owned(),
                include_item_types: vec![BaseItemKind::Movie],
                ..Default::default()
            };
            let browse = InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Movie],
                top_parent_ids: vec![uuid::Uuid::from_u128(0x8691)],
                ..InternalItemsQuery::default()
            };
            let searched = InternalItemsQuery {
                search_term: Some(term.to_owned()),
                ..browse.clone()
            };
            let named = InternalItemsQuery {
                name_contains: Some(term.to_owned()),
                ..browse.clone()
            };
            let mut steps = Vec::new();
            for query in [
                super::build_search_provider_query(&provider, term, Some(&browse), 100),
                super::build_query(&searched, super::QueryShape::FullRows),
                super::build_query(&named, super::QueryShape::FullRows),
            ] {
                let sql = query.sql().to_owned();
                assert_eq!(sql.contains(r#"(+bi."CleanName" LIKE"#), pinned, "{sql}");
                let explain = format!("EXPLAIN QUERY PLAN {sql}");
                let (_, args) = query.build().into_parts();
                let rows = QueryBuilder::with_arguments(explain, args)
                    .build()
                    .fetch_all(db.pool())
                    .await
                    .expect("explain query plan");
                steps.push(
                    rows.iter()
                        .map(|row| row.get::<String, _>("detail"))
                        .collect::<Vec<_>>(),
                );
            }
            plans.push(steps);
        }
        assert_eq!(plans[0], plans[1]);
    }

    /// The search provider's statement for `query` in `access`' scope, explained.
    async fn provider_plan(
        query: &ferrofin_traits::library::SearchProviderQuery,
        access: &InternalItemsQuery,
    ) -> Vec<String> {
        let db = crate::test_support::test_db().await;
        let builder = super::build_search_provider_query(
            query,
            "crimson",
            Some(access),
            super::DEFAULT_SEARCH_LIMIT,
        );
        let (sql, args) = builder.build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect()
    }

    /// The search provider's statement (`GET /Items`' candidates) for
    /// jellyfin-web's typed search in a user's libraries seeks each type and
    /// library through `IX_BaseItems_Type_TopParentId_StartDate`, whose rows
    /// (no library item has a `StartDate`) come in the order they are stored:
    /// 9,300 page fetches for the benchmark's search page, against 62,700 through
    /// `IX_BaseItems_Type_TopParentId_IsVirtualItem_…`, which hands them over by
    /// presentation key (gl-2240). A search for guide programmes, which are all
    /// virtual, keeps that index: it skips every one of them, where the other
    /// reads the whole guide. Neither is the `TopParentId`-led `IsVirtualItem`
    /// one, slower still (gl-976). `matched` is built once, and the check for a
    /// version whose primary also matched looks each primary up by id instead of
    /// rescanning `matched` (gl-2225).
    #[rstest::rstest]
    #[case::movies(vec![BaseItemKind::Movie], "StartDate (Type=? AND TopParentId=?)")]
    #[case::shows_and_movies(
        vec![BaseItemKind::Movie, BaseItemKind::Series, BaseItemKind::Episode],
        "StartDate (Type=? AND TopParentId=?)"
    )]
    #[case::programmes(
        vec![BaseItemKind::LiveTvProgram],
        "IsVirtualItem_PresentationUniqueKey_DateCreated (Type=? AND TopParentId=? AND IsVirtualItem=?)"
    )]
    #[tokio::test]
    async fn a_typed_search_provider_statement_seeks_type_and_library(
        #[case] kinds: Vec<BaseItemKind>,
        #[case] index: &str,
    ) {
        let access = InternalItemsQuery {
            include_item_types: kinds.clone(),
            top_parent_ids: vec![uuid::Uuid::from_u128(0x8691), uuid::Uuid::from_u128(0x8692)],
            ..InternalItemsQuery::default()
        };
        let query = ferrofin_traits::library::SearchProviderQuery {
            search_term: "crimson".to_owned(),
            include_item_types: kinds,
            ..Default::default()
        };
        let plan = provider_plan(&query, &access).await;
        let read = format!("SEARCH bi USING INDEX IX_BaseItems_Type_TopParentId_{index}");
        assert!(plan.contains(&read), "{plan:#?}");
        assert!(
            !plan
                .iter()
                .any(|d| d.contains("IX_BaseItems_TopParentId_Type_IsVirtualItem")),
            "{plan:#?}"
        );
        assert_eq!(
            plan.iter().filter(|d| *d == "MATERIALIZE matched").count(),
            1,
            "{plan:#?}"
        );
        assert!(
            plan.iter()
                .any(|d| d == "SEARCH p USING AUTOMATIC COVERING INDEX (Id=?)"),
            "{plan:#?}"
        );
        assert!(
            !plan
                .iter()
                .any(|d| d.starts_with("SCAN bi") || d.starts_with("SCAN p")),
            "{plan:#?}"
        );
    }

    /// The search provider's statement for a search that names no kind
    /// (`/Search/Hints`, which only excludes some) seeks the user's libraries,
    /// and beside them the by-name kinds, which belong to none; inside a library
    /// it seeks that library alone (gl-2250).
    #[rstest::rstest]
    #[case::everywhere(None, &["(TopParentId=?)", "(Type=?)"])]
    #[case::inside_a_library(Some(0x8691), &["(TopParentId=?)"])]
    #[tokio::test]
    async fn an_untyped_search_provider_statement_seeks_the_libraries(
        #[case] parent: Option<u128>,
        #[case] seeks: &[&str],
    ) {
        let id = uuid::Uuid::from_u128;
        let exclude_item_types = vec![
            BaseItemKind::Year,
            BaseItemKind::Folder,
            BaseItemKind::CollectionFolder,
        ];
        let access = InternalItemsQuery {
            exclude_item_types: exclude_item_types.clone(),
            include_items_by_name: Some(parent.is_none()),
            top_parent_ids: vec![id(0x8691), id(0x8692)],
            ..InternalItemsQuery::default()
        };
        let query = ferrofin_traits::library::SearchProviderQuery {
            search_term: "crimson".to_owned(),
            exclude_item_types,
            parent_id: parent.map(id),
            ..Default::default()
        };
        let plan = provider_plan(&query, &access).await;
        let mut found: Vec<&str> = plan
            .iter()
            .filter(|d| d.starts_with("SEARCH bi USING INDEX"))
            .filter_map(|d| d.find('(').map(|at| &d[at..]))
            .collect();
        found.sort_unstable();
        assert_eq!(found, seeks, "{plan:#?}");
        assert!(!plan.iter().any(|d| d.starts_with("SCAN bi")), "{plan:#?}");
    }

    /// jellyfin-web's video search names a media type and no kind
    /// (`mediaTypes=Video&excludeItemTypes=Movie,Episode,TvChannel`). Its statement
    /// seeks the kinds a video can be, less the excluded ones, where the media type
    /// alone walked every movie and episode to drop each on its kind (gl-2359).
    /// Everywhere, the library scope exempts the by-name kinds, so the plan reads the
    /// sought kinds' rows, which are few, and tests the scope on each; inside a
    /// library it seeks that library too. A media type no fixed kinds store keeps
    /// its own seek.
    #[rstest::rstest]
    #[case::videos(
        MediaType::Video,
        None,
        "IX_BaseItems_Type_TopParentId_StartDate (Type=?)"
    )]
    #[case::videos_inside_a_library(
        MediaType::Video,
        Some(0x8691),
        "IX_BaseItems_Type_TopParentId_StartDate (Type=? AND TopParentId=?)"
    )]
    #[case::unknown(
        MediaType::Unknown,
        None,
        "IX_BaseItems_MediaType_TopParentId_IsVirtualItem_PresentationUniqueKey (MediaType=?)"
    )]
    #[tokio::test]
    async fn a_media_type_search_provider_statement_seeks_the_kinds_that_store_it(
        #[case] media: MediaType,
        #[case] parent: Option<u128>,
        #[case] index: &str,
    ) {
        let id = uuid::Uuid::from_u128;
        let exclude_item_types = vec![
            BaseItemKind::Movie,
            BaseItemKind::Episode,
            BaseItemKind::TvChannel,
        ];
        let access = InternalItemsQuery {
            exclude_item_types: exclude_item_types.clone(),
            include_items_by_name: Some(parent.is_none()),
            top_parent_ids: vec![id(0x8691), id(0x8692)],
            ..InternalItemsQuery::default()
        };
        let query = ferrofin_traits::library::SearchProviderQuery {
            search_term: "crimson".to_owned(),
            exclude_item_types,
            media_types: vec![media],
            parent_id: parent.map(id),
            ..Default::default()
        };
        let plan = provider_plan(&query, &access).await;
        let reads: Vec<&String> = plan.iter().filter(|d| d.contains(" bi ")).collect();
        assert_eq!(
            reads,
            [&format!("SEARCH bi USING INDEX {index}")],
            "{plan:#?}"
        );
        assert_eq!(
            plan.iter().filter(|d| *d == "MATERIALIZE matched").count(),
            1,
            "{plan:#?}"
        );
        assert!(!plan.iter().any(|d| d.starts_with("SCAN p")), "{plan:#?}");
    }

    /// The stored names a media-type search seeks: each kind once however many of
    /// the media types it stores, less the excluded ones (a `TvChannel` by the name
    /// it shares with `LiveTvChannel`), and none at all when every kind is excluded.
    /// Included kinds, no media type, or one no fixed kinds store leave the search
    /// to its other terms.
    #[rstest::rstest]
    #[case::videos_and_audio(
        &[MediaType::Video, MediaType::Audio],
        &[],
        &[BaseItemKind::Movie, BaseItemKind::Episode, BaseItemKind::TvChannel],
        Some(&[
            BaseItemKind::Audio, BaseItemKind::AudioBook, BaseItemKind::MusicVideo,
            BaseItemKind::Playlist, BaseItemKind::Trailer, BaseItemKind::Video,
        ][..])
    )]
    #[case::photos(&[MediaType::Photo], &[], &[], Some(&[BaseItemKind::Photo, BaseItemKind::Playlist][..]))]
    #[case::books(&[MediaType::Book], &[], &[], Some(&[BaseItemKind::Book, BaseItemKind::Playlist][..]))]
    #[case::every_kind_excluded(
        &[MediaType::Photo],
        &[],
        &[BaseItemKind::Photo, BaseItemKind::Playlist],
        Some(&[][..])
    )]
    #[case::beside_unknown(&[MediaType::Video, MediaType::Unknown], &[], &[], None)]
    #[case::kinds_included(&[MediaType::Video], &[BaseItemKind::Movie], &[], None)]
    #[case::no_media_type(&[], &[], &[BaseItemKind::Movie], None)]
    fn a_media_type_search_seeks_each_storing_kind_once(
        #[case] media_types: &[MediaType],
        #[case] include_item_types: &[BaseItemKind],
        #[case] exclude_item_types: &[BaseItemKind],
        #[case] expected: Option<&[BaseItemKind]>,
    ) {
        let query = ferrofin_traits::library::SearchProviderQuery {
            media_types: media_types.to_vec(),
            include_item_types: include_item_types.to_vec(),
            exclude_item_types: exclude_item_types.to_vec(),
            ..Default::default()
        };
        let mut expected = expected.map(super::stored_type_names);
        if let Some(names) = &mut expected {
            names.sort_unstable();
        }
        assert_eq!(super::media_search_type_names(&query), expected);
    }

    mod postgres {
        use ferrofin_db::test_support::postgres::TestServer;

        use super::*;

        /// PostgreSQL finds a term through its index of the names, but reads the items
        /// for a term, or a sort name made of it, without three letters in a row. A search
        /// left with virtual rows reads those alone for such a term (gl-2240).
        #[tokio::test]
        async fn a_search_reads_the_index_of_the_names() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let database = server.migrated().await;
            database
                .execute(
                    r#"INSERT INTO "BaseItems" ("Id", "Type", "Name", "CleanName", "SortName", "TopParentId",
                           "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
                       SELECT gen_random_uuid()::text, 'MediaBrowser.Controller.Entities.Movies.Movie', md5(n::text),
                           md5(n::text), md5(n::text), '00000000-0000-0000-0000-000000008691', false, false, false,
                           true, false, false, n % 10 = 0
                       FROM generate_series(1, 5000) AS n;
                       ANALYZE "BaseItems""#,
                )
                .await;
            let db = database.open().await;
            db.build_search_index().await.expect("the index");
            let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x71D1)).await;
            let user = std::sync::Arc::new(user);
            for (term, by_index) in [
                ("crimson", true),
                ("élodie", true),
                ("a crimson b", true),
                ("cr", false),
                ("é", false),
                ("%_", false),
                ("the cr", false),
            ] {
                let provider = ferrofin_traits::library::SearchProviderQuery {
                    search_term: term.to_owned(),
                    include_item_types: vec![BaseItemKind::Movie],
                    ..Default::default()
                };
                let searched = InternalItemsQuery {
                    search_term: Some(term.to_owned()),
                    ..InternalItemsQuery::default()
                };
                let named = InternalItemsQuery {
                    name_contains: Some(term.to_owned()),
                    ..InternalItemsQuery::default()
                };
                let left_with_virtual = InternalItemsQuery {
                    user: Some(std::sync::Arc::clone(&user)),
                    include_item_types: vec![BaseItemKind::Movie],
                    top_parent_ids: vec![uuid::Uuid::from_u128(0x8691)],
                    search_only_virtual: true,
                    ..searched.clone()
                };
                for (statement, query) in [
                    (
                        "provider",
                        super::super::build_search_provider_query(&provider, term, None, 100),
                    ),
                    ("searchTerm", build_query(&searched, QueryShape::FullRows)),
                    ("nameContains", build_query(&named, QueryShape::FullRows)),
                    (
                        "left with virtual rows",
                        build_query(&left_with_virtual, QueryShape::FullRows),
                    ),
                ] {
                    // Only a provider's search has a sort name.
                    let by_index = by_index || (term == "the cr" && statement != "provider");
                    let plan = database.plan(query.sql()).await;
                    assert_eq!(
                        plan.contains(
                            "Bitmap Index Scan on \"FerrofinIX_BaseItems_Search_Trigram\""
                        ),
                        by_index,
                        "{statement} of {term:?}: {plan}"
                    );
                    if statement == "left with virtual rows" && !by_index {
                        let seek = r#"("IsVirtualItem" = true)"#;
                        let mut seeks = plan.lines().filter(|step| step.contains("Index Cond"));
                        assert!(seeks.any(|step| step.contains(seek)), "{term:?}: {plan}");
                    }
                }
            }
        }
    }

    /// The candidates of a search are read back by id, whatever its scope and
    /// filters: neither its library's top parents (gl-2252) nor the media type
    /// jellyfin-web's videos search names (gl-2240) may drive the read, which
    /// would walk the library for a page of rows. The media type may for a query
    /// without grouping, here one without a user: reading by id instead would
    /// reorder the rows that tie on its sort.
    #[rstest::rstest]
    #[tokio::test]
    async fn a_searchs_candidates_are_read_back_by_id(
        #[values(1, 24, 100)] candidates: u128,
        #[values(false, true)] inside_a_library: bool,
        #[values(&[], &[ferrofin_model::data::MediaType::Video])]
        media_types: &[ferrofin_model::data::MediaType],
    ) {
        let id = uuid::Uuid::from_u128;
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user_with_defaults(&db, id(0x71D1)).await;
        let filter = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            item_ids: (0..candidates).map(|n| id(0x9000 + n)).collect(),
            exclude_item_types: vec![BaseItemKind::Year, BaseItemKind::Folder],
            media_types: media_types.to_vec(),
            include_items_by_name: Some(!inside_a_library),
            top_parent_ids: if inside_a_library {
                vec![id(0x8691), id(0x8692)]
            } else {
                Vec::new()
            },
            recursive: true,
            ..InternalItemsQuery::default()
        };
        let builder = build_query(&filter, QueryShape::FullRows);
        let (sql, args) = builder.build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get("detail"))
            .collect();
        let mut reads = plan.iter().filter(|d| d.contains(" bi")).peekable();
        assert!(reads.peek().is_some(), "{plan:#?}");
        // By `(Id=?)` or `(TopParentId=? AND Id=?)`, never `(TopParentId=?)`.
        assert!(
            reads.all(|d| d.ends_with("(Id=?)") || d.ends_with(" AND Id=?)")),
            "{plan:#?}"
        );

        let ungrouped = InternalItemsQuery {
            user: None,
            ..filter
        };
        let sql = build_query(&ungrouped, QueryShape::FullRows)
            .build()
            .into_parts()
            .0;
        assert!(!sql.as_str().contains(r#"+bi."MediaType""#), "{sql:?}");
    }

    /// v12.4 `SqlSearchProvider` adds its `SortName` arm only when the term's sort
    /// shape is not blank (`IsNullOrWhiteSpace(sortNameShape)`); `TranslateQuery`'s
    /// predicate never has one (gl-2065).
    #[rstest::rstest]
    #[case::provider("spiderman", true, true)]
    #[case::translate_query("spiderman", false, false)]
    #[case::blank_shape("-", true, false)]
    #[case::blank_shape_after_trim(" ' ", true, false)]
    fn the_sort_name_arm_is_the_search_providers_alone(
        #[case] term: &str,
        #[case] provider_search: bool,
        #[case] arm: bool,
    ) {
        let mut qb = QueryBuilder::new("SELECT 1 FROM \"BaseItems\" bi WHERE 1");
        super::push_search_term(&mut qb, term, provider_search);
        let sql = qb.sql();
        assert_eq!(sql.contains(r#"bi."SortName" LIKE"#), arm, "{sql}");
    }

    /// The `ItemValues` sort keys (`OrderMapper`'s `Artist`, `AlbumArtist`,
    /// `Studio`) read each row's own values: the map by the row's item, then
    /// each value by its id. Left to choose, SQLite drove the per-row
    /// sub-select from `IX_ItemValues_Type_CleanValue (Type=?)` — the index
    /// that hands it the inner `ORDER BY` for free — and probed the map for
    /// every value of the type, per row: a recursive `/Items` page sorted by
    /// artist cost 1.1 s on the gl-637 corpus.
    #[rstest::rstest]
    #[case(ItemSortBy::Artist)]
    #[case(ItemSortBy::AlbumArtist)]
    #[case(ItemSortBy::Studio)]
    #[tokio::test]
    async fn item_value_sort_keys_read_each_rows_own_values(#[case] by: ItemSortBy) {
        let db = crate::test_support::test_db().await;
        let filter = InternalItemsQuery {
            order_by: vec![(by, SortOrder::Ascending)],
            limit: Some(20),
            ..InternalItemsQuery::default()
        };
        let builder = build_query(&filter, QueryShape::FullRows);
        let (sql, args) = builder.build().into_parts();
        let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        let at = |prefix: &str| {
            plan.iter()
                .position(|d| d.starts_with(prefix))
                .unwrap_or_else(|| panic!("no {prefix}: {plan:#?}"))
        };
        let (ivm, iv) = (at("SEARCH ivm "), at("SEARCH iv "));
        assert!(ivm < iv, "the map drives: {plan:#?}");
        assert!(plan[ivm].ends_with("(ItemId=?)"), "{plan:#?}");
        assert!(plan[iv].ends_with("(ItemValueId=?)"), "{plan:#?}");
    }

    /// `DatePlayed`'s two arms seek by item: the row's own `UserData`, and its
    /// alternates on `IX_BaseItems_PrimaryVersionId` before their rows. With a
    /// user both `UserData` seeks take the user and the item (today
    /// `IX_UserData_UserId_ItemId_LastPlayedDate`); with none (every user's
    /// rows, `OrderMapper.cs:32-48`) the item alone
    /// (`IX_UserData_ItemId_UserId_LastPlayedDate`), never a scan of
    /// `UserData`. Either way the key is a sub-select, so it takes no
    /// `SortName` pin.
    #[rstest::rstest]
    #[case::with_a_user(true)]
    #[case::without_a_user(false)]
    #[tokio::test]
    async fn date_played_seeks_each_arm_by_item(#[case] with_user: bool) {
        let db = crate::test_support::test_db().await;
        let user = if with_user {
            let id = uuid::Uuid::from_u128(0x5521);
            let user = crate::test_support::seed_user_with_defaults(&db, id).await;
            Some(std::sync::Arc::new(user))
        } else {
            None
        };
        let filter = InternalItemsQuery {
            user,
            order_by: vec![(ItemSortBy::DatePlayed, SortOrder::Descending)],
            limit: Some(20),
            ..InternalItemsQuery::default()
        };
        let builder = build_query(&filter, QueryShape::FullRows);
        let text = builder.sql().to_owned();
        let (_, args) = builder.build().into_parts();
        assert!(text.contains(" ORDER BY (SELECT MAX("), "{text}");
        let sql = format!("EXPLAIN QUERY PLAN {text}");
        let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
            .build()
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        // With a user either `(UserId, ItemId)`/`(ItemId, UserId)` covering
        // index serves the two-column seek; they tie without `sqlite_stat1`.
        let (index, key) = if with_user {
            (
                "SEARCH oud USING COVERING INDEX IX_UserData_",
                "(UserId=? AND ItemId=?)",
            )
        } else {
            (
                "SEARCH oud USING COVERING INDEX IX_UserData_ItemId_UserId_LastPlayedDate ",
                "(ItemId=?)",
            )
        };
        let seeks: Vec<usize> = plan
            .iter()
            .enumerate()
            .filter(|(_, d)| d.starts_with(index) && d.ends_with(key))
            .map(|(at, _)| at)
            .collect();
        assert_eq!(seeks.len(), 2, "{plan:#?}");
        let alt = plan
            .iter()
            .position(|d| d.starts_with("SEARCH alt USING INDEX IX_BaseItems_PrimaryVersionId"))
            .unwrap_or_else(|| panic!("no alternate seek: {plan:#?}"));
        assert!(alt < seeks[1], "the alternates drive: {plan:#?}");
        assert!(
            !plan
                .iter()
                .any(|d| d.starts_with("SCAN oud") || d.starts_with("SCAN alt")),
            "{plan:#?}"
        );
    }

    /// The candidate read behind the Playlists/Collections views
    /// (`UserViewManager.HasVisibleItem`, see
    /// [`crate::user_view_manager::visible_item_query`]), as the repository
    /// runs it once the user's top parents are resolved: a seek on a
    /// `(Type, TopParentId)` index and no scan. It is on `GET /UserViews`, the
    /// first call every client makes. The planner picks among the
    /// `IX_BaseItems_Type_TopParentId_*` family — the shared builder's
    /// alternate-version probe and `SortName` order keep any of them from
    /// covering — so the seek is what is pinned.
    #[tokio::test]
    async fn visible_item_candidates_seek_the_type_top_parent_index() {
        let db = crate::test_support::test_db().await;
        let user =
            crate::test_support::seed_user_with_defaults(&db, uuid::Uuid::from_u128(0x5501)).await;
        for kind in [BaseItemKind::Playlist, BaseItemKind::BoxSet] {
            let filter = crate::user_view_manager::visible_item_query(
                kind,
                &user,
                vec![uuid::Uuid::from_u128(0x5502), uuid::Uuid::from_u128(0x5503)],
            );
            let builder = build_query(&filter, QueryShape::IdsOnly);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            assert!(
                plan.iter().any(|d| d.starts_with("SEARCH bi USING")
                    && d.contains("IX_BaseItems_Type_TopParentId_")
                    && d.contains("(Type=? AND TopParentId=?)")),
                "{kind:?}: {plan:?}"
            );
            assert!(
                !plan.iter().any(|d| d.starts_with("SCAN")),
                "{kind:?}: {plan:?}"
            );
        }
    }

    /// A mixed listing excludes the playlists its user cannot see by id
    /// ([`crate::item_visibility::ItemVisibility::hidden_playlists`]). That is a
    /// residual check on rows the statement already reached: every step of the
    /// plan, page and count, stays the one the listing has without it, and only
    /// the listings holding such a playlist carry the predicate.
    #[rstest::rstest]
    #[case::page(QueryShape::FullRows)]
    #[case::counted(QueryShape::CountedRows)]
    #[case::count(QueryShape::GroupedCount)]
    #[tokio::test]
    async fn excluding_hidden_playlists_keeps_the_listing_plan(#[case] shape: QueryShape) {
        let db = crate::test_support::test_db().await;
        let user =
            crate::test_support::seed_user_with_defaults(&db, uuid::Uuid::from_u128(0x5511)).await;
        let plan = async |exclude_item_ids: Vec<uuid::Uuid>| {
            let filter = InternalItemsQuery {
                user: Some(std::sync::Arc::new(user.clone())),
                recursive: true,
                top_parent_ids: vec![uuid::Uuid::from_u128(0x5512), uuid::Uuid::from_u128(0x5513)],
                exclude_item_ids,
                order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
                limit: Some(50),
                ..InternalItemsQuery::default()
            };
            let builder = build_query(&filter, shape);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect::<Vec<String>>()
        };
        let plain = plan(Vec::new()).await;
        assert_eq!(
            plan((0x6000..0x6000 + 500).map(uuid::Uuid::from_u128).collect()).await,
            plain
        );
        assert!(
            plain.iter().any(|step| step.contains("TopParentId=?")),
            "the listing seeks its libraries: {plain:?}"
        );
    }

    /// The folder arm of `push_is_played`, as a Series / BoxSet browse
    /// filters and sorts on it: the page keeps the unfiltered browse's
    /// `(Type, TopParentId)` seek, and each of the three descendant arms seeks
    /// the folder's own `AncestorIds` / `LinkedChildren` rows and probes the
    /// leaf by primary key. Nothing is scanned but the page's own subquery.
    /// A leaf browse, and a three-kind browse, over two libraries keep the same
    /// seek: the `IsFolder` disjuncts must not turn the page into a
    /// `MULTI-INDEX OR` over every folder and every leaf (unpinned, three kinds
    /// do).
    #[tokio::test]
    async fn the_folder_played_roll_up_seeks_each_folders_own_rows() {
        let db = crate::test_support::test_db().await;
        let user =
            crate::test_support::seed_user_with_defaults(&db, uuid::Uuid::from_u128(0x5511)).await;
        let browse = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            recursive: true,
            include_item_types: vec![BaseItemKind::Series, BaseItemKind::BoxSet],
            top_parent_ids: vec![uuid::Uuid::from_u128(0x5512)],
            limit: Some(100),
            ..Default::default()
        };
        for filter in [
            InternalItemsQuery {
                is_played: Some(true),
                ..browse.clone()
            },
            InternalItemsQuery {
                is_played: Some(false),
                ..browse.clone()
            },
            InternalItemsQuery {
                order_by: vec![(ItemSortBy::IsUnplayed, SortOrder::Ascending)],
                ..browse.clone()
            },
            InternalItemsQuery {
                is_played: Some(true),
                include_item_types: vec![BaseItemKind::Movie],
                top_parent_ids: vec![uuid::Uuid::from_u128(0x5512), uuid::Uuid::from_u128(0x5513)],
                ..browse.clone()
            },
            InternalItemsQuery {
                is_played: Some(true),
                include_item_types: vec![
                    BaseItemKind::Movie,
                    BaseItemKind::Series,
                    BaseItemKind::BoxSet,
                ],
                top_parent_ids: vec![uuid::Uuid::from_u128(0x5512), uuid::Uuid::from_u128(0x5513)],
                ..browse.clone()
            },
        ] {
            let builder = build_query(&filter, QueryShape::FullRows);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            let count = |detail: &str| plan.iter().filter(|d| d.starts_with(detail)).count();
            assert!(
                plan.iter().any(|d| d
                    .starts_with("SEARCH bi USING INDEX IX_BaseItems_Type_TopParentId_")
                    && d.contains("(Type=? AND TopParentId=?)")),
                "{plan:?}"
            );
            assert_eq!(
                count("SEARCH a USING INDEX IX_AncestorIds_ParentItemId (ParentItemId=?)"),
                2,
                "the closure and the linked folder's closure: {plan:?}"
            );
            assert_eq!(
                count("SEARCH lc USING INDEX IX_LinkedChildren_ParentId_ChildType (ParentId=?)"),
                2,
                "the members and the linked folders: {plan:?}"
            );
            assert_eq!(
                count("SEARCH l USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
                3,
                "{plan:?}"
            );
            assert!(
                plan.iter().all(|d| !d.contains("MULTI-INDEX OR")
                    && (!d.starts_with("SCAN") || d.starts_with("SCAN (subquery-"))),
                "{plan:?}"
            );
        }
    }

    /// `push_resumable_predicate`'s `IsFolder` disjuncts, both arms, on a
    /// three-kind browse over two libraries: the page keeps its
    /// `(Type, TopParentId)` seek, and so does a resume statement built from
    /// `append_predicates` outside `build_query` (which reads a resume page
    /// from its user's candidates by primary key instead,
    /// `push_resume_candidates`); nothing is scanned but the page's own
    /// subquery, the played-leaf list and the candidates. Unpinned, three
    /// kinds turn the disjuncts into a `MULTI-INDEX OR` over
    /// `IX_BaseItems_TopParentId_IsFolder_…`, whose two halves are every row
    /// of every library in scope.
    ///
    /// Changed for gl-2337, which adds two things to a resume statement: it scans
    /// its lists of the user's history (`push_history_lists`), and it finds the
    /// other started versions `s` of a leaf by a `MULTI-INDEX OR` of two seeks,
    /// where it read every started item.
    #[tokio::test]
    async fn the_resumable_filter_keeps_the_type_seek_over_three_kinds() {
        let db = crate::test_support::test_db().await;
        let user =
            crate::test_support::seed_user_with_defaults(&db, uuid::Uuid::from_u128(0x5521)).await;
        let browse = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            recursive: true,
            include_item_types: vec![
                BaseItemKind::Movie,
                BaseItemKind::Series,
                BaseItemKind::BoxSet,
            ],
            top_parent_ids: vec![uuid::Uuid::from_u128(0x5522), uuid::Uuid::from_u128(0x5523)],
            limit: Some(100),
            ..Default::default()
        };
        for (want, elsewhere) in [(false, false), (true, false), (true, true)] {
            let filter = InternalItemsQuery {
                is_resumable: Some(want),
                ..browse.clone()
            };
            let builder = if elsewhere {
                let mut qb =
                    QueryBuilder::new(r#"SELECT bi.* FROM "BaseItems" AS bi WHERE bi."Id" <> "#);
                qb.push_bind(super::PLACEHOLDER_ID);
                super::append_predicates(&mut qb, &filter);
                qb
            } else {
                build_query(&filter, QueryShape::FullRows)
            };
            let candidates = want && !elsewhere;
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            assert!(
                plan.iter().any(|d| if candidates {
                    d == "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"
                } else {
                    d.starts_with("SEARCH bi USING INDEX IX_BaseItems_Type_TopParentId_")
                        && d.contains("(Type=? AND TopParentId=?)")
                }),
                "IsResumable={want}, elsewhere={elsewhere}: {plan:#?}"
            );
            let version_seeks = [
                "MULTI-INDEX OR",
                "INDEX 1",
                "SEARCH s USING INDEX IX_BaseItems_PrimaryVersionId (PrimaryVersionId=?)",
                "INDEX 2",
                "SEARCH s USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)",
            ];
            let seeks = plan.windows(version_seeks.len());
            let seeks = seeks.filter(|w| *w == version_seeks).count();
            let or_plans = plan.iter().filter(|d| d.contains("MULTI-INDEX OR"));
            assert_eq!(
                or_plans.count(),
                seeks,
                "IsResumable={want}, elsewhere={elsewhere}: {plan:#?}"
            );
            assert_eq!(
                seeks > 0,
                want,
                "IsResumable={want}, elsewhere={elsewhere}: {plan:#?}"
            );
            let lists = [
                "SCAN resumed",
                "SCAN listed",
                "SCAN played_groups",
                "SCAN progress",
                "SCAN has_folder",
                "SCAN k VIRTUAL TABLE INDEX 1:",
            ];
            assert!(
                plan.iter()
                    .all(|d| !d.contains("IX_BaseItems_TopParentId_IsFolder_")
                        && (!d.starts_with("SCAN")
                            || d.starts_with("SCAN (subquery-")
                            || d == "SCAN pl"
                            || (candidates && lists.contains(&d.as_str())))),
                "IsResumable={want}, elsewhere={elsewhere}: {plan:#?}"
            );
        }
    }

    /// The `IsFolder` disjuncts of `append_resolution_predicate` (`IsHD` /
    /// `Is4K`) and `push_item_version_or_folder_matching` (`HasSubtitles`,
    /// `SubtitleLanguages`, `AudioLanguages`) on a three-kind browse over two
    /// libraries: every access of the page's own `bi` row is its
    /// `(Type, TopParentId)` seek or the hydration's primary key. Unpinned,
    /// three kinds turn the disjuncts into a `MULTI-INDEX OR` over
    /// `IX_BaseItems_TopParentId_IsFolder_…`, whose two halves are every row of
    /// every library in scope. The roll-ups' own `AncestorIds` /
    /// `LinkedChildren` index ORs are theirs to keep.
    #[tokio::test]
    async fn the_media_filters_keep_the_type_seek_over_three_kinds() {
        type Shape = (&'static str, fn(&mut InternalItemsQuery));
        let db = crate::test_support::test_db().await;
        let user =
            crate::test_support::seed_user_with_defaults(&db, uuid::Uuid::from_u128(0x5531)).await;
        let browse = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            recursive: true,
            include_item_types: vec![
                BaseItemKind::Movie,
                BaseItemKind::Series,
                BaseItemKind::BoxSet,
            ],
            top_parent_ids: vec![uuid::Uuid::from_u128(0x5532), uuid::Uuid::from_u128(0x5533)],
            limit: Some(100),
            ..Default::default()
        };
        let shapes: [Shape; 9] = [
            ("IsHD=true", |f| f.is_hd = Some(true)),
            ("IsHD=false", |f| f.is_hd = Some(false)),
            ("Is4K=true", |f| f.is_4k = Some(true)),
            ("IsHD=true&Is4K=true", |f| {
                f.is_hd = Some(true);
                f.is_4k = Some(true);
            }),
            ("HasSubtitles=true", |f| f.has_subtitles = Some(true)),
            ("HasSubtitles=false", |f| f.has_subtitles = Some(false)),
            ("SubtitleLanguages=eng", |f| {
                f.subtitle_languages = vec!["eng".to_owned()];
            }),
            ("AudioLanguages=eng", |f| {
                f.audio_languages = vec!["eng".to_owned()];
            }),
            ("AudioLanguages=und", |f| {
                f.audio_languages = vec!["und".to_owned()];
            }),
        ];
        let mut lost = Vec::new();
        for (label, set) in shapes {
            let mut filter = browse.clone();
            set(&mut filter);
            let builder = build_query(&filter, QueryShape::FullRows);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            let type_seek = |d: &str| {
                d.starts_with("SEARCH bi USING INDEX IX_BaseItems_Type_TopParentId_")
                    && d.contains("(Type=? AND TopParentId=?)")
            };
            let bi: Vec<&String> = plan
                .iter()
                .filter(|d| d.starts_with("SEARCH bi ") || d.starts_with("SCAN bi"))
                .collect();
            if !bi.iter().any(|d| type_seek(d))
                || !bi.iter().all(|d| {
                    type_seek(d)
                        || *d == "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"
                })
                || plan
                    .iter()
                    .any(|d| d.contains("IX_BaseItems_TopParentId_IsFolder_"))
            {
                lost.push(format!("{label}: {plan:#?}"));
            }
        }
        assert!(
            lost.is_empty(),
            "lost the (Type, TopParentId) seek:\n{}",
            lost.join("\n")
        );
    }

    /// `GetLatestTvShowItems` step 1: the caller's predicates, grouped by
    /// `SeriesName`, newest maximum first, capped at `limit` — and not the
    /// caller's ORDER BY or start index.
    #[test]
    fn latest_tv_series_query_takes_the_newest_series() {
        let filter = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Episode],
            limit: Some(3),
            start_index: Some(5),
            order_by: vec![(ItemSortBy::DateCreated, SortOrder::Descending)],
            ..InternalItemsQuery::default()
        };
        let sql = build_latest_tv_series_query(&filter).sql().to_owned();
        assert!(sql.contains(r#"bi."Type" IN"#), "{sql}");
        assert!(
            sql.ends_with(
                r#" AND bi."SeriesName" IS NOT NULL GROUP BY bi."SeriesName" ORDER BY "MaxDate" DESC, bi."SeriesName" DESC LIMIT 3"#
            ),
            "{sql}"
        );
        let uncapped = build_latest_tv_series_query(&InternalItemsQuery::default())
            .sql()
            .to_owned();
        assert!(
            uncapped.ends_with(r#"ORDER BY "MaxDate" DESC, bi."SeriesName" DESC"#),
            "{uncapped}"
        );
    }

    /// Step 2: the named series' rows, bounded by the cutoff when there is
    /// one, newest first by `DateCreated`, then `Id`.
    #[test]
    fn latest_tv_episodes_query_reads_the_named_series_since_the_cutoff() {
        let names = ["A".to_owned(), "B".to_owned()];
        let cutoff = chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let sql =
            build_latest_tv_episodes_query(&InternalItemsQuery::default(), &names, Some(cutoff))
                .sql()
                .to_owned();
        assert!(
            sql.ends_with(
                r#" AND bi."SeriesName" IN (?, ?) AND bi."DateCreated" >= ? ORDER BY bi."DateCreated" DESC, bi."Id" DESC"#
            ),
            "{sql}"
        );
        let unbounded =
            build_latest_tv_episodes_query(&InternalItemsQuery::default(), &names, None)
                .sql()
                .to_owned();
        assert!(!unbounded.contains(r#""DateCreated" >= ?"#), "{unbounded}");
    }

    /// A walk per library binds the caller's predicates once each, so a long
    /// tag list over many libraries would pass SQLite's bind limit: the three
    /// "latest" statements are then their one-walk forms.
    #[test]
    fn latest_statements_past_the_bind_limit_are_not_split_by_library() {
        let split = InternalItemsQuery {
            limit: Some(16),
            top_parent_ids: (1..=super::NEWEST_FIRST_MAX_TOP_PARENTS as u128)
                .map(uuid::Uuid::from_u128)
                .collect(),
            ..InternalItemsQuery::default()
        };
        let tagged = InternalItemsQuery {
            exclude_inherited_tags: (0..300).map(|n| format!("tag {n}")).collect(),
            ..split.clone()
        };
        assert!(super::build_newest_series_rows_query(&split).is_some());
        assert!(super::build_newest_series_rows_query(&tagged).is_none());
        let binds = |n: usize| QueryBuilder::new("?".repeat(n));
        assert!(!super::exceeds_bind_limit(&binds(super::MAX_BINDS)));
        assert!(super::exceeds_bind_limit(&binds(super::MAX_BINDS + 1)));
        for (name, build) in [
            (
                "movies",
                (|f| super::build_latest_movies_query(f, false)) as fn(&InternalItemsQuery) -> _,
            ),
            ("music", build_latest_music_albums_query),
        ] {
            assert!(build(&split).sql().contains(" UNION ALL "), "{name}");
            let built = build(&tagged);
            let sql = built.sql();
            assert!(!sql.contains(" UNION ALL "), "{name}");
            assert!(sql.matches('?').count() <= super::MAX_BINDS, "{name}");
        }
    }

    /// "Not played" walks no folder's descendants where the query has no folders,
    /// and "played", which could change SQLite's plan, still does.
    #[rstest::rstest]
    #[case(Some(false), false, false)]
    #[case(Some(false), true, true)]
    #[case(Some(true), false, true)]
    #[case(None, false, true)]
    #[tokio::test]
    async fn unplayed_leaves_are_not_asked_as_folders(
        #[case] is_folder: Option<bool>,
        #[case] is_played: bool,
        #[case] walks: bool,
    ) {
        let id = uuid::Uuid::from_u128;
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user_with_defaults(&db, id(0x2289)).await;
        let filter = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            is_folder,
            is_played: Some(is_played),
            top_parent_ids: vec![id(1)],
            limit: Some(16),
            ..InternalItemsQuery::default()
        };
        for (name, statement) in [
            ("page", build_query(&filter, QueryShape::FullRows)),
            ("latest", build_latest_movies_query(&filter, false)),
        ] {
            let sql = statement.sql();
            assert_eq!(sql.contains(r#""LinkedChildren""#), walks, "{name}: {sql}");
        }
    }

    /// v12's music arm, library-scoped: album rows by their own `TopParentId`,
    /// `DateCreated DESC, Id DESC`, `LIMIT limit` — and NOT one predicate of
    /// the caller's track query, whose `MediaTypes`/`IsFolder`/`order_by` are
    /// all present on the filter and all ignored.
    #[test]
    fn latest_music_albums_query_reads_albums_by_top_parent() {
        let filter = InternalItemsQuery {
            media_types: vec![ferrofin_model::data::MediaType::Audio],
            is_folder: Some(false),
            is_virtual_item: Some(false),
            limit: Some(16),
            start_index: Some(5),
            top_parent_ids: vec![uuid::Uuid::from_u128(1)],
            order_by: vec![
                (ItemSortBy::DateCreated, SortOrder::Descending),
                (ItemSortBy::SortName, SortOrder::Descending),
            ],
            ..InternalItemsQuery::default()
        };
        let sql = build_latest_music_albums_query(&filter)
            .sql()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");

        assert_eq!(
            sql,
            concat!(
                r#"WITH latest_albums AS MATERIALIZED (SELECT bi."Id" AS "Id","#,
                r#" bi."DateCreated" AS "DateCreated" FROM "BaseItems" AS bi"#,
                r#" WHERE bi."Type" = ? AND bi."IsVirtualItem" = 0 AND bi."TopParentId" = ?"#,
                r#" ORDER BY "DateCreated" DESC, "Id" DESC LIMIT 16)"#,
                r#" SELECT bi.* FROM latest_albums"#,
                r#" CROSS JOIN "BaseItems" AS bi ON bi."Id" = latest_albums."Id""#,
                r#" ORDER BY latest_albums."DateCreated" DESC, latest_albums."Id" DESC"#,
            ),
            "the album query carries no track predicate, no caller ordering and no offset"
        );

        // Over more libraries than are read one at a time: one statement.
        let sql = build_latest_music_albums_query(&InternalItemsQuery {
            top_parent_ids: (1..=super::NEWEST_FIRST_MAX_TOP_PARENTS as u128 + 1)
                .map(uuid::Uuid::from_u128)
                .collect(),
            ..filter
        })
        .sql()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
        assert!(
            sql.starts_with(concat!(
                r#"SELECT bi.* FROM "BaseItems" AS bi WHERE bi."Type" = ?"#,
                r#" AND bi."IsVirtualItem" = 0 AND bi."TopParentId" IS NOT NULL"#,
                r#" AND bi."TopParentId" IN (?"#,
            )) && sql.ends_with(r#") ORDER BY bi."DateCreated" DESC, bi."Id" DESC LIMIT 16"#),
            "{sql}"
        );
    }

    /// The library-scoped music arm over two libraries: each one's newest
    /// album ids come off the date-ordered index and are merged, and only the
    /// albums kept are read whole. No library's albums are sorted as a whole
    /// or scanned.
    #[tokio::test]
    async fn latest_music_albums_walk_each_library_by_date() {
        let db = crate::test_support::test_db().await;
        let filter = InternalItemsQuery {
            limit: Some(16),
            top_parent_ids: vec![uuid::Uuid::from_u128(0x8691), uuid::Uuid::from_u128(0x8692)],
            ..InternalItemsQuery::default()
        };
        let plan =
            crate::latest_tv_repository::explain(&db, build_latest_music_albums_query(&filter))
                .await;
        let (newest, hydration) = plan
            .split_once("SCAN latest_albums")
            .expect("the newest ids drive the read");
        assert_eq!(
            newest
                .matches(
                    "IX_BaseItems_TopParentId_Type_IsVirtualItem_DateCreated \
                     (TopParentId=? AND Type=? AND IsVirtualItem=?)"
                )
                .count(),
            2,
            "one walk a library: {plan}"
        );
        assert!(newest.contains("MERGE (UNION ALL)"), "{plan}");
        assert!(!newest.contains("USE TEMP B-TREE FOR ORDER BY"), "{plan}");
        assert!(
            hydration.contains("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN bi"), "{plan}");
    }

    /// Every row shape of a grouped list ends in the same key, the item's id,
    /// as a page or as a whole. SQLite gives rows that tie in that order
    /// unasked; on PostgreSQL the statements of one list would disagree.
    #[tokio::test]
    async fn every_shape_of_a_grouped_list_ends_in_the_items_id() {
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x8711)).await;
        let user = std::sync::Arc::new(user);
        for kind in [Some(BaseItemKind::Movie), Some(BaseItemKind::Episode), None] {
            for limit in [None, Some(10)] {
                let filter = InternalItemsQuery {
                    user: Some(user.clone()),
                    include_item_types: kind.into_iter().collect(),
                    order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
                    limit,
                    ..InternalItemsQuery::default()
                };
                assert!(super::group_by_presentation_unique_key(&filter));
                for shape in [
                    QueryShape::FullRows,
                    QueryShape::CountedRows,
                    QueryShape::IdsOnly,
                    QueryShape::IdAndCleanName,
                    QueryShape::EpisodeOrder,
                ] {
                    let sql = build_query(&filter, shape).sql().to_owned();
                    let keys = sql.rsplit("ORDER BY").next().expect("an order");
                    let keys = keys.split(" LIMIT").next().expect("its keys");
                    assert!(
                        keys.ends_with(r#""Id" ASC"#),
                        "{kind:?}, {limit:?}, {shape:?}: {sql}"
                    );
                }
            }
        }
    }

    /// Every shape of a grouped list, collapsed into box sets or not, is one whose
    /// groups PostgreSQL's text lists once.
    #[tokio::test]
    async fn every_shape_of_a_grouped_list_is_made_once_on_postgresql() {
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x8712)).await;
        for collapse in [None, Some(true)] {
            let filter = InternalItemsQuery {
                user: Some(std::sync::Arc::new(user.clone())),
                collapse_box_set_items: collapse,
                limit: Some(10),
                ..InternalItemsQuery::default()
            };
            for shape in [
                QueryShape::FullRows,
                QueryShape::CountedRows,
                QueryShape::IdsOnly,
                QueryShape::IdAndCleanName,
                QueryShape::EpisodeOrder,
                QueryShape::GroupedCount,
            ] {
                let sql = ferrofin_db::sql::render(build_query(&filter, shape).sql());
                let sql = sql.expect("PostgreSQL's text");
                assert!(
                    sql.contains(r#""Id" = ANY (ARRAY(SELECT "rep""#),
                    "{collapse:?}, {shape:?}: {sql}"
                );
            }
        }
    }

    /// Every row shape of a box-set collapse is a statement SQLite accepts:
    /// each takes its own select, and the one `FROM` after it.
    #[tokio::test]
    async fn a_box_set_collapse_builds_every_row_shape() {
        let db = crate::test_support::test_db().await;
        let filter = InternalItemsQuery {
            collapse_box_set_items: Some(true),
            ..InternalItemsQuery::default()
        };
        for shape in [
            QueryShape::FullRows,
            QueryShape::CountedRows,
            QueryShape::IdsOnly,
            QueryShape::IdAndCleanName,
            QueryShape::GroupedCount,
            QueryShape::EpisodeOrder,
        ] {
            let plan = crate::latest_tv_repository::explain(&db, build_query(&filter, shape)).await;
            assert!(!plan.is_empty(), "{shape:?}");
        }
    }

    /// A resume query no series and no season can match, by its media types
    /// or by its kinds, starts from the user's in-progress rows and reads each
    /// item by its primary key (`push_resume_leaves`), over one library as
    /// over several, and the page and its total alike. With no media type and
    /// no kind, or with `Unknown` among the media types, a series or a season
    /// can match, and it starts from the wider candidate list instead
    /// (`push_resume_candidates`); with no user and without `IsResumable` the
    /// statement is the one that tests every row.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // every way to name leaves, then every way not to
    async fn a_resume_query_for_leaves_starts_from_the_users_progress() {
        use ferrofin_model::data::MediaType;
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x8701)).await;
        let filter = |libraries: u128, media_types: Vec<MediaType>| InternalItemsQuery {
            user: Some(std::sync::Arc::new(user.clone())),
            is_resumable: Some(true),
            recursive: true,
            media_types,
            top_parent_ids: (0..libraries)
                .map(|n| uuid::Uuid::from_u128(0x8702 + n))
                .collect(),
            order_by: vec![(ItemSortBy::DatePlayed, SortOrder::Descending)],
            limit: Some(12),
            ..InternalItemsQuery::default()
        };
        let of_kinds = |libraries, include_item_types| InternalItemsQuery {
            include_item_types,
            ..filter(libraries, vec![])
        };
        for libraries in [0, 1, 2, 6] {
            for (query, gate, column) in [
                (
                    filter(libraries, vec![MediaType::Video]),
                    Some("SCAN has_item"),
                    "MediaType",
                ),
                (
                    of_kinds(libraries, vec![BaseItemKind::Movie]),
                    Some("SCAN has_item"),
                    "Type",
                ),
                (
                    of_kinds(libraries, vec![BaseItemKind::Movie, BaseItemKind::Episode]),
                    Some("SCAN has_item"),
                    "Type",
                ),
                (
                    of_kinds(libraries, vec![BaseItemKind::Person]),
                    Some("SCAN has_item"),
                    "Type",
                ),
                (
                    InternalItemsQuery {
                        exclude_item_types: vec![BaseItemKind::Season, BaseItemKind::Series],
                        ..filter(libraries, vec![])
                    },
                    None,
                    "",
                ),
            ] {
                for shape in [QueryShape::FullRows, QueryShape::Count] {
                    let case = format!(
                        "{:?} {:?}, {libraries} libraries, {shape:?}",
                        query.media_types, query.include_item_types
                    );
                    let statement = build_query(&query, shape);
                    assert!(
                        !statement.sql().contains("listed"),
                        "the folders around the history are listed: {case}"
                    );
                    let plan = crate::latest_tv_repository::explain(&db, statement).await;
                    // Whether any such item exists, then the user's rows,
                    // then each item by its primary key and by no other index.
                    let steps: Vec<&str> = plan.split(" | ").collect();
                    let at = |start: &str| steps.iter().position(|step| step.starts_with(start));
                    let (resumed, bi) = (at("SCAN resumed"), at("SEARCH bi USING"));
                    assert!(resumed.is_some() && resumed < bi, "{case}: {plan}");
                    assert_eq!(
                        bi,
                        at("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
                        "{case}: {plan}"
                    );
                    if let Some(gate) = gate {
                        assert!(at(gate).is_some() && at(gate) < resumed, "{case}: {plan}");
                        // By-name items are in no library, so the gate names none.
                        let by_name = query.include_item_types.contains(&BaseItemKind::Person);
                        let scope = if libraries == 0 || by_name {
                            ""
                        } else {
                            " AND TopParentId=?"
                        };
                        assert!(
                            steps.iter().any(|step| {
                                step.starts_with("SEARCH m USING COVERING INDEX ")
                                    && step.ends_with(&format!(" ({column}=?{scope})"))
                            }),
                            "{case}: {plan}"
                        );
                    }
                    assert!(!plan.contains("SCAN bi"), "{case}: {plan}");
                }
            }
        }

        for (why, other) in [
            ("no media type", filter(1, vec![])),
            (
                "Unknown",
                filter(1, vec![MediaType::Video, MediaType::Unknown]),
            ),
        ] {
            let sql = build_query(&other, QueryShape::FullRows).sql().to_owned();
            assert!(
                sql.contains("AS resumed") && !sql.contains("has_item"),
                "{why}: {sql}"
            );
        }
        let video = || filter(1, vec![MediaType::Video]);
        for (why, other) in [
            (
                "no user",
                InternalItemsQuery {
                    user: None,
                    ..video()
                },
            ),
            (
                "not resumable",
                InternalItemsQuery {
                    is_resumable: None,
                    ..video()
                },
            ),
        ] {
            let sql = build_query(&other, QueryShape::FullRows).sql().to_owned();
            assert!(!sql.contains("AS resumed"), "{why}: {sql}");
        }
    }

    /// A resume query that can match a series or a season (no media type,
    /// `Unknown` among them, one of the two among its kinds) starts from the
    /// ids its user's history lists (`push_resume_candidates`) and reads each
    /// by its primary key, the page and its total alike: never a walk of the
    /// libraries' items. The leaves the user played are read only when such a
    /// folder is in the libraries.
    #[tokio::test]
    async fn a_resume_query_without_a_media_type_starts_from_the_users_history() {
        use ferrofin_model::data::MediaType;
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x8711)).await;
        let filter = |libraries: u128| InternalItemsQuery {
            user: Some(std::sync::Arc::new(user.clone())),
            is_resumable: Some(true),
            is_virtual_item: Some(false),
            recursive: true,
            top_parent_ids: (0..libraries)
                .map(|n| uuid::Uuid::from_u128(0x8712 + n))
                .collect(),
            order_by: vec![(ItemSortBy::DatePlayed, SortOrder::Descending)],
            limit: Some(12),
            ..InternalItemsQuery::default()
        };
        for libraries in [0, 1, 2, 6] {
            for (why, query) in [
                ("no media type", filter(libraries)),
                (
                    "Unknown",
                    InternalItemsQuery {
                        media_types: vec![MediaType::Video, MediaType::Unknown],
                        ..filter(libraries)
                    },
                ),
                (
                    "kinds",
                    InternalItemsQuery {
                        include_item_types: vec![BaseItemKind::Series, BaseItemKind::Episode],
                        ..filter(libraries)
                    },
                ),
            ] {
                for shape in [QueryShape::FullRows, QueryShape::Count] {
                    let plan =
                        crate::latest_tv_repository::explain(&db, build_query(&query, shape)).await;
                    let steps: Vec<&str> = plan.split(" | ").collect();
                    let at = |start: &str| steps.iter().position(|step| step.starts_with(start));
                    let (resumed, bi) = (at("SCAN resumed"), at("SEARCH bi USING"));
                    assert!(
                        resumed.is_some() && resumed < bi,
                        "{why}, {libraries} libraries, {shape:?}: {plan}"
                    );
                    assert_eq!(
                        bi,
                        at("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
                        "{why}, {libraries} libraries, {shape:?}: {plan}"
                    );
                    assert!(
                        !plan.contains("SCAN bi"),
                        "{why}, {libraries} libraries, {shape:?}: {plan}"
                    );
                    assert!(
                        plan.contains("CO-ROUTINE resumed | CO-ROUTINE listed"),
                        "the candidates are not one `DISTINCT` list: \
                         {why}, {libraries} libraries, {shape:?}: {plan}"
                    );
                    let gate = at("SCAN has_folder");
                    let played = steps.iter().position(|step| *step == "SCAN pl");
                    assert!(
                        gate.is_some() && gate < played,
                        "{why}, {libraries} libraries, {shape:?}: {plan}"
                    );
                    let scope = if libraries == 0 {
                        ""
                    } else {
                        " AND TopParentId=?"
                    };
                    assert!(
                        plan.contains(&format!(
                            "SEARCH m USING COVERING INDEX \
                             IX_BaseItems_Type_TopParentId_Id (Type=?{scope})"
                        )),
                        "{why}, {libraries} libraries, {shape:?}: {plan}"
                    );
                }
            }
        }
    }

    /// Which statements start with the lists of the user's history: a resume query on
    /// both databases, the `IsPlayed` filter on PostgreSQL alone, and none that has no
    /// user or, for its played state, names its items (`start_statement`). Every one
    /// with lists asks for the played version groups and the started items there and
    /// nowhere else, and has a text for PostgreSQL. SQLite's `IsPlayed` filter is the
    /// one of `append_predicates`.
    #[tokio::test]
    #[allow(clippy::large_stack_arrays)] // ten filters, once
    async fn the_history_is_listed_where_a_statement_asks_for_it_again() {
        use ferrofin_db::sql::Backend;
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x2337)).await;
        let user = Some(std::sync::Arc::new(user));
        let filter = |is_played, is_resumable| InternalItemsQuery {
            user: user.clone(),
            is_played,
            is_resumable,
            limit: Some(10),
            ..InternalItemsQuery::default()
        };
        let named = InternalItemsQuery {
            item_ids: vec![uuid::Uuid::from_u128(1)],
            ..filter(Some(true), None)
        };
        // Its page starts with a list of its own.
        let films = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            order_by: vec![(ItemSortBy::SortName, SortOrder::Ascending)],
            ..filter(Some(true), None)
        };
        // Its page is ungrouped, of keys alone.
        let box_sets = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::BoxSet],
            ..filter(Some(true), None)
        };
        let nobodys = InternalItemsQuery {
            user: None,
            ..filter(Some(true), Some(true))
        };
        for (why, filter, on_sqlite, on_postgres) in [
            ("neither", filter(None, None), false, false),
            ("played", filter(Some(true), None), false, true),
            ("unplayed", filter(Some(false), None), false, true),
            ("films by name", films, false, true),
            ("box sets", box_sets, false, true),
            ("resumable", filter(None, Some(true)), true, true),
            ("not resumable", filter(None, Some(false)), false, false),
            ("both", filter(Some(false), Some(true)), true, true),
            ("listed ids", named, false, false),
            ("no user", nobodys, false, false),
        ] {
            for (backend, listed) in [
                (Backend::Sqlite, on_sqlite),
                (Backend::Postgres, on_postgres),
            ] {
                for shape in [
                    QueryShape::FullRows,
                    QueryShape::CountedRows,
                    QueryShape::IdsOnly,
                    QueryShape::IdAndCleanName,
                    QueryShape::EpisodeOrder,
                    QueryShape::GroupedCount,
                    QueryShape::Count,
                    QueryShape::TypeCounts,
                ] {
                    for collapse_box_set_items in [None, Some(true)] {
                        let filter = InternalItemsQuery {
                            collapse_box_set_items,
                            ..filter.clone()
                        };
                        let query = super::build_query_on(backend, &filter, shape);
                        let sql = query.sql();
                        let case = format!(
                            "{why}, {backend:?}, {shape:?}, {collapse_box_set_items:?}: {sql}"
                        );
                        assert_eq!(sql.starts_with(r#"WITH "played_groups""#), listed, "{case}");
                        if listed {
                            for asked in [
                                r#"ud."ItemId" = v."PrimaryVersionId""#,
                                r#"(SELECT ud."ItemId" FROM "UserData" ud WHERE ud."UserId" = ? AND ud."PlaybackPositionTicks" > 0)"#,
                            ] {
                                assert_eq!(sql.matches(asked).count(), 1, "{asked} in {case}");
                            }
                        }
                        ferrofin_db::sql::render(sql).expect("PostgreSQL's text");
                    }
                }
            }
        }

        let played = filter(Some(true), None);
        let mut subqueries =
            QueryBuilder::new(r#"SELECT COUNT(*) FROM "BaseItems" AS bi WHERE bi."Id" <> "#);
        subqueries.push_bind(super::PLACEHOLDER_ID);
        super::append_predicates(&mut subqueries, &played);
        assert_eq!(
            build_query(&played, QueryShape::Count).sql(),
            subqueries.sql()
        );
    }

    /// An `Ids` list tests each listed leaf's played state by itself, a seek
    /// of the user's `(UserId, Played, ItemId)` rows per id; a query without
    /// one builds the leaf test's lists from the whole history as well.
    #[tokio::test]
    async fn an_id_list_tests_the_played_state_row_by_row() {
        let db = crate::test_support::test_db().await;
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x71D0)).await;
        let user = std::sync::Arc::new(user);
        let plan = async |item_ids: Vec<uuid::Uuid>| {
            let filter = InternalItemsQuery {
                user: Some(user.clone()),
                is_played: Some(false),
                item_ids,
                ..InternalItemsQuery::default()
            };
            let builder = build_query(&filter, QueryShape::FullRows);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect::<Vec<_>>()
        };
        let per_row = "SEARCH ud USING COVERING INDEX IX_UserData_UserId_Played_ItemId (UserId=? AND Played=? AND ItemId=?)";
        let lists = |plan: &[String]| {
            plan.iter()
                .filter(|d| d.starts_with("LIST SUBQUERY"))
                .count()
        };

        let listed = plan(vec![uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2)]).await;
        assert!(
            listed
                .iter()
                .any(|d| d == "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
            "{listed:#?}"
        );
        assert!(listed.iter().any(|d| d == per_row), "{listed:#?}");
        let browse = plan(Vec::new()).await;
        assert!(!browse.iter().any(|d| d == per_row), "{browse:#?}");
        assert!(lists(&browse) > lists(&listed), "{browse:#?} {listed:#?}");
    }

    /// An `Ids` list longer than SQLite can bind a value at a time (a `GET
    /// /Items` search's candidates, `limit × 3`, past 32,766) is bound as one JSON
    /// array and still found by key; a shorter one keeps its binds (gl-2226).
    #[tokio::test]
    async fn an_id_list_past_the_bind_limit_is_bound_as_one_json_array() {
        let db = crate::test_support::test_db().await;
        let wanted = uuid::Uuid::from_u128(0x2226);
        crate::test_support::seed_named_item(&db, wanted, BaseItemKind::Movie, "Wanted").await;
        let filter = |count: u128| InternalItemsQuery {
            item_ids: (1..count)
                .map(|n| uuid::Uuid::from_u128(n << 64))
                .chain([wanted])
                .collect(),
            ..InternalItemsQuery::default()
        };

        let short = build_query(&filter(2), QueryShape::FullRows);
        assert!(!short.sql().contains("json_each"), "{}", short.sql());

        let long = filter(40_000);
        let builder = build_query(&long, QueryShape::FullRows);
        assert!(builder.sql().contains("json_each"));
        let found: Vec<String> = builder
            .build()
            .fetch_all(db.pool())
            .await
            .expect("an id list past the bind limit")
            .iter()
            .map(|row| row.get::<String, _>("Id"))
            .collect();
        assert_eq!(found, [super::guid_to_db(wanted)]);

        if ferrofin_db::test_support::is_sqlite(&db) {
            let builder = build_query(&long, QueryShape::FullRows);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            assert!(
                plan.iter()
                    .any(|d| d == "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
                "{plan:#?}"
            );
            assert!(!plan.iter().any(|d| d.starts_with("SCAN bi")), "{plan:#?}");
        }

        // A list that fits alone but not after the binds before it: the ids
        // keep their binds and the excluded ids go as JSON, and still exclude.
        let listed_and_excluded = uuid::Uuid::from_u128(5 << 64);
        crate::test_support::seed_named_item(
            &db,
            listed_and_excluded,
            BaseItemKind::Movie,
            "Excluded",
        )
        .await;
        let mut excluded = filter(31_000);
        excluded.exclude_item_ids = (1..=1_000)
            .map(|n| uuid::Uuid::from_u128(n << 64))
            .collect();
        let builder = build_query(&excluded, QueryShape::FullRows);
        let sql = builder.sql().to_owned();
        assert_eq!(sql.matches(super::JSON_IN_LIST).count(), 1);
        assert!(sql.contains(&format!("NOT bi.\"Id\"{}", super::JSON_IN_LIST)));
        let found: Vec<String> = builder
            .build()
            .fetch_all(db.pool())
            .await
            .expect("a list pushed past the bind limit")
            .iter()
            .map(|row| row.get::<String, _>("Id"))
            .collect();
        assert_eq!(found, [super::guid_to_db(wanted)]);
    }

    /// A list of numbers that goes as JSON finds its items too: each value is a
    /// number again, which PostgreSQL's `json_each` gives as text (gl-2281).
    #[tokio::test]
    async fn a_year_list_past_the_bind_limit_finds_its_item() {
        let db = crate::test_support::test_db().await;
        let wanted = uuid::Uuid::from_u128(0x2281);
        crate::test_support::seed_named_item(&db, wanted, BaseItemKind::Movie, "Wanted").await;
        sql::query(r#"UPDATE "BaseItems" SET "ProductionYear" = 2001 WHERE "Id" = ?1"#)
            .bind(super::guid_to_db(wanted))
            .execute(db.writer())
            .await
            .expect("year");
        for (years, expected) in [
            ((1..40_000).collect(), vec![super::guid_to_db(wanted)]),
            ((2_002..42_000).collect(), Vec::new()),
        ] {
            let filter = InternalItemsQuery {
                years,
                ..InternalItemsQuery::default()
            };
            let builder = build_query(&filter, QueryShape::IdsOnly);
            assert!(builder.sql().contains(super::JSON_NUMBERS_IN_LIST));
            let found: Vec<String> = builder
                .build_query_scalar()
                .fetch_all(db.pool())
                .await
                .expect("a year list past the bind limit");
            assert_eq!(found, expected);
        }
    }

    /// A list that exactly fits what is left of [`super::MAX_LIST_BINDS`] keeps
    /// its binds; one value more and it goes as JSON (gl-2226).
    #[test]
    fn a_list_goes_as_json_only_past_the_list_limit() {
        // Past `PADDED_LIST_MAX`, so the list is bound as it is.
        let values: Vec<i64> = (0..300).collect();
        let pushed = |before: usize| {
            let mut qb = QueryBuilder::new("?".repeat(before));
            super::push_in_list(&mut qb, "x", &values);
            qb.sql().contains(super::JSON_NUMBERS_IN_LIST)
        };
        assert!(!pushed(super::MAX_LIST_BINDS - values.len()));
        assert!(pushed(super::MAX_LIST_BINDS - values.len() + 1));

        // A shorter list counts as padded: 129 values bind 256.
        let short: Vec<i64> = (0..129).collect();
        let mut qb = QueryBuilder::new("?".repeat(super::MAX_LIST_BINDS - 200));
        super::push_in_list(&mut qb, "x", &short);
        assert!(qb.sql().contains(super::JSON_NUMBERS_IN_LIST));
    }

    /// The room [`super::MAX_LIST_BINDS`] leaves holds what an item query binds
    /// after its `Ids`: the scope and series filters, the search rank and the
    /// user-data sort keys, once each, for a user under every parental
    /// restriction, which the by-name scope and the played keys repeat. A longer
    /// list among them counts itself (gl-2142).
    #[tokio::test]
    async fn what_follows_an_id_list_fits_beside_it() {
        use ferrofin_model::data::UnratedItem;
        let db = crate::test_support::test_db().await;
        let mut user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(1)).await;
        user.max_parental_rating_score = Some(10);
        let filter = InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            item_ids: vec![uuid::Uuid::from_u128(2)],
            exclude_item_ids: vec![uuid::Uuid::from_u128(3)],
            ancestor_ids: vec![uuid::Uuid::from_u128(4)],
            top_parent_ids: vec![uuid::Uuid::from_u128(5)],
            include_items_by_name: Some(true),
            user_has_content_restrictions: true,
            series_presentation_unique_key: Some("series".to_owned()),
            aired_during_season: Some(1),
            search_term: Some("term".to_owned()),
            exclude_inherited_tags: vec!["blocked".to_owned()],
            include_inherited_tags: vec!["allowed".to_owned()],
            block_unrated_items: vec![
                UnratedItem::Movie,
                UnratedItem::Trailer,
                UnratedItem::Series,
                UnratedItem::Music,
                UnratedItem::Book,
                UnratedItem::LiveTvChannel,
                UnratedItem::LiveTvProgram,
                UnratedItem::ChannelContent,
                UnratedItem::Other,
            ],
            order_by: [
                ItemSortBy::IsPlayed,
                ItemSortBy::IsUnplayed,
                ItemSortBy::DatePlayed,
                ItemSortBy::PlayCount,
                ItemSortBy::IsFavoriteOrLiked,
            ]
            .map(|by| (by, SortOrder::Ascending))
            .to_vec(),
            ..InternalItemsQuery::default()
        };
        let built = build_query(&filter, QueryShape::FullRows);
        let (_, after) = built.sql().split_once(r#"bi."Id" IN (?)"#).expect("ids");
        let after = after.matches('?').count();
        assert!(after <= super::MAX_BINDS - super::MAX_LIST_BINDS, "{after}");
    }

    /// An `Ids` list makes the type predicate `+bi."Type"` (planner pin: the
    /// key lookups must drive the query, not a `Type` index — see
    /// `append_type_filters`); without one the column stays indexable.
    #[test]
    fn an_id_list_pins_the_type_predicate_off_the_index() {
        let with_ids = build_query(
            &InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Movie],
                item_ids: vec![uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2)],
                ..InternalItemsQuery::default()
            },
            QueryShape::FullRows,
        )
        .sql()
        .to_owned();
        assert!(
            with_ids.contains(r#"AND +bi."Type" IN (?)"#)
                && with_ids.contains(r#"bi."Id" IN (?, ?)"#),
            "{with_ids}"
        );

        let without = build_query(
            &InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Movie],
                ..InternalItemsQuery::default()
            },
            QueryShape::FullRows,
        )
        .sql()
        .to_owned();
        assert!(
            without.contains(r#"AND bi."Type" IN (?)"#) && !without.contains(r#"+bi."Type""#),
            "{without}"
        );
    }

    /// The ancestor-scoped fallback: no top parent ids, so the albums are the
    /// `AncestorIds` parents of the rows the caller's own (unpaged, unordered)
    /// query matches.
    #[test]
    fn latest_music_albums_query_falls_back_to_the_ancestor_closure() {
        let filter = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Audio],
            limit: Some(16),
            ancestor_ids: vec![uuid::Uuid::from_u128(2)],
            ..InternalItemsQuery::default()
        };
        let sql = build_latest_music_albums_query(&filter).sql().to_owned();

        assert!(
            sql.contains(r#"bi."Id" IN (SELECT lam."ParentItemId" FROM "AncestorIds" AS lam"#),
            "{sql}"
        );
        assert!(
            sql.contains(r#"bi."Type" IN"#),
            "the caller's predicates select the matching rows: {sql}"
        );
        assert!(
            !sql.contains(r#"bi."TopParentId" IS NOT NULL"#),
            "the fallback has no top-parent test: {sql}"
        );
        assert!(
            sql.ends_with(r#" ORDER BY bi."DateCreated" DESC, bi."Id" DESC LIMIT 16"#),
            "{sql}"
        );
    }
    /// The `ORDER BY …` tail of the statement `filter` translates to.
    fn order_by(filter: &InternalItemsQuery) -> String {
        let sql = build_query(filter, QueryShape::FullRows).sql().to_owned();
        let at = sql.find(" ORDER BY ").expect("statement has an ORDER BY");
        sql[at + 1..].to_owned()
    }

    fn sorted_by(keys: &[(ItemSortBy, SortOrder)]) -> InternalItemsQuery {
        InternalItemsQuery {
            order_by: keys.to_vec(),
            ..InternalItemsQuery::default()
        }
    }

    /// The `Name` tiebreaker is the SECOND term of a multi-key sort, not the
    /// last.
    ///
    /// C# `ApplyOrder` puts it inside the first-ordering block, before the
    /// loop over the remaining keys:
    ///
    /// ```csharp
    /// if (firstOrdering.OrderBy is ItemSortBy.Default or ItemSortBy.SortName)
    ///     orderedQuery = ascending ? ThenBy(e => e.Name) : ThenByDescending(e => e.Name);
    /// foreach (var item in orderBy.Skip(1)) { … }
    /// ```
    ///
    /// Appending it after every key instead silently reorders any multi-key
    /// sort. `SortBy=SortName,ProductionYear` is jellyfin-web's DEFAULT Movies
    /// view: upstream emits `SortName, Name, ProductionYear`, where `Name` is
    /// near-unique so the year term is effectively inert; appending gives
    /// `SortName, ProductionYear, Name`, where the year term actually reorders
    /// the page.
    #[test]
    fn the_name_tiebreaker_follows_the_first_key_not_the_last() {
        let asc = order_by(&sorted_by(&[
            (ItemSortBy::SortName, SortOrder::Ascending),
            (ItemSortBy::ProductionYear, SortOrder::Descending),
        ]));
        let name_at = asc.find(r#"bi."Name""#).expect("tiebreaker present");
        let year_at = asc
            .find(r#"bi."ProductionYear""#)
            .expect("second key present");
        assert!(
            name_at < year_at,
            "Name must precede the second key, got: {asc}"
        );

        // Direction follows the FIRST key, as `ThenByDescending` does.
        let desc = order_by(&sorted_by(&[
            (ItemSortBy::SortName, SortOrder::Descending),
            (ItemSortBy::DateCreated, SortOrder::Ascending),
        ]));
        assert!(
            desc.contains(r#"bi."Name" DESC"#),
            "a descending leading SortName takes a descending tiebreaker: {desc}"
        );

        // It fires only for a LEADING SortName — never for a leading Name,
        // which upstream maps to CleanName rather than SortName.
        let leading_name = order_by(&sorted_by(&[
            (ItemSortBy::Name, SortOrder::Ascending),
            (ItemSortBy::ProductionYear, SortOrder::Ascending),
        ]));
        assert_eq!(
            leading_name.matches(r#"bi."Name""#).count(),
            leading_name.matches(r#"bi."Name" ASC"#).count(),
            "no extra Name tiebreaker for a leading Name key: {leading_name}"
        );
    }

    /// `MinDateLastSaved` and `MinDateLastSavedForUser` are two independent
    /// clauses (`TranslateQuery.cs:357-365`): a query with both meets each.
    #[test]
    fn both_min_date_last_saved_bounds_apply() {
        let date = |s: &str| Some(s.parse::<chrono::DateTime<chrono::Utc>>().expect("date"));
        let sql = build_query(
            &InternalItemsQuery {
                min_date_last_saved: date("2026-01-01T00:00:00Z"),
                min_date_last_saved_for_user: date("2026-02-01T00:00:00Z"),
                ..InternalItemsQuery::default()
            },
            QueryShape::FullRows,
        )
        .sql()
        .to_owned();
        assert_eq!(sql.matches(r#"bi."DateLastSaved" >= "#).count(), 2, "{sql}");
    }

    /// Whether another version was played names the tested row a second time. With `v."…"` there,
    /// PostgreSQL may test every version on the server once instead, which a few rows never earn
    /// back. The planner's choice needs a library larger than a test can fill, so the text is
    /// pinned.
    #[test]
    fn a_rows_version_test_names_the_row_twice() {
        let mut qb = QueryBuilder::new("");
        super::push_leaf_is_played_per_row(&mut qb, "bi", "user");
        for primary in [r#"bi."Id""#, r#"bi."PrimaryVersionId""#] {
            let test = format!(r#"(ud."ItemId" = v."Id" OR ud."ItemId" = {primary})"#);
            assert_eq!(qb.sql().matches(&test).count(), 1, "{}", qb.sql());
        }
    }

    /// `ImageTypes` is an `EXISTS` over the item's image rows (C#
    /// `e.Images!.Any(w => imgTypes.Contains(w.ImageType))`), and costs nothing
    /// when unset — every other query must stay textually untouched.
    #[test]
    fn image_types_filter_is_an_exists_over_image_rows() {
        use ferrofin_model::entities::ImageType;
        let filtered = build_query(
            &InternalItemsQuery {
                image_types: vec![ImageType::Primary, ImageType::Thumb],
                ..InternalItemsQuery::default()
            },
            QueryShape::FullRows,
        )
        .sql()
        .to_owned();
        assert!(
            filtered.contains(r#"EXISTS (SELECT 1 FROM "BaseItemImageInfos" ii"#),
            "{filtered}"
        );
        assert!(
            filtered.contains(r#"ii."ImageType" IN (?, ?)"#),
            "{filtered}"
        );
        let plain = build_query(&InternalItemsQuery::default(), QueryShape::FullRows)
            .sql()
            .to_owned();
        assert!(!plain.contains("BaseItemImageInfos"), "{plain}");
    }

    /// The exact `ORDER BY` text for each shape, because the *text* is what
    /// decides whether `FerrofinIX_BaseItems_SortName_Name` may serve the
    /// ordering — and a lost `+` is a silent parity change (tie order), not a
    /// failing query. Row-level tests cannot see it: both plans return the same
    /// rows on any fixture without ties.
    #[test]
    fn sort_name_orderings_carry_the_upstream_tiebreaker_and_the_plan_pin() {
        // Explicit ascending SortName — upstream's ThenBy(Name), no pin: this
        // is the one ordering the index is proven to reproduce exactly.
        assert_eq!(
            order_by(&sorted_by(&[(ItemSortBy::SortName, SortOrder::Ascending)])),
            r#"ORDER BY bi."SortName" ASC, bi."Name" ASC"#
        );
        // Explicit descending — ThenByDescending(Name), and pinned: walking the
        // index backwards would reverse the order of tied rows.
        assert_eq!(
            order_by(&sorted_by(&[(ItemSortBy::SortName, SortOrder::Descending)])),
            r#"ORDER BY +bi."SortName" DESC, bi."Name" DESC"#
        );
        // No sortBy at all — upstream returns a bare OrderBy(SortName) with no
        // tiebreaker, so this one is pinned too.
        assert_eq!(
            order_by(&InternalItemsQuery::default()),
            r#"ORDER BY +bi."SortName""#
        );
        // `Name` orders by `CleanName` (upstream `OrderMapper`), takes no Name
        // or SortName tiebreaker, and keeps its pinned sort.
        assert_eq!(
            order_by(&sorted_by(&[(ItemSortBy::Name, SortOrder::Ascending)])),
            r#"ORDER BY +bi."CleanName" ASC"#
        );
        // A key that falls back to the SortName column without being SortName
        // is pinned for the same reason as the bare default, and takes
        // upstream's final SortName tiebreaker.
        assert_eq!(
            order_by(&sorted_by(&[(ItemSortBy::AirTime, SortOrder::Ascending)])),
            r#"ORDER BY +bi."SortName" ASC, bi."SortName" ASC"#
        );
        // A user-data key other than `DatePlayed`, with no user, is pinned
        // too: upstream reads the missing user's id and throws (a Jellyfin bug
        // not ported).
        assert_eq!(
            order_by(&sorted_by(&[(
                ItemSortBy::PlayCount,
                SortOrder::Descending
            )])),
            r#"ORDER BY +bi."SortName" DESC, bi."SortName" ASC"#
        );
        // `AiredEpisodeOrder` is one of those keys: `OrderMapper` has no arm
        // for it, so the query sorts by SortName (the comparer is only for
        // in-memory sorts), in either direction.
        assert_eq!(
            order_by(&sorted_by(&[(
                ItemSortBy::AiredEpisodeOrder,
                SortOrder::Ascending
            )])),
            r#"ORDER BY +bi."SortName" ASC, bi."SortName" ASC"#
        );
        assert_eq!(
            order_by(&sorted_by(&[(
                ItemSortBy::AiredEpisodeOrder,
                SortOrder::Descending
            )])),
            r#"ORDER BY +bi."SortName" DESC, bi."SortName" ASC"#
        );
        // A leading key on another column can never be served by the index, so
        // it is left unpinned — and takes no Name tiebreaker.
        assert_eq!(
            order_by(&sorted_by(&[(
                ItemSortBy::DateCreated,
                SortOrder::Descending
            )])),
            r#"ORDER BY bi."DateCreated" DESC, bi."SortName" ASC"#
        );
        // SortName as a *secondary* key: the leading key decides both the
        // tiebreaker and the pin.
        assert_eq!(
            order_by(&sorted_by(&[
                (ItemSortBy::ProductionYear, SortOrder::Ascending),
                (ItemSortBy::SortName, SortOrder::Ascending),
            ])),
            r#"ORDER BY bi."ProductionYear" ASC, bi."SortName" ASC"#
        );
    }

    /// The search branch is v12.2 `ApplyOrder`'s: the relevance rank leads,
    /// then the caller's keys in order — with `ThenBy(Name)` only after a
    /// leading `SortName` — and no final `SortName` tiebreaker (it is guarded by
    /// `!hasSearch`). 10.11.8 prepended `(SortName, Ascending)` to the caller's
    /// keys, which upstream dropped, so an explicit `sortBy` decided nothing
    /// among equal-relevance hits. The relevance rank leads, so no index can
    /// serve any of these orderings and nothing is pinned.
    #[test]
    fn search_ordering_follows_v12_apply_order() {
        const RELEVANCE: &str = r#"ORDER BY CASE WHEN bi."CleanName" = ? THEN 0 WHEN substr(bi."CleanName", 1, ?) = ? THEN 1 WHEN substr(bi."CleanName", 1, ?) = ? THEN 2 ELSE 3 END ASC"#;
        let searched = |keys: &[(ItemSortBy, SortOrder)]| {
            order_by(&InternalItemsQuery {
                search_term: Some("blade".to_owned()),
                ..sorted_by(keys)
            })
        };
        // No sortBy: relevance alone. `orderedQuery` is already the relevance
        // ordering, so neither the bare `OrderBy(SortName)` fallback nor the
        // `!hasSearch` tiebreaker applies.
        assert_eq!(searched(&[]), RELEVANCE);
        // An explicit key follows the relevance rank directly.
        assert_eq!(
            searched(&[(ItemSortBy::DateCreated, SortOrder::Descending)]),
            format!(r#"{RELEVANCE}, bi."DateCreated" DESC"#)
        );
        // A leading SortName earns `ThenBy(Name)` in its own direction (the
        // `/Search/Hints` shape)…
        assert_eq!(
            searched(&[(ItemSortBy::SortName, SortOrder::Ascending)]),
            format!(r#"{RELEVANCE}, bi."SortName" ASC, bi."Name" ASC"#)
        );
        assert_eq!(
            searched(&[(ItemSortBy::SortName, SortOrder::Descending)]),
            format!(r#"{RELEVANCE}, bi."SortName" DESC, bi."Name" DESC"#)
        );
        // …a secondary one does not, and nothing is appended after the keys.
        assert_eq!(
            searched(&[
                (ItemSortBy::ProductionYear, SortOrder::Ascending),
                (ItemSortBy::SortName, SortOrder::Ascending),
            ]),
            format!(r#"{RELEVANCE}, bi."ProductionYear" ASC, bi."SortName" ASC"#)
        );
        // `Default` keys are dropped before anything is emitted.
        assert_eq!(
            searched(&[(ItemSortBy::Default, SortOrder::Ascending)]),
            RELEVANCE
        );
    }
}
