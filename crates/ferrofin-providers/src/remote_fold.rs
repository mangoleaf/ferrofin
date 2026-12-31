//! The remote-provider pass of one item's refresh, shared by the two engines
//! that run it: `ferrofin-core`'s library scan (an item with a file) and
//! [`LocalProviderManager`](crate::LocalProviderManager) (one without: a box
//! set, a person, a virtual season or episode, a by-name item).
//!
//! Port of `ProviderManager.GetMetadataProvidersInternal`'s order
//! ([`provider_order`]) and `MetadataService.ExecuteRemoteProviders`' fold
//! ([`RemoteFold`]), with a plugin's (Tier-1b WASM) metadata source one of
//! the providers: which sources are asked ([`dynamic_sources`]) and how one is
//! asked ([`ask_dynamic`]).

use std::sync::Arc;

use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_model::data::PersonKind;
use ferrofin_traits::providers::{
    DynamicMetadataLookup, DynamicMetadataProvider, DynamicMetadataResult,
};
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;

use crate::container_types::{PersonInfo, add_person};
use crate::library_options::DEFAULT_ORDER;
use crate::metadata_merge::{
    MetadataResult, is_valid_provider_id, matches_preferred_language, merge_data,
    merge_provider_ids,
};

/// What a remote metadata fetch yields for one item: the cast/crew to persist
/// and the external provider ids (`Tmdb`/`Imdb`/`Tvdb`) to write once the row
/// exists. Ids are persisted after `save_items` so id-dependent providers
/// (fanart) can key off them on later passes and re-scans.
#[derive(Debug, Default)]
pub struct RemoteMetadata {
    /// Each remote provider that answered, in the order it ran, with its
    /// `People`: `None` is a null list, `Some` a list (possibly empty). What
    /// a provider yields follows upstream's: TMDB and OMDb only `AddPerson`,
    /// so an answer of theirs that credits nobody is null; the TVDB plugin
    /// `ResetPeople`s, so its answer is always a list. The refresh folds them
    /// into the pass's credits by [`pass_credits`].
    ///
    /// [`pass_credits`]: crate::metadata_merge::pass_credits
    pub credits: Vec<Option<Vec<PeopleEntity>>>,
    /// The ids the answers gathered in `temp`, in the order they ran:
    /// `MergeData`'s provider-id rule with `replaceData = false`
    /// (`MetadataService.cs:1307-1334`) — the first valid id of a name
    /// stays, a later one fills only a missing or unusable one.
    pub provider_ids: Vec<(String, String)>,
    /// A remote provider answered with metadata for the item (upstream's
    /// provider result `HasMetadata`, which sets
    /// `ItemUpdateType.MetadataDownload`, `MetadataService.cs:1011-1024`).
    /// A skipped fetch, a miss or a failure leaves it `false`.
    pub answered: bool,
}

/// One remote provider's answer: upstream's `MetadataResult<T>` from
/// `IRemoteMetadataProvider.GetMetadata` when it `HasMetadata`. Its item is
/// a fresh one (`new TItemType()`) carrying only what the provider
/// supplied, which [`RemoteFold::take`] folds into the pass's `temp`.
#[derive(Debug)]
pub struct RemoteAnswer {
    /// The provider's item.
    pub item: BaseItemEntity,
    /// Its `People`: `None` a null list, `Some` a list (possibly empty).
    pub people: Option<Vec<PeopleEntity>>,
    /// The provider ids it set on its item.
    pub provider_ids: Vec<(String, String)>,
    /// `ResultLanguage`: the language it answered in, `None` when it
    /// reports none.
    pub language: Option<String>,
}

impl RemoteAnswer {
    /// An answer for `row`'s kind with nothing in it yet: the item carries
    /// only the identity, type and path the kind's merge rules and the
    /// placeholder-title check read.
    #[must_use]
    pub fn for_row(row: &BaseItemEntity, language: Option<&str>) -> Self {
        Self {
            item: BaseItemEntity {
                id: row.id.clone(),
                type_: row.type_.clone(),
                path: row.path.clone(),
                ..BaseItemEntity::default()
            },
            people: None,
            provider_ids: Vec::new(),
            language: language.map(str::to_owned),
        }
    }

