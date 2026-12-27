//! Delimited query-parameter parsing shared by the item handlers.
//!
//! Jellyfin binds multi-value query parameters with `CommaDelimited` /
//! `PipeDelimited` model binders (e.g. `includeItemTypes=Movie,Series`,
//! `genres=Action|Sci-Fi`). axum has no equivalent, so the handlers accept the
//! raw [`String`] and split it here, parsing enum tokens through their
//! `serde::Deserialize` (PascalCase) impls so the accepted spellings match the
//! vendored contract exactly.
//!
//! The JSON-*body* twin of those binders, `JsonDelimitedCollectionConverter<T>`,
//! is `ferrofin_model::json::delimited`, beside the DTOs that carry it.

use ferrofin_model::dto::SortOrder;
use ferrofin_model::live_tv::ItemSortBy;
use serde::Deserialize;
use uuid::Uuid;

use crate::error::ApiError;
use crate::extract::DotnetGuid;

/// C# `int.Parse(value, CultureInfo.InvariantCulture)` (`NumberStyles.Integer`;
/// `long.Parse` for an `i64`): a sign and ASCII digits, with the white space it
/// allows around them (U+0009–U+000D, U+0020) and the trailing NULs .NET
/// ignores. `None` where upstream throws (a 500 not ported).
pub(crate) fn parse_dotnet_int<T: std::str::FromStr>(value: &str) -> Option<T> {
    value
        .trim_end_matches('\0')
        .trim_matches(|c| matches!(c, '\t'..='\r' | ' '))
        .parse()
        .ok()
}

/// Splits a comma-delimited value case-insensitively, and silently drops tokens
/// that don't parse instead of erroring.
///
/// This mirrors ASP.NET's enum model binding, which Jellyfin relies on: tokens
/// bind case-insensitively (`Enum.Parse(…, ignoreCase: true)` — jellyfin-web
/// really does send `Filters=IsUnPlayed` and `VideoTypes=Bluray`), and an
/// unrecognized token is logged and dropped rather than failing the request
/// (`CommaDelimitedCollectionModelBinder`). Used for the enum-set parameters
/// (fields, filters, …); identifier-bearing params (ids) stay strict.
pub(crate) fn parse_csv_enums_lenient<T>(raw: Option<&str>) -> Vec<T>
where
    T: for<'de> Deserialize<'de>,
{
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(deserialize_token)
        .collect()
}

/// Pairs each sort key with a sort order — `RequestHelpers.GetOrderBy` (v12.4
/// Jellyfin.Api/Helpers/RequestHelpers.cs:35-59).
///
/// A key takes the order at its own index; the keys past the last order take
/// the FIRST order, or ascending when none was given. Orders past the last key
/// are ignored, where upstream, given a non-empty `sortBy`, indexes past it and
/// answers 400.
///
/// Generic over the order type because the activity log has its own;
/// `O::default()` is `Ascending` for both.
pub(crate) fn get_order_by<K, O: Copy + Default>(sort_by: Vec<K>, sort_order: &[O]) -> Vec<(K, O)> {
    let rest = sort_order.first().copied().unwrap_or_default();
    sort_by
        .into_iter()
        .enumerate()
        .map(|(i, key)| (key, sort_order.get(i).copied().unwrap_or(rest)))
        .collect()
}

/// Binds `sortBy` / `sortOrder` with the comma-delimited binder
/// ([`parse_csv_enums_lenient`]) and pairs them with [`get_order_by`].
pub(crate) fn parse_order_by(
    sort_by: Option<&str>,
    sort_order: Option<&str>,
) -> Vec<(ItemSortBy, SortOrder)> {
    get_order_by(
        parse_csv_enums_lenient(sort_by),
        &parse_csv_enums_lenient(sort_order),
    )
}

/// Converts one collection token as the element type's `TypeConverter` does
/// ([`crate::query::value`]): an enum name in any case or its C# value, an
/// integer with `BaseNumberConverter`'s hex forms, a GUID, a string. `None` is
/// a token the converter refuses.
fn deserialize_token<T>(token: &str) -> Option<T>
where
    T: for<'de> Deserialize<'de>,
{
    T::deserialize(crate::query::value::Value::nullable(token)).ok()
}