    /// The answer a shared provider mapping built
    /// ([`crate::season`], [`crate::episode`]), for `row`'s kind: its item carries
    /// the row's identity, type and path, as [`for_row`](Self::for_row)'s.
    #[must_use]
    pub fn of_result(row: &BaseItemEntity, result: MetadataResult, language: Option<&str>) -> Self {
        Self {
            item: BaseItemEntity {
                id: row.id.clone(),
                type_: row.type_.clone(),
                path: row.path.clone(),
                ..result.item
            },
            people: result.people,
            provider_ids: result.provider_ids,
            language: language.map(str::to_owned),
        }
    }
}

/// The order the remote metadata providers of an item's kind run in
/// (`GetMetadataProvidersInternal`, `ProviderManager.cs:523-540`): the
/// admin's `MetadataFetcherOrder` for the kind — the library's, else the
/// server-wide one — then each provider's own `IHasOrder`. Identifying moves
/// the provider the chosen result came from (`prefer`) to the front ("When
/// identifying, run the provider the user picked first so the correct IDs
/// are used", `MetadataService.cs:876-882`, a stable `OrderBy`).
/// `candidates` are `(provider, name, IHasOrder)`, in registration order (the
/// plugins' dynamic sources first, then the built-in providers in
/// [`BUILT_IN_METADATA_FETCHERS`] order), which breaks the remaining ties
/// (LINQ's `OrderBy`/`ThenBy` are stable). A provider with no name — a
/// dynamic source the fetcher lists do not advertise — can be neither ranked
/// nor preferred: it ranks as a provider the order leaves out
/// (`int.MaxValue`). `rank` is the admin order's position of a name
/// ([`metadata_fetcher_rank`]).
///
/// [`BUILT_IN_METADATA_FETCHERS`]: crate::library_options::BUILT_IN_METADATA_FETCHERS
/// [`metadata_fetcher_rank`]: crate::library_options::metadata_fetcher_rank
#[must_use]
pub fn provider_order<S: Copy>(
    candidates: &[(S, Option<&str>, i32)],
    prefer: Option<&str>,
    rank: impl Fn(&str) -> usize,
) -> Vec<S> {
    let mut ranked: Vec<(S, Option<&str>, usize, i32)> = candidates
        .iter()
        .map(|&(source, name, order)| {
            let rank = name.map_or(usize::MAX, &rank);
            (source, name, rank, order)
        })
        .collect();
    ranked.sort_by_key(|&(_, _, rank, order)| (rank, order));
    if let Some(preferred) = prefer {
        ranked.sort_by_key(|&(_, name, _, _)| {
            !name.is_some_and(|name| name.eq_ignore_ascii_case(preferred))
        });
    }
    ranked.into_iter().map(|(source, ..)| source).collect()
}

/// `ExecuteRemoteProviders`' running state (`MetadataService.cs:955-1025`):
/// every answer, in the order the providers ran, folded into the pass's
/// `temp` row and into the lookup info the next provider resolves by.
#[derive(Debug)]
pub struct RemoteFold<'a> {
    /// The lookup info's provider ids (`id.ProviderIds`): the item's own
    /// ids, then every id `temp` gathers (`MergeNewData`).
    pub lookup: Vec<(String, String)>,
    /// What the answers gathered besides the row.
    pub result: RemoteMetadata,
    /// The item's preferred metadata language (`id.MetadataLanguage`).
    preferred_language: &'a str,
    /// `temp`'s overview came from an answer in another language.
    overview_is_fallback: bool,
    /// `temp`'s tagline came from an answer in another language.
    tagline_is_fallback: bool,
}

impl<'a> RemoteFold<'a> {
    /// A fold that starts from the item's own ids.
    #[must_use]
    pub fn new(known_ids: &[(String, String)], preferred_language: &'a str) -> Self {
        Self {
            lookup: known_ids.to_vec(),
            result: RemoteMetadata::default(),
            preferred_language,
            overview_is_fallback: false,
            tagline_is_fallback: false,
        }
    }

    /// Folds one answer into `temp` as `ExecuteRemoteProviders` does
    /// (`MetadataService.cs:977-1006`):
    ///
    /// - an answer in the preferred language with an overview (tagline)
    ///   drops one an earlier answer in another language supplied; one in
    ///   another language marks the overview (tagline) it is the first to
    ///   supply as a fallback (`:981-998`);
    /// - `MergeData(result, temp, [], false, false)` (`:1003`): a field is
    ///   taken only where `temp` is still empty, and the lists that union
    ///   union ([`merge_data`]);
    /// - its `People` join the answers [`pass_credits`] folds, its ids
    ///   `temp`'s by the same rule, and `temp`'s ids fill the lookup info
    ///   the next provider resolves by (`MergeNewData`, `:1004`,
    ///   `:1079-1100`).
    ///
    /// [`pass_credits`]: crate::metadata_merge::pass_credits
    pub fn take(&mut self, temp: &mut BaseItemEntity, answer: RemoteAnswer) {
        let empty = |value: Option<&str>| value.is_none_or(str::is_empty);
        if matches_preferred_language(answer.language.as_deref(), self.preferred_language) {
            if self.overview_is_fallback && !empty(answer.item.overview.as_deref()) {
                temp.overview = None;
                self.overview_is_fallback = false;
            }
            if self.tagline_is_fallback && !empty(answer.item.tagline.as_deref()) {
                temp.tagline = None;
                self.tagline_is_fallback = false;
            }
        } else {
            self.overview_is_fallback |=
                empty(temp.overview.as_deref()) && !empty(answer.item.overview.as_deref());
            self.tagline_is_fallback |=
                empty(temp.tagline.as_deref()) && !empty(answer.item.tagline.as_deref());
        }
        let mut target = MetadataResult::of(std::mem::take(temp));
        merge_data(
            &MetadataResult::of(answer.item),
            &mut target,
            &[],
            false,
            false,
        );
        *temp = target.item;
        self.result.provider_ids =
            merge_provider_ids(&answer.provider_ids, &self.result.provider_ids, false);
        fill_ids(&mut self.lookup, &self.result.provider_ids);
        self.result.credits.push(answer.people);
        self.result.answered = true;
    }
}

/// A provider id of `name` in `ids`, when valid for its provider
/// (`MusicBrainzId` in `AlbumInfoExtensions.cs:87-88`).
#[must_use]
pub fn valid_id(ids: &[(String, String)], name: &str) -> Option<String> {
    ids.iter()
        .find(|(key, value)| {
            equals_ordinal_ignore_case(key, name) && is_valid_provider_id(key, value)
        })
        .map(|(_, value)| value.trim().to_owned())
}

/// Sets each valid id of `ids` on `target` that holds no valid id of its
/// name yet: `MergeData`'s provider-id rule with `replaceData = false`
/// (`MetadataService.cs:1307-1328`) — how `ExecuteRemoteProviders` gathers
/// its providers' answers in `temp` — and `MergeNewData`'s (`:1079-1100`),
/// how it hands them to the next provider's lookup info.
pub fn fill_ids(target: &mut Vec<(String, String)>, ids: &[(String, String)]) {
    for (key, value) in ids {
        if is_valid_provider_id(key, value) && valid_id(target, key).is_none() {
            // The `OrdinalIgnoreCase` dictionary: an unusable id already there
            // keeps its spelling and takes the value.
            match target
                .iter_mut()
                .find(|(k, _)| equals_ordinal_ignore_case(k, key))
            {
                Some(existing) => existing.1.clone_from(value),
                None => target.push((key.clone(), value.clone())),
            }
        }
    }
}