/// Splits a comma-delimited value into [`Uuid`]s, skipping empty tokens. Each
/// token parses as `Guid.Parse` does ([`DotnetGuid`]).
///
/// A malformed id is a `400`.
pub(crate) fn parse_csv_uuids(raw: Option<&str>) -> Result<Vec<Uuid>, ApiError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|token| {
            DotnetGuid::parse(token)
                .ok_or_else(|| ApiError::BadRequest(format!("invalid id {token:?}")))
        })
        .collect()
}

/// Parses a comma-delimited list of `i32` values (Jellyfin's `years`). A
/// malformed token is a `400` — stricter than v12's
/// `CommaDelimitedCollectionModelBinder`, which logs and drops the token, and
/// the same strictness as [`parse_csv_uuids`].
pub(crate) fn parse_csv_i32(raw: Option<&str>) -> Result<Vec<i32>, ApiError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<i32>()
                .map_err(|_| ApiError::BadRequest(format!("invalid integer {s:?}")))
        })
        .collect()
}

/// Deserializes an optional [`Uuid`] query parameter the way ASP.NET binds a
/// `Guid?`: an **empty or whitespace-only** value is *absent*, not malformed.
///
/// `SimpleTypeModelBinder` returns `null` for a nullable value type whose
/// submitted value is empty, and the `Guid` type converter (`Guid.Parse`,
/// [`DotnetGuid`]) trims before parsing, so upstream answers `?userId=` and
/// `?userId=%20` exactly as it answers a
/// request with no `userId` at all. serde's own `Option<Uuid>` sees the key and
/// tries to parse `""`, which made both shapes a `400` here against a `200`
/// there — measured on the lane-3 pair against Jellyfin 10.11.8 for
/// `/Items`, `/UserViews`, `/Persons`, `/Years`, `/Devices`, `/Channels`,
/// `/Channels/Items/Latest`, `/LiveTv/Recordings/Folders`,
/// `/LiveTv/Recordings/{id}` and `/Audio/{id}/universal`.
///
/// Every `Option<Uuid>` field of a `Query<…>` struct in this crate binds through
/// here, so the rule has one implementation rather than one per handler. Request
/// **bodies** deliberately do not: `System.Text.Json` rejects `"UserId": ""`
/// upstream too, so a JSON body keeps serde's strict parse.
pub(crate) fn empty_as_none_uuid<'de, D>(deserializer: D) -> Result<Option<Uuid>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    match raw.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => DotnetGuid::parse(value)
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("not a GUID")),
    }
}

/// Binds a NULLABLE enum query member (`[FromQuery] LogLevel? severity`) the way
/// Jellyfin's `NullableEnumModelBinder` does: a name in any case, or a numeric
/// value, binds; a value that does not convert binds `null` instead of failing
/// the request (measured on Jellyfin 12.2: `?severity=Nope` is 200,
/// unfiltered). A numeric value reaches a wire enum
/// (`ferrofin_model::json::enums::wire_enum!`) as its C# value — an undefined
/// one is kept (`Unrecognized`), as upstream keeps it (`?severity=99` filters on
/// 99) — and a derived enum by its C# value too ([`crate::query::value`]); a
/// derived enum cannot hold an undefined value, so that one binds `null`
/// (every nullable enum member today is a wire enum).
pub(crate) fn nullable_enum<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let Some(raw) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    Ok(T::deserialize(crate::query::value::Value::nullable(raw)).ok())
}

/// Binds a NON-nullable wire-enum query member (`[FromQuery, Required]
/// ImageType type`) the way ASP.NET's `EnumTypeModelBinder` does: as any value
/// binds ([`crate::query::value`]), but a number no member has fails with
/// [`UNDEFINED_ENUM`](crate::query::value::UNDEFINED_ENUM), which the binder
/// words "The value '99' is invalid.", where a wire enum alone would keep it as
/// `Unrecognized` (measured on Jellyfin 12.4).
// shortcut: `Enum.IsDefined` only; a [Flags] enum also takes a combination of
// its members, and none is a non-nullable query or route member today.
pub(crate) fn defined_enum<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + ferrofin_model::json::enums::JsonEnum + PartialEq,
{
    let value = T::deserialize(deserializer)?;
    if T::members()
        .iter()
        .any(|&(_, member)| T::from_discriminant(member) == value)
    {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(
            crate::query::value::UNDEFINED_ENUM,
        ))
    }
}