/// A dynamic (Tier-1b WASM plugin) provider's answer for `row`, as the
/// provider's own fresh item (`new TItemType()` carrying only what it
/// supplied), for [`RemoteFold::take`] to fold like a built-in provider's.
/// A plugin reports no `ResultLanguage` ("a provider that doesn't report a
/// language cannot be judged, assume it honored the request"). It credits
/// people with `MetadataResult.AddPerson`, as TheMovieDb's providers do, so
/// one that credits nobody leaves `People` null. Blank strings and lists
/// supply nothing.
#[must_use]
pub fn dynamic_answer(row: &BaseItemEntity, result: DynamicMetadataResult) -> RemoteAnswer {
    let text = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
    let list = |values: &[String]| (!values.is_empty()).then(|| values.join("|"));
    let mut answer = RemoteAnswer::for_row(row, None);
    let item = &mut answer.item;
    item.name = text(result.name);
    item.original_title = text(result.original_title);
    item.forced_sort_name = text(result.sort_name);
    item.premiere_date = result.premiere_date;
    item.end_date = result.end_date;
    item.critic_rating = ferrofin_util::finite::finite_or_none(result.critic_rating);
    item.overview = text(result.overview);
    item.production_year = result.production_year.map(i64::from);
    // The fresh item's `CommunityRating` setter runs `FiniteOrNull`.
    item.community_rating = ferrofin_util::finite::finite_or_none(result.community_rating);
    item.genres = list(&result.genres);
    item.tagline = text(result.tagline);
    item.studios = list(&result.studios);
    item.tags = list(&result.tags);
    item.official_rating = text(result.official_rating);
    answer.provider_ids = result.provider_ids;
    let mut people = Vec::new();
    for credited in result.people {
        let mut person = PersonInfo {
            role: credited.role,
            type_: PersonKind::from_stored(&credited.kind),
            image_url: text(credited.image_url),
            image_from_plugin: true,
            ..PersonInfo::new(credited.name)
        };
        for (provider, id) in &credited.provider_ids {
            person.set_provider_id(provider, id);
        }
        add_person(&mut people, person);
    }
    answer.people = (!people.is_empty()).then(|| people.into_iter().map(Into::into).collect());
    answer
}

/// The dynamic (Tier-1b WASM plugin) metadata sources an item's refresh asks,
/// as `(index, advertised name, IHasOrder)` in registration order: a named
/// source (`provider-info`) only where `enabled` says the item's library, else
/// the server-wide options, enables it (`CanRefreshMetadata`), the others
/// always, and without a name, so the saved order cannot rank them
/// ([`provider_order`]). Each takes [`DEFAULT_ORDER`], the `IHasOrder`
/// `/Libraries/AvailableOptions` lists a plugin by too
/// ([`library_options_info`]): one table.
///
/// [`library_options_info`]: crate::library_options::library_options_info
pub fn dynamic_sources(
    providers: &[Arc<dyn DynamicMetadataProvider>],
    enabled: impl Fn(&str) -> bool,
) -> Vec<(usize, Option<&str>, i32)> {
    providers
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.library_gated() || enabled(p.name()))
        .map(|(index, p)| (index, p.library_gated().then(|| p.name()), DEFAULT_ORDER))
        .collect()
}

/// Asks `provider`, a dynamic (Tier-1b WASM plugin) metadata source, about
/// `request`, returning its answer as a remote provider's answer for `row`
/// ([`dynamic_answer`]).
///
/// A source that errors is a provider that failed, not one that found
/// nothing: the failure is counted (the refresh is then not recorded as
/// complete, so the next one asks again — [`count_request_failures`]),
/// logged, and the fold runs on without it.
///
/// [`count_request_failures`]: crate::rate_limit::count_request_failures
pub async fn ask_dynamic(
    provider: &dyn DynamicMetadataProvider,
    request: &DynamicMetadataLookup,
    row: &BaseItemEntity,
) -> Option<RemoteAnswer> {
    match provider.lookup(request).await {
        Ok(Some(result)) => Some(dynamic_answer(row, result)),
        Ok(None) => None,
        Err(err) => {
            crate::rate_limit::note_request_failure();
            tracing::warn!(
                provider = provider.name(),
                item_id = %request.item_id,
                %err,
                "dynamic metadata provider failed; continuing"
            );
            None
        }
    }
}