/// Splits a pipe-delimited value into owned strings, trimming and dropping empty
/// tokens. Mirrors Jellyfin's `PipeDelimitedCollectionModelBinder`.
pub(crate) fn parse_pipe_strings(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Splits a comma-delimited value into owned strings — Jellyfin's
/// `CommaDelimitedCollectionModelBinder` bound to a `string[]` (v12
/// CommaDelimitedCollectionModelBinder.cs:44-46, 58-87).
///
/// The binder splits with `StringSplitOptions.RemoveEmptyEntries` and only
/// then `Trim()`s each piece, so a whitespace-only piece survives as `""`
/// (`" ,ger"` binds `["", "ger"]`). A string never fails conversion, and no
/// piece is case-folded. Absent ⇒ empty.
///
/// This ports the binder's single-value arm only. A key repeated in the query
/// reaches here already joined with `,` by the shared `query::Query` extractor, so
/// `a=eng,ger&a=fre` binds `["eng", "ger", "fre"]` — a deliberate leniency over
/// upstream, whose multi-value arm (`CommaDelimitedCollectionModelBinder.cs:34-38`)
/// only trims each raw value and binds `["eng,ger", "fre"]`.
pub(crate) fn parse_csv_strings(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.trim().to_owned())
        .collect()
}

/// Applies the `locationTypes` / `excludeLocationTypes` query parameters to a
/// query's `IsVirtualItem`, exactly as `ItemsController.GetItems` does.
///
/// Port of v10.11.8 Jellyfin.Api/Controllers/ItemsController.cs:437-447:
///
/// ```text
/// if (excludeLocationTypes.Any(t => t == LocationType.Virtual)) { query.IsVirtualItem = false; }
/// if (locationTypes.Length > 0 && locationTypes.Length < 4)
///     { query.IsVirtualItem = locationTypes.Contains(LocationType.Virtual); }
/// ```
///
/// The `< 4` guard is upstream's: asking for ALL four location types is asking
/// for no filter at all, so it must not collapse into
/// `IsVirtualItem = Contains(Virtual)` and quietly become a virtual-only page.
/// `LocationType` is the only thing either parameter can express here — the
/// three non-`Virtual` values are indistinguishable in storage, and upstream
/// reads them the same way.
///
/// Both parameters were unported, which is why
/// `/Items?includeItemTypes=LiveTvProgram&locationTypes=FileSystem` returned the
/// whole guide where Jellyfin returns nothing: an airing is `IsVirtualItem = 1`.
pub(crate) fn apply_location_types(
    is_virtual_item: &mut Option<bool>,
    location_types: Option<&str>,
    exclude_location_types: Option<&str>,
) {
    use ferrofin_model::entities::LocationType;
    let excluded: Vec<LocationType> = parse_csv_enums_lenient(exclude_location_types);
    if excluded.contains(&LocationType::Virtual) {
        *is_virtual_item = Some(false);
    }
    let requested: Vec<LocationType> = parse_csv_enums_lenient(location_types);
    if !requested.is_empty() && requested.len() < 4 {
        *is_virtual_item = Some(requested.contains(&LocationType::Virtual));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        empty_as_none_uuid, get_order_by, parse_csv_strings, parse_csv_uuids, parse_order_by,
        parse_pipe_strings,
    };

    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::dto::SortOrder::{self, Ascending, Descending};
    use ferrofin_model::live_tv::ItemSortBy::{
        self, IsFavoriteOrLiked, Name, ProductionYear, Random, SortName,
    };
    use rstest::rstest;
    use uuid::Uuid;

    /// `CommaDelimitedCollectionModelBinder` over `string[]`.
    /// `"lol,xd"` is upstream's
    /// `BindModelAsync_CorrectlyBindsValidCommaDelimitedStringArrayQuery`; the
    /// double comma mirrors `…EnumArrayQueryWithDoubleCommas`; the rest pin the
    /// binder's own order (`RemoveEmptyEntries` before `Trim`) and its lack of
    /// case folding.
    #[rstest]
    #[case(None, &[])]
    #[case(Some(""), &[])]
    #[case(Some("lol,xd"), &["lol", "xd"])]
    #[case(Some("eng"), &["eng"])]
    #[case(Some("eng,ger"), &["eng", "ger"])]
    #[case(Some("eng,,ger"), &["eng", "ger"])]
    #[case(Some(" eng , ger "), &["eng", "ger"])]
    #[case(Some(" ,ger"), &["", "ger"])]
    #[case(Some("ENG"), &["ENG"])]
    fn csv_strings_bind_like_the_comma_delimited_binder(
        #[case] raw: Option<&str>,
        #[case] expected: &[&str],
    ) {
        assert_eq!(parse_csv_strings(raw), expected);
    }

    /// The first three cases are upstream's `RequestHelpersTests.GetOrderBy_Success`
    /// data; the rest pin the other arms of `GetOrderBy`.
    #[rstest]
    #[case(&[], &[], &[])]
    #[case(
        &[IsFavoriteOrLiked, Random],
        &[],
        &[(IsFavoriteOrLiked, Ascending), (Random, Ascending)]
    )]
    #[case(
        &[SortName, ProductionYear],
        &[Descending],
        &[(SortName, Descending), (ProductionYear, Descending)]
    )]
    #[case(
        &[SortName, ProductionYear, Name],
        &[Descending, Ascending],
        &[(SortName, Descending), (ProductionYear, Ascending), (Name, Descending)]
    )]
    #[case(&[], &[Descending], &[])]
    // Upstream answers 400 here (it indexes past `sortBy`).
    #[case(&[SortName], &[Descending, Ascending], &[(SortName, Descending)])]
    fn order_by_pairs_like_get_order_by(
        #[case] sort_by: &[ItemSortBy],
        #[case] sort_order: &[SortOrder],
        #[case] expected: &[(ItemSortBy, SortOrder)],
    ) {
        assert_eq!(get_order_by(sort_by.to_vec(), sort_order), expected);
    }

    /// The binder trims, ignores case and drops a token it cannot convert, so
    /// a dropped order shifts the later ones down an index, as upstream.
    #[test]
    fn order_by_binds_like_the_comma_delimited_binder() {
        assert_eq!(
            parse_order_by(
                Some(" sortname ,Bogus,,ProductionYear"),
                Some("Nope, DESCENDING")
            ),
            [(SortName, Descending), (ProductionYear, Descending)]
        );
        assert_eq!(parse_order_by(None, Some("Descending")), []);
    }

    #[test]
    fn nullable_enums_bind_like_the_nullable_enum_model_binder() {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        enum Order {
            Ascending,
            Descending,
        }
        #[derive(Debug, serde::Deserialize)]
        struct Q {
            #[serde(default, deserialize_with = "super::nullable_enum")]
            order: Option<Order>,
        }
        impl crate::query::QueryParameters for Q {
            const COLLECTIONS: &'static [(&'static str, char)] = &[];
        }
        let bind = |q: &str| {
            crate::query::Query::<Q>::try_from_uri(&format!("/?{q}").parse().unwrap())
                .map(|crate::query::Query(q)| q.order)
                .expect(q)
        };
        assert_eq!(bind("order=descending"), Some(Order::Descending));
        assert_eq!(bind("order=%20ASCENDING%20"), Some(Order::Ascending));
        assert_eq!(bind("order=1"), Some(Order::Descending));
        // Unconvertible values bind null rather than failing the request.
        assert_eq!(bind("order=Nope"), None);
        assert_eq!(bind("order=9"), None);
        assert_eq!(bind("order="), None);
        assert_eq!(bind(""), None);
    }

    #[test]
    fn nullable_wire_enums_keep_csharp_values() {
        // A wire enum maps numbers by C# value and keeps an undefined one.
        #[derive(Debug, serde::Deserialize)]
        struct W {
            #[serde(default, deserialize_with = "super::nullable_enum")]
            order: Option<SortOrder>,
        }
        impl crate::query::QueryParameters for W {
            const COLLECTIONS: &'static [(&'static str, char)] = &[];
        }
        let wire = |q: &str| {
            crate::query::Query::<W>::try_from_uri(&format!("/?{q}").parse().unwrap())
                .map(|crate::query::Query(q)| q.order)
                .expect(q)
        };
        assert_eq!(wire("order=DESCENDING"), Some(SortOrder::Descending));
        assert_eq!(wire("order=1"), Some(SortOrder::Descending));
        assert_eq!(wire("order=7"), Some(SortOrder::from_json_value(7)));
        assert_eq!(wire("order=Nope"), None);
    }

    /// A NON-nullable wire enum refuses a number no member has, as
    /// `EnumTypeModelBinder` does, quoting every value of the key; a defined
    /// number, a name in any case and a comma list that ORs to a member bind.
    #[test]
    fn non_nullable_wire_enums_refuse_undefined_numbers() {
        #[derive(Debug, serde::Deserialize)]
        struct W {
            #[serde(deserialize_with = "super::defined_enum")]
            order: SortOrder,
        }
        impl crate::query::QueryParameters for W {
            const COLLECTIONS: &'static [(&'static str, char)] = &[];
        }
        let bind = |q: &str| {
            crate::query::Query::<W>::try_from_uri(&format!("/?{q}").parse().unwrap())
                .map(|crate::query::Query(w)| w.order)
        };
        assert_eq!(bind("order=descending").ok(), Some(Descending));
        assert_eq!(bind("order=%201%20").ok(), Some(Descending));
        assert_eq!(bind("order=Ascending,Descending").ok(), Some(Descending));
        for (query, complaint) in [
            ("order=7", "The value '7' is invalid."),
            ("order=-1&ORDER=0", "The value '-1,0' is invalid."),
            ("order=Nope", "The value 'Nope' is not valid."),
        ] {
            assert_eq!(
                bind(query).expect_err(query).to_string(),
                format!("invalid query; order: {complaint}"),
                "{query}"
            );
        }
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct UserIdOnly {
        #[serde(default, deserialize_with = "empty_as_none_uuid")]
        user_id: Option<Uuid>,
    }

    #[test]
    fn empty_user_id_binds_as_absent_like_asp_net() {
        // ASP.NET binds an empty (or whitespace-only) value for a `Guid?` to
        // null, so upstream answers these exactly as it answers a request with
        // no `userId` at all. Measured on the lane-3 pair: every one of these
        // spellings was `200` on Jellyfin 10.11.8 and `400` here.
        for raw in ["", "userId=", "userId=%20", "userId=%20%20"] {
            let bound: UserIdOnly = serde_urlencoded::from_str(raw)
                .unwrap_or_else(|e| panic!("{raw:?} must bind, got {e}"));
            assert_eq!(bound.user_id, None, "{raw:?}");
        }
    }

    #[test]
    fn a_real_user_id_still_binds_and_a_malformed_one_still_fails() {
        let id = Uuid::from_u128(0x1234);
        let bound: UserIdOnly = serde_urlencoded::from_str(&format!("userId={id}")).unwrap();
        assert_eq!(bound.user_id, Some(id));
        // Guid's type converter trims, so a padded id is still that id.
        let padded: UserIdOnly = serde_urlencoded::from_str(&format!("userId=%20{id}%20")).unwrap();
        assert_eq!(padded.user_id, Some(id));
        // A non-empty value that is not a guid stays a bind failure (400).
        assert!(serde_urlencoded::from_str::<UserIdOnly>("userId=not-a-guid").is_err());
    }

    #[test]
    fn csv_enums_lenient_skips_unknown() {
        use super::parse_csv_enums_lenient;
        // A deprecated/unknown token is dropped, the valid ones survive.
        let kinds: Vec<BaseItemKind> = parse_csv_enums_lenient(Some("Movie,BasicSyncInfo,Series"));
        assert_eq!(kinds, vec![BaseItemKind::Movie, BaseItemKind::Series]);
    }

    #[test]
    fn csv_enums_lenient_binds_case_insensitively() {
        use super::parse_csv_enums_lenient;
        use ferrofin_model::entities::VideoType;
        use ferrofin_model::querying::ItemFilter;
        // jellyfin-web's filter dialog literally sends `IsUnPlayed` (sic) and
        // `Bluray`; ASP.NET's `Enum.Parse(…, ignoreCase: true)` binds both.
        let filters: Vec<ItemFilter> = parse_csv_enums_lenient(Some("IsUnPlayed,IsFavorite"));
        assert_eq!(
            filters,
            vec![ItemFilter::IsUnplayed, ItemFilter::IsFavorite]
        );
        let types: Vec<VideoType> = parse_csv_enums_lenient(Some("Bluray,dvd"));
        assert_eq!(types, vec![VideoType::BluRay, VideoType::Dvd]);
        let kinds: Vec<BaseItemKind> = parse_csv_enums_lenient(Some("movie"));
        assert_eq!(kinds, vec![BaseItemKind::Movie]);
        // A number is the C# value (`IsFolder` = 1, `IsResumable` = 7), as
        // `EnumConverter` reads it; one no member has is dropped.
        let filters: Vec<ItemFilter> = parse_csv_enums_lenient(Some("1, 7,6"));
        assert_eq!(filters, vec![ItemFilter::IsFolder, ItemFilter::IsResumable]);
    }

    #[test]
    fn csv_uuids_parse_and_reject() {
        let id = Uuid::from_u128(7);
        let ids = parse_csv_uuids(Some(&format!("{id},{id}"))).expect("valid");
        assert_eq!(ids, vec![id, id]);
        assert!(parse_csv_uuids(Some("not-a-uuid")).is_err());
        // `Guid.Parse`'s formats, not `Uuid::parse_str`'s.
        let ids = parse_csv_uuids(Some(&format!("({id}), {}", id.simple()))).expect("P and N");
        assert_eq!(ids, vec![id, id]);
        assert!(parse_csv_uuids(Some(&format!("urn:uuid:{id}"))).is_err());
    }

    #[test]
    fn pipe_strings_split_and_trim() {
        assert_eq!(
            parse_pipe_strings(Some("Action | Sci-Fi |")),
            vec!["Action".to_owned(), "Sci-Fi".to_owned()]
        );
        let found = parse_pipe_strings(None);
        assert!(found.is_empty(), "{found:?}");
    }

    /// `locationTypes`/`excludeLocationTypes` are the ONLY things that set
    /// `IsVirtualItem` on `GET /Items` (v10.11.8
    /// Jellyfin.Api/Controllers/ItemsController.cs:437-447). Both were unported,
    /// which is why `?includeItemTypes=LiveTvProgram&locationTypes=FileSystem`
    /// returned the whole guide where Jellyfin returns nothing — an airing is
    /// `IsVirtualItem = 1`.
    #[test]
    fn location_types_drive_is_virtual_item() {
        let apply = |loc: Option<&str>, excl: Option<&str>| {
            let mut v = None;
            super::apply_location_types(&mut v, loc, excl);
            v
        };
        // Neither parameter: untouched.
        assert_eq!(apply(None, None), None);
        // `locationTypes=Virtual` asks for virtual items ONLY.
        assert_eq!(apply(Some("Virtual"), None), Some(true));
        // Any other subset asks for non-virtual ones.
        assert_eq!(apply(Some("FileSystem"), None), Some(false));
        assert_eq!(apply(Some("FileSystem,Remote,Offline"), None), Some(false));
        // …but ALL FOUR is no filter at all — the `< 4` guard, which stops the
        // "everything" request collapsing into a virtual-only page.
        assert_eq!(apply(Some("FileSystem,Remote,Virtual,Offline"), None), None);
        // `excludeLocationTypes` only reacts to Virtual.
        assert_eq!(apply(None, Some("Virtual")), Some(false));
        assert_eq!(apply(None, Some("Remote")), None);
        // `locationTypes` is applied SECOND, so it wins over the exclusion —
        // the order upstream evaluates them in.
        assert_eq!(apply(Some("Virtual"), Some("Virtual")), Some(true));
        // Unknown tokens are dropped by the lenient binder, not 400'd.
        assert_eq!(apply(Some("Nonsense"), None), None);
    }
}
