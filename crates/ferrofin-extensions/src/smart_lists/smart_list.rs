// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! One list's evaluation: upstream's `Core/SmartList.cs` without the order
//! factory and the sort helpers ([`super::orders`]) or the field
//! requirements ([`super::fields`]).
//!
//! [`SmartList::from_playlist`] and [`SmartList::from_collection`] read a
//! saved list (`InitializeFromDto`, `ResolveDefaultOrder`), and
//! [`SmartList::filter_playlist_items`] runs the pipeline over a pool of
//! candidate items for one user (`FilterPlaylistItems`):
//!
//! 1. the list's own playlist or collection leaves the pool, and with
//!    *match by members* the container candidates are set aside;
//! 2. the rules compile, the database prefilters shrink the expensive
//!    phases' input ([`CandidateSetBuilder`]), and the pool is evaluated in
//!    chunks: cheap rules first, then the operands with the expensive data
//!    for the survivors (`ProcessItemChunk`, `ProcessItemsSimple`), each
//!    alternate version of a video checked too when the list asks for it;
//! 3. container candidates match through their members, matched
//!    collections pull in their nested collections, series expand into
//!    their episodes for `Collections` rules, a random group can be picked,
//!    and matches can be replaced by the collections holding them;
//! 4. the per-rule-group limits, the sort ([`orders::apply_multiple_orders`])
//!    and the count and runtime limits ([`orders::apply_limits`]).
//!
//! Every read goes through the [`RefreshCache`] (and so through
//! [`CatalogServices`]); the sort reads its [`orders::SortCache`] from it.
//!
//! Upstream caches compiled rule sets in a static dictionary keyed by a hash
//! of the rules and the default user. Compilation is a pure function of
//! those two inputs, so compiling once per [`SmartList::filter_playlist_items`]
//! call gives the same rules; the cache only saves the recompilation between
//! refreshes.
//!
//! Open work items, each marked `TODO(smart-lists)` where it hooks in:
//! - `SimilarTo` scoring (the per-group reference metadata, the similarity
//!   scores and the similarity order); until then the rules are evaluated
//!   without `SimilarTo` (a group of only `SimilarTo` rules matches nothing),
//!   which is why a playlist or collection refresh refuses a list with a
//!   `SimilarTo` rule and leaves it unchanged, and a list whose default
//!   order would resolve to the similarity order keeps no order;
//! - the external lists: the per-refresh external-list scope,
//!   `DedupExternalMusicListMatches`, and the external-list order a list
//!   with `ExternalList` rules resolves its default order to;
//! - the round-robin orders' position preparation and their collection
//!   group keys;
//! - the rule-block order's group mappings (the mappings themselves are
//!   recorded, see [`SmartList::item_group_mappings`]).

mod containers;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserManager;
use ferrofin_traits::smart_lists::CatalogContainer;
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::string_extensions::{equals_ordinal_ignore_case, ordinal_ignore_case_key};
use indexmap::IndexMap;
use rand::RngExt as _;
use uuid::Uuid;

use super::engine::{self, CompiledRule};
use super::factory::{
    self, CatalogServices, ExtractionGroup, ExtractionOptions, FactoryError, ListOrigin,
    RefreshCache, SortNeeds,
};
use super::fields::{self, FieldRequirements};
use super::model::{
    self, Expression, ExpressionSet, RandomGroupSelectionDto, SmartCollectionDto, SmartListCommon,
    SmartPlaylistDto, SortOption, SortOrder,
};
use super::name_formatter::NameAffixes;
use super::operand::Operand;
use super::orders::{self, Order, OrderError, OrderKind, SortCache, SortContext};
use super::prefilters::{
    CandidateSetBuilder, PrefilterContext, is_parent_aware_favorite_expression,
    is_parent_aware_list_expression,
};

#[cfg(test)]
mod tests;

/// The chunk size when the configuration's `ProcessingBatchSize` is not
/// positive (upstream's default).
pub const DEFAULT_PROCESSING_BATCH_SIZE: i32 = 300;

/// The comparison fields of a `SimilarTo` rule when the list names none
/// (`OperandFactory.DefaultSimilarityComparisonFields`).
pub const DEFAULT_SIMILARITY_COMPARISON_FIELDS: &[&str] = &["Genre", "Tags"];

/// Why a list could not be evaluated.
#[derive(Debug, thiserror::Error)]
pub enum SmartListError {
    /// The saved list has no id (upstream's constructor throws
    /// `ArgumentException`).
    #[error("the smart list has no id")]
    MissingId,
    /// The user the list is evaluated for does not exist.
    #[error("user {0} not found")]
    UserNotFound(String),
    /// The library could not be read.
    #[error(transparent)]
    Service(#[from] ServiceError),
}

impl From<FactoryError> for SmartListError {
    fn from(error: FactoryError) -> Self {
        match error {
            FactoryError::UserNotFound(user) => Self::UserNotFound(user),
            FactoryError::Service(error) => Self::Service(error),
        }
    }
}

/// What an evaluation reads beside the list: the managers, the prefilters'
/// queries and the plugin configuration's batch size.
#[derive(Clone)]
pub struct EvaluationContext {
    /// The managers the refresh cache reads through.
    pub services: CatalogServices,
    /// The prefilters' queries and the name affixes. The user, the media
    /// types, the pool and the series-name dump are filled per evaluation.
    pub prefilter: PrefilterContext,
    /// `PluginConfiguration.ProcessingBatchSize`: how many items one chunk
    /// evaluates; not positive means [`DEFAULT_PROCESSING_BATCH_SIZE`].
    pub processing_batch_size: i32,
}

/// One saved list, ready to evaluate: upstream's `SmartList`.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct SmartList {
    /// The list's id.
    pub id: String,
    /// The list's name.
    pub name: String,
    /// The list's file name (`{id}.json` when the saved list names none).
    pub file_name: String,
    /// The list itself, kept out of its own results.
    pub origin: ListOrigin,
    /// The saved owner (the legacy single-user field); nil when unset.
    pub user_id: Uuid,
    /// The sorts, in cascade order.
    pub orders: Vec<Order>,
    /// The saved sort options the orders came from; none for a legacy
    /// single order.
    pub sort_options: Option<Vec<SortOption>>,
    /// The media types the list holds.
    pub media_types: Vec<String>,
    /// How deep nested collections are followed (0 to 10).
    pub collection_search_depth: i32,
    /// Containers match when one of their members passes the rules.
    pub match_by_members: bool,
    /// A video also matches when one of its alternate versions does.
    pub match_alternate_versions: bool,
    /// Matches are replaced by the collections directly holding them.
    pub group_into_collections: bool,
    /// The rule groups (OR between groups, AND within one).
    pub expression_sets: Vec<ExpressionSet>,
    /// The item count limit; 0 for none.
    pub max_items: i32,
    /// The runtime limit in minutes; 0 for none.
    pub max_play_time_minutes: i32,
    /// Keep only one random group of the matches.
    pub random_group_selection: Option<RandomGroupSelectionDto>,
    /// The fields a `SimilarTo` rule compares.
    pub similarity_comparison_fields: Option<Vec<String>>,
    /// Record the rule groups each match came from, whatever the limits and
    /// orders need (`TrackRuleGroups`).
    pub track_rule_groups: bool,
    /// The saved orders that are not ported yet, by name; each stands as a
    /// `NoOrder` in [`Self::orders`].
    unported_orders: Vec<String>,
    /// Item → the rule groups it matched (`ItemGroupMappings`).
    item_group_mappings: HashMap<Uuid, Vec<usize>>,
    /// The pool's videos that have alternate versions to check.
    multi_version_ids: HashSet<Uuid>,
    /// How an alternate version's operand is built; none when versions are
    /// not checked.
    version_options: Option<ExtractionOptions>,
}

/// One evaluation's shared state: what `FilterPlaylistItems` computes once
/// and hands to every step.
struct Run<'a> {
    cx: &'a EvaluationContext,
    user: Uuid,
    entity: Arc<UserEntity>,
    requirements: FieldRequirements,
    /// The full extraction (`MediaTypeExtractionOptions.FromRequirements`).
    options: ExtractionOptions,
    rules: Vec<Vec<CompiledRule>>,
    has_any_rules: bool,
    has_non_expensive_rules: bool,
    batch_size: usize,
}

impl Run<'_> {
    fn services(&self) -> &CatalogServices {
        &self.cx.services
    }
}

/// `a & b` over the groups.
fn intersect(a: ExtractionGroup, b: ExtractionGroup) -> ExtractionGroup {
    a.without(a.without(b))
}

/// `IsNonExpensiveExpression`: a rule phase 1 can evaluate.
fn is_non_expensive_expression(expression: &Expression) -> bool {
    !fields::is_expensive_field(expression.member())
        && !is_parent_aware_list_expression(expression)
        && !is_parent_aware_favorite_expression(expression)
}

/// Every rule of the sets, in order.
fn all_expressions(sets: &[ExpressionSet]) -> impl Iterator<Item = &Expression> {
    sets.iter().flat_map(|set| set.expressions.iter().flatten())
}

fn row_uuid(row: &BaseItemEntity) -> Option<Uuid> {
    Uuid::parse_str(&row.id).ok()
}

/// `Guid.TryParse`, the empty GUID left out.
fn parse_list_guid(value: Option<&str>) -> Option<Uuid> {
    value.and_then(parse_dotnet_guid).filter(|id| !id.is_nil())
}

/// Every Jellyfin playlist that is this list: the legacy single one and one
/// per user (`CollectJellyfinPlaylistIds`).
fn jellyfin_playlist_ids(dto: &SmartPlaylistDto) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = parse_list_guid(dto.jellyfin_playlist_id.as_deref())
        .into_iter()
        .collect();
    ids.extend(
        dto.user_playlists
            .iter()
            .flatten()
            .filter_map(|mapping| parse_list_guid(mapping.jellyfin_playlist_id.as_deref())),
    );
    ids
}

/// The first `Collections` or `Name` rule's search depth, clamped to 0..10
/// (`ExtractCollectionSearchDepthFromExpressions`).
fn collection_search_depth_of(sets: Option<&[ExpressionSet]>) -> Option<i32> {
    all_expressions(sets.unwrap_or_default())
        .find(|e| {
            e.collection_search_depth.is_some() && matches!(e.member(), "Collections" | "Name")
        })
        .and_then(|e| e.collection_search_depth)
        .map(|depth| depth.clamp(0, factory::MAX_COLLECTION_DEPTH))
}

/// The user set the all-users orders aggregate over: every user on the
/// server, or the current user alone when they cannot be read
/// (`ResolveAllServerUsers`).
pub(crate) fn resolve_all_server_users(
    users: Result<Vec<UserEntity>, ServiceError>,
    current: Uuid,
    list: &str,
) -> Vec<Uuid> {
    match users {
        Ok(users) if !users.is_empty() => {
            return users
                .iter()
                .filter_map(|user| parse_dotnet_guid(&user.id))
                .collect();
        }
        Ok(_) => {}
        Err(error) => {
            tracing::debug!(error = %error, "smart lists: the server's users could not be read");
        }
    }
    tracing::warn!(
        list,
        user_id = %current,
        "smart lists: an all-users sort could not resolve the server's users; it ranks by this user's playback only"
    );
    vec![current]
}

/// The values a random group selection groups by
/// (`GetRandomGroupKeys`): trimmed, blank ones left out, each once
/// whatever its case.
fn random_group_keys(operand: &Operand, group_by: &str) -> Vec<String> {
    let values: Vec<&str> = match group_by {
        "Artists" => operand.artists.iter().map(String::as_str).collect(),
        "AlbumArtists" => operand.album_artists.iter().map(String::as_str).collect(),
        "Album" => vec![operand.album.as_str()],
        "SeriesName" => vec![operand.series_name.as_str()],
        "Genres" => operand.genres.iter().map(String::as_str).collect(),
        "Studios" => operand.studios.iter().map(String::as_str).collect(),
        "Tags" => operand.tags.iter().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| !value.trim().is_empty())
        .map(str::trim)
        .filter(|value| seen.insert(ordinal_ignore_case_key(value)))
        .map(str::to_owned)
        .collect()
}

/// What an order (and a child-aggregating order's inner one) reads beyond
/// the rows.
fn add_sort_needs(order: &Order, needs: &mut SortNeeds) {
    match &order.kind {
        OrderKind::SeriesName | OrderKind::SeriesNameIgnoreArticles => needs.series_names = true,
        OrderKind::Resolution => needs.streams = true,
        OrderKind::PlayCount
        | OrderKind::PlayCountTotal
        | OrderKind::LastPlayed
        | OrderKind::LastPlayedTotal => needs.user_data = true,
        OrderKind::LastEpisodeAirDate => needs.last_episode_air_dates = true,
        OrderKind::ChildAggregating(child) => {
            needs.container_depth = needs.container_depth.max(child.recursion_depth);
            add_sort_needs(&child.inner, needs);
        }
        _ => {}
    }
}

impl SmartList {
    /// A smart playlist (`new SmartList(SmartPlaylistDto)`).
    ///
    /// # Errors
    /// [`SmartListError::MissingId`] when the list has no id.
    pub fn from_playlist(dto: &SmartPlaylistDto) -> Result<Self, SmartListError> {
        let id = dto.common.id.clone().ok_or(SmartListError::MissingId)?;
        let origin = ListOrigin::new(id.clone(), jellyfin_playlist_ids(dto));
        Ok(Self::from_common(&dto.common, id, origin))
    }

    /// A smart collection (`new SmartList(SmartCollectionDto)`); its owner
    /// is the user its rules read.
    ///
    /// # Errors
    /// [`SmartListError::MissingId`] when the list has no id.
    pub fn from_collection(dto: &SmartCollectionDto) -> Result<Self, SmartListError> {
        let id = dto.common.id.clone().ok_or(SmartListError::MissingId)?;
        let origin = ListOrigin::new(
            id.clone(),
            parse_list_guid(dto.jellyfin_collection_id.as_deref()),
        );
        Ok(Self::from_common(&dto.common, id, origin))
    }

    /// `InitializeFromDto`, then `ResolveDefaultOrder`.
    fn from_common(common: &SmartListCommon, id: String, origin: ListOrigin) -> Self {
        let mut list = Self {
            file_name: common
                .file_name
                .clone()
                .unwrap_or_else(|| format!("{id}.json")),
            id,
            name: common.name.clone(),
            origin,
            user_id: common
                .user_id
                .as_deref()
                .and_then(parse_dotnet_guid)
                .unwrap_or_default(),
            orders: Vec::new(),
            sort_options: None,
            media_types: common.media_types.clone(),
            collection_search_depth: 0,
            match_by_members: common.match_by_members,
            match_alternate_versions: common.match_alternate_versions,
            group_into_collections: common.group_into_collections,
            // `Engine.FixRuleSets` returns the sets unchanged.
            expression_sets: common.expression_sets.clone().unwrap_or_default(),
            max_items: common.max_items.unwrap_or(0),
            max_play_time_minutes: common.max_play_time_minutes.unwrap_or(0),
            random_group_selection: common.random_group_selection.clone(),
            similarity_comparison_fields: common.similarity_comparison_fields.clone(),
            track_rule_groups: false,
            unported_orders: Vec::new(),
            item_group_mappings: HashMap::new(),
            multi_version_ids: HashSet::new(),
            version_options: None,
        };
        let order = common.order.as_ref();
        if let Some(options) = order
            .and_then(|o| o.sort_options.as_ref())
            .filter(|o| !o.is_empty())
        {
            list.sort_options = Some(options.clone());
            list.orders = options
                .iter()
                .map(|option| {
                    let name = if orders::is_directionless(Some(&option.sort_by)) {
                        option.sort_by.clone()
                    } else {
                        format!("{} {}", option.sort_by, option.sort_order.name())
                    };
                    // TODO(smart-lists): a round-robin order takes the sort
                    // option's GroupByField, WithinGroupOrder and
                    // AirBlockWindowDays here, once the round-robin orders
                    // are ported.
                    list.order_named(&name)
                })
                .collect();
        } else if let Some(name) = order
            .and_then(|o| o.name.as_deref())
            .filter(|n| !n.is_empty())
        {
            list.orders = vec![list.order_named(name)];
        } else {
            list.orders = vec![Order::new(OrderKind::NoOrder, false)];
        }
        list.collection_search_depth =
            collection_search_depth_of(common.expression_sets.as_deref()).unwrap_or(0);
        list.resolve_default_order();
        list
    }

    /// `OrderFactory.CreateOrder`; an order not ported yet stands as
    /// `NoOrder` and is remembered by name.
    fn order_named(&mut self, name: &str) -> Order {
        match orders::create_order(Some(name)) {
            Ok(order) => order,
            Err(OrderError::NotYetPorted(name)) => {
                self.unported_orders.push(name);
                Order::new(OrderKind::NoOrder, false)
            }
        }
    }

    /// A lone `NoOrder` (the "Default" sort) becomes the external-list
    /// order for `ExternalList` rules, the similarity order for `SimilarTo`
    /// rules, and Name ascending otherwise (`ResolveDefaultOrder`).
    fn resolve_default_order(&mut self) {
        if !self.unported_orders.is_empty()
            || !matches!(self.orders.as_slice(), [order] if order.kind == OrderKind::NoOrder)
        {
            return;
        }
        let option = |sort_by: &str, sort_order: SortOrder| SortOption {
            sort_by: sort_by.to_owned(),
            sort_order,
            group_by_field: None,
            within_group_order: None,
            air_block_window_days: None,
        };
        let has =
            |member: &str| all_expressions(&self.expression_sets).any(|e| e.member() == member);
        if has("ExternalList") {
            // TODO(smart-lists): `ExternalListOrder` once the external lists
            // are ported; until then the list keeps no order.
            self.unported_orders
                .push("External List Order Ascending".to_owned());
            self.sort_options = Some(vec![option("External List Order", SortOrder::Ascending)]);
            return;
        }
        if has("SimilarTo") {
            // TODO(smart-lists): `SimilarityOrder` once SimilarTo scoring is
            // ported; until then the list keeps no order.
            self.unported_orders
                .push("Similarity Descending".to_owned());
            self.sort_options = Some(vec![option("Similarity", SortOrder::Descending)]);
            return;
        }
        self.orders = vec![Order::new(OrderKind::Name, false)];
        self.sort_options = Some(vec![option("Name", SortOrder::Ascending)]);
    }

    /// The rule groups each match of the last evaluation came from, when
    /// they were tracked (`ItemGroupMappings`).
    #[must_use]
    pub fn item_group_mappings(&self) -> &HashMap<Uuid, Vec<usize>> {
        &self.item_group_mappings
    }

    /// The saved orders that are not ported yet, by name.
    #[must_use]
    pub fn unported_orders(&self) -> &[String] {
        &self.unported_orders
    }

    fn has_per_group_limits(&self) -> bool {
        self.expression_sets
            .iter()
            .any(|set| set.max_items.is_some_and(|max| max > 0))
    }

    fn uses_rule_block_ordering(&self) -> bool {
        self.unported_orders
            .iter()
            .any(|name| name.starts_with("Rule Block Order"))
    }

    fn needs_group_tracking(&self) -> bool {
        self.track_rule_groups || self.has_per_group_limits() || self.uses_rule_block_ordering()
    }

    fn has_random_group_selection(&self) -> bool {
        self.random_group_selection.as_ref().is_some_and(|s| {
            s.enabled
                && s.group_by.as_deref().is_some_and(|g| !g.trim().is_empty())
                && RandomGroupSelectionDto::is_supported_group_by_field(s.group_by.as_deref())
        })
    }

    fn has_collections_rules(&self) -> bool {
        all_expressions(&self.expression_sets).any(|e| e.member() == "Collections")
    }

    /// Episodes are listed and a `Collections` rule expands series
    /// (`ShouldExpandEpisodesForCollections`).
    fn should_expand_episodes_for_collections(&self) -> bool {
        self.media_types.iter().any(|t| t == "Episode")
            && all_expressions(&self.expression_sets).any(|e| {
                e.member() == "Collections" && e.include_episodes_within_series == Some(true)
            })
    }

    /// `MediaTypeExtractionOptions.FromRequirements(requirements, Origin,
    /// CollectionSearchDepth)`.
    fn extraction_options(&self, requirements: &FieldRequirements) -> ExtractionOptions {
        ExtractionOptions {
            required_groups: requirements.required_groups,
            include_unwatched_series: requirements.include_unwatched_series,
            additional_user_ids: requirements.additional_user_ids.clone(),
            origin: Some(self.origin.clone()),
            collection_recursion_depth: self.collection_search_depth,
        }
    }

    /// The compiled rules, one list per rule group: `SimilarTo` rules and
    /// rules that do not compile are left out (`CompileRuleSets`).
    fn compile_rule_sets(
        &self,
        default_user_id: &str,
        affixes: &Arc<NameAffixes>,
    ) -> Vec<Vec<CompiledRule>> {
        self.expression_sets
            .iter()
            .enumerate()
            .map(|(set_index, set)| {
                let mut compiled = Vec::new();
                for (rule_index, expression) in set.expressions.iter().flatten().enumerate() {
                    if expression.member() == "SimilarTo" {
                        continue;
                    }
                    match engine::compile_rule(expression, default_user_id, affixes) {
                        Ok(rule) => compiled.push(rule),
                        Err(error) => tracing::warn!(
                            list = %self.name,
                            set_index,
                            rule_index,
                            field = expression.member(),
                            error = %error,
                            "smart lists: a rule does not compile; it is left out"
                        ),
                    }
                }
                compiled
            })
            .collect()
    }

    /// The indices of the rule groups the operand passes; a group without
    /// compiled rules is skipped (`GetMatchingGroupIndices`).
    fn matching_group_indices(&self, rules: &[Vec<CompiledRule>], operand: &Operand) -> Vec<usize> {
        // TODO(smart-lists): a group with SimilarTo rules also checks its
        // reference metadata (`CalculateSimilarityScore`) after its rules,
        // and an empty group with reference metadata is not skipped.
        (0..self.expression_sets.len().min(rules.len()))
            .filter(|index| {
                let group = &rules[*index];
                !group.is_empty()
                    && group
                        .iter()
                        .all(|rule| rule.matches(operand).unwrap_or(false))
            })
            .collect()
    }

    /// Whether any rule group passes (`EvaluateLogicGroups`).
    fn evaluate_logic_groups(&self, rules: &[Vec<CompiledRule>], operand: &Operand) -> bool {
        (0..self.expression_sets.len().min(rules.len())).any(|index| {
            let group = &rules[index];
            !group.is_empty()
                && group
                    .iter()
                    .all(|rule| rule.matches(operand).unwrap_or(false))
        })
    }

    /// Whether `item` has alternate versions the rules check
    /// (`HasAlternateVersionsToCheck`).
    fn has_alternate_versions_to_check(&self, item: Uuid) -> bool {
        self.version_options.is_some() && self.multi_version_ids.contains(&item)
    }

    /// Sets up the alternate-version check: finds the pool's videos with
    /// alternate versions and how a version's operand is built (its version
    /// fields only). Only when a rule reads a version field, or `SimilarTo`
    /// compares audio languages (`PrepareAlternateVersionMatching`). On a
    /// read failure only primary versions are checked.
    pub(crate) async fn prepare_alternate_version_matching(
        &mut self,
        items: &[Uuid],
        cache: &mut RefreshCache,
        services: &CatalogServices,
        requirements: &FieldRequirements,
        similarity_comparison_fields: &[String],
    ) {
        let uses_version_field = all_expressions(&self.expression_sets)
            .any(|e| fields::VERSION_FIELDS.contains(&e.member()))
            || (requirements
                .required_groups
                .contains(ExtractionGroup::SIMILAR_TO)
                && similarity_comparison_fields
                    .iter()
                    .any(|f| equals_ordinal_ignore_case(f, "Audio Languages")));
        if !uses_version_field {
            return;
        }
        let videos: Vec<Uuid> = items
            .iter()
            .copied()
            .filter(|id| factory::is_video(cache.kind_of(*id)))
            .collect();
        let versions = match cache.alternate_versions(services, &videos).await {
            Ok(versions) => versions,
            Err(error) => {
                tracing::warn!(
                    list = %self.name,
                    error = %error,
                    "smart lists: alternate versions could not be read; only primary versions are checked"
                );
                return;
            }
        };
        self.multi_version_ids = versions.into_keys().collect();
        tracing::debug!(
            list = %self.name,
            count = self.multi_version_ids.len(),
            "smart lists: items with alternate versions"
        );
        if self.multi_version_ids.is_empty() {
            return;
        }
        let mut options = self.extraction_options(requirements);
        options.required_groups =
            intersect(options.required_groups, fields::VERSION_EXTRACTION_GROUPS);
        self.version_options = Some(options);
    }

    /// The operands of `item`'s alternate versions the user sees: the
    /// item's operand with each version's version fields
    /// (`GetVersionOperands` after the item's own). A failed read checks
    /// the primary version only.
    async fn alternate_version_operands(
        &self,
        item: Uuid,
        operand: &Operand,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Vec<Operand> {
        let Some(options) = &self.version_options else {
            return Vec::new();
        };
        if !self.has_alternate_versions_to_check(item) || !factory::is_video(cache.kind_of(item)) {
            return Vec::new();
        }
        let read = async {
            let versions = cache
                .alternate_versions(run.services(), &[item])
                .await?
                .remove(&item)
                .unwrap_or_default();
            let visible: HashSet<Uuid> = run
                .services()
                .library
                .visible_ids(&versions, &run.entity)
                .await?
                .into_iter()
                .collect();
            let versions: Vec<Uuid> = versions
                .into_iter()
                .filter(|v| *v != item && visible.contains(v))
                .collect();
            cache
                .prepare(run.services(), &versions, run.user, options)
                .await?;
            Ok::<_, FactoryError>(versions)
        };
        match read.await {
            Ok(versions) => versions
                .into_iter()
                .filter_map(|version| cache.operand(version, run.user, options))
                .map(|version| operand.with_version_fields(&version))
                .collect(),
            Err(error) => {
                tracing::debug!(
                    item_id = %item,
                    error = %error,
                    "smart lists: alternate versions could not be read; only the primary version is checked"
                );
                Vec::new()
            }
        }
    }

    /// Checks an item, and with alternate versions on each of its versions,
    /// against the rules and records the rule groups it matched when they
    /// are tracked (`MatchAndRecord`).
    async fn match_and_record(
        &mut self,
        item: Uuid,
        operand: &Operand,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> bool {
        if !run.has_any_rules {
            return true;
        }
        if self.needs_group_tracking() {
            let mut matched: Option<Vec<usize>> = None;
            let mut record = |groups: Vec<usize>| {
                if groups.is_empty() {
                    return;
                }
                matched = Some(match matched.take() {
                    None => groups,
                    Some(mut previous) => {
                        previous.extend(groups);
                        previous.sort_unstable();
                        previous.dedup();
                        previous
                    }
                });
            };
            record(self.matching_group_indices(&run.rules, operand));
            for version in self
                .alternate_version_operands(item, operand, run, cache)
                .await
            {
                record(self.matching_group_indices(&run.rules, &version));
            }
            return match matched {
                Some(groups) => {
                    self.item_group_mappings.insert(item, groups);
                    true
                }
                None => false,
            };
        }
        // Without similarity scores the first matching version settles it.
        if self.evaluate_logic_groups(&run.rules, operand) {
            return true;
        }
        self.alternate_version_operands(item, operand, run, cache)
            .await
            .iter()
            .any(|version| self.evaluate_logic_groups(&run.rules, version))
    }

    /// Evaluates an episode; one expanded from a series that matched a
    /// `Collections` rule skips the `Collections` rules. With
    /// `matching_groups`, every group is evaluated and the passing ones
    /// recorded; with the parent series' operand too, only the groups whose
    /// skipped `Collections` rules the series passes are kept
    /// (`EvaluateLogicGroupsForEpisode`).
    fn evaluate_logic_groups_for_episode(
        &self,
        rules: &[Vec<CompiledRule>],
        operand: &Operand,
        from_series_expansion: bool,
        mut matching_groups: Option<&mut Vec<usize>>,
        parent_series_operand: Option<&Operand>,
    ) -> bool {
        let mut series_groups: Option<Vec<usize>> =
            (matching_groups.is_some() && parent_series_operand.is_some()).then(Vec::new);
        'groups: for (index, group) in self.expression_sets.iter().enumerate().take(rules.len()) {
            let group_rules = &rules[index];
            let Some(expressions) = &group.expressions else {
                continue;
            };
            if group_rules.is_empty() {
                continue;
            }
            let mut group_matches = true;
            let mut series_passes_collections = true;
            let mut compiled_index = 0;
            for expression in expressions {
                // TODO(smart-lists): SimilarTo is not compiled; its score is
                // checked separately once SimilarTo scoring is ported.
                if expression.member() == "SimilarTo" {
                    continue;
                }
                if from_series_expansion && expression.member() == "Collections" {
                    if series_groups.is_some()
                        && let Some(series) = parent_series_operand
                    {
                        // Upstream indexes the rule unchecked; past the end
                        // it throws and the group is skipped.
                        let Some(rule) = group_rules.get(compiled_index) else {
                            continue 'groups;
                        };
                        series_passes_collections &= rule.matches(series).unwrap_or(false);
                    }
                    compiled_index += 1;
                    continue;
                }
                let Some(rule) = group_rules.get(compiled_index) else {
                    break;
                };
                compiled_index += 1;
                if !rule.matches(operand).unwrap_or(false) {
                    group_matches = false;
                    break;
                }
            }
            if group_matches {
                let Some(groups) = matching_groups.as_deref_mut() else {
                    return true;
                };
                groups.push(index);
                if series_passes_collections && let Some(series_groups) = &mut series_groups {
                    series_groups.push(index);
                }
            }
        }
        let Some(groups) = matching_groups else {
            return false;
        };
        let any_group_matched = !groups.is_empty();
        if let Some(series_groups) = series_groups {
            *groups = series_groups;
        }
        any_group_matched
    }

    /// Adds `groups` to the item's recorded rule groups
    /// (`TrackContainerGroupMapping`).
    fn track_container_group_mapping(&mut self, item: Uuid, groups: &[usize]) {
        let existing = self.item_group_mappings.entry(item).or_default();
        for group in groups {
            if !existing.contains(group) {
                existing.push(*group);
            }
        }
    }

    /// Whether `item` is a box set or a playlist (`IsContainerKind`).
    fn is_container_kind(cache: &RefreshCache, item: Uuid) -> bool {
        matches!(
            cache.kind_of(item),
            Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
        )
    }

    /// Whether the container `item` is this list (`ListOrigin.Matches`).
    async fn origin_matches(
        &self,
        cache: &mut RefreshCache,
        services: &CatalogServices,
        item: Uuid,
    ) -> Result<bool, FactoryError> {
        let container =
            cache
                .container(services, item)
                .await?
                .unwrap_or_else(|| CatalogContainer {
                    id: item,
                    name: String::new(),
                    smart_list_id: None,
                    owner_user_id: None,
                    open_access: false,
                    member_ids: Vec::new(),
                });
        Ok(self.origin.matches(&container))
    }

    /// Items a prefilter never drops: extras, series under `Collections`
    /// rules, and containers (`IsPrefilterExempt`).
    fn is_prefilter_exempt(cache: &RefreshCache, item: Uuid, has_collections_rules: bool) -> bool {
        let Some(row) = cache.row(item) else {
            return false;
        };
        factory::is_extra(row)
            || (has_collections_rules && cache.kind_of(item) == Some(BaseItemKind::Series))
            || Self::is_container_kind(cache, item)
    }

    /// The items in the candidate set, the exempt ones and the videos with
    /// alternate versions to check, in order (`FilterByCandidateSet`).
    pub(crate) fn filter_by_candidate_set(
        &self,
        items: &[Uuid],
        candidates: &HashSet<Uuid>,
        cache: &RefreshCache,
        phase: &str,
    ) -> Vec<Uuid> {
        let has_collections_rules = self.has_collections_rules();
        let kept: Vec<Uuid> = items
            .iter()
            .copied()
            .filter(|item| cache.row(*item).is_some())
            .filter(|item| {
                candidates.contains(item)
                    || Self::is_prefilter_exempt(cache, *item, has_collections_rules)
                    || self.has_alternate_versions_to_check(*item)
            })
            .collect();
        tracing::debug!(
            phase,
            from = items.len(),
            to = kept.len(),
            "smart lists: the prefilter shrank a pool"
        );
        kept
    }

    /// Evaluates one chunk: two phases when expensive data is needed (the
    /// cheap rules first, then the expensive data for the survivors), one
    /// pass otherwise (`ProcessItemChunk`).
    async fn process_item_chunk(
        &mut self,
        items: &[Uuid],
        run: &Run<'_>,
        candidates: Option<&HashSet<Uuid>>,
        cache: &mut RefreshCache,
    ) -> Result<Vec<Uuid>, FactoryError> {
        let expensive = run
            .requirements
            .required_groups
            .without(ExtractionGroup::CHEAP);
        if expensive == ExtractionGroup::NONE {
            return self.process_items_simple(items, run, cache).await;
        }
        if !run.has_non_expensive_rules {
            let items = match candidates {
                Some(candidates) => {
                    self.filter_by_candidate_set(items, candidates, cache, "expensive-only")
                }
                None => items.to_vec(),
            };
            return self.evaluate_full(&items, run, cache).await;
        }

        // Phase 1: the cheap rules of each group, aligned with the compiled
        // rules by skipping what was not compiled.
        let cheap_rules = self.cheap_rule_sets(&run.rules);
        let cheap_options = ExtractionOptions {
            required_groups: intersect(run.requirements.required_groups, ExtractionGroup::CHEAP),
            include_unwatched_series: true,
            additional_user_ids: run.requirements.additional_user_ids.clone(),
            origin: Some(self.origin.clone()),
            ..ExtractionOptions::default()
        };
        let expand = self.should_expand_episodes_for_collections();
        let (series, others): (Vec<Uuid>, Vec<Uuid>) = items
            .iter()
            .partition(|id| expand && cache.kind_of(**id) == Some(BaseItemKind::Series));
        cache
            .prepare(run.services(), &others, run.user, &cheap_options)
            .await?;
        let series_options = self.series_collections_options();
        cache
            .prepare(run.services(), &series, run.user, &series_options)
            .await?;
        let mut results = Vec::new();
        let mut survivors = Vec::new();
        for item in items {
            if expand && cache.kind_of(*item) == Some(BaseItemKind::Series) {
                if let Some(operand) = cache.operand(*item, run.user, &series_options)
                    && self.do_collections_match_rules(&operand.collections, run)
                {
                    results.push(*item);
                }
                continue;
            }
            let Some(operand) = cache.operand(*item, run.user, &cheap_options) else {
                continue;
            };
            let mut passes = false;
            let mut has_expensive_only_sets = false;
            for rules in &cheap_rules {
                if rules.is_empty() {
                    has_expensive_only_sets = true;
                    continue;
                }
                if rules
                    .iter()
                    .all(|rule| rule.matches(&operand).unwrap_or(false))
                {
                    passes = true;
                    break;
                }
            }
            if passes || has_expensive_only_sets || self.has_alternate_versions_to_check(*item) {
                survivors.push(*item);
            }
        }
        tracing::debug!(
            survivors = survivors.len(),
            total = items.len(),
            series_matches = results.len(),
            "smart lists: phase 1 done"
        );

        // Phase 2: the full operands of the survivors.
        if let Some(candidates) = candidates {
            survivors = self.filter_by_candidate_set(&survivors, candidates, cache, "Phase 2");
        }
        results.extend(self.evaluate_full(&survivors, run, cache).await?);
        Ok(results)
    }

    /// Each rule group's cheap compiled rules, aligned with the compiled
    /// rules by skipping what was not compiled (`ProcessItemChunk`'s split).
    fn cheap_rule_sets<'r>(&self, rules: &'r [Vec<CompiledRule>]) -> Vec<Vec<&'r CompiledRule>> {
        let mut cheap_rules: Vec<Vec<&'r CompiledRule>> = Vec::new();
        for (index, set) in self.expression_sets.iter().enumerate().take(rules.len()) {
            let Some(expressions) = &set.expressions else {
                continue;
            };
            let mut cheap = Vec::new();
            let mut compiled_index = 0;
            for expression in expressions {
                if expression.member() == "SimilarTo" {
                    continue;
                }
                let Some(rule) = rules[index].get(compiled_index) else {
                    break;
                };
                compiled_index += 1;
                if is_non_expensive_expression(expression) {
                    cheap.push(rule);
                }
            }
            cheap_rules.push(cheap);
        }
        cheap_rules
    }

    /// The full operands of `items` checked against every rule.
    async fn evaluate_full(
        &mut self,
        items: &[Uuid],
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Result<Vec<Uuid>, FactoryError> {
        cache
            .prepare(run.services(), items, run.user, &run.options)
            .await?;
        let mut results = Vec::new();
        for item in items {
            let Some(operand) = cache.operand(*item, run.user, &run.options) else {
                continue;
            };
            if self.match_and_record(*item, &operand, run, cache).await {
                results.push(*item);
            }
        }
        Ok(results)
    }

    /// One pass over full operands; a series that fails the rules still
    /// comes in when its collections match a `Collections` rule and episodes
    /// expand (`ProcessItemsSimple`).
    async fn process_items_simple(
        &mut self,
        items: &[Uuid],
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Result<Vec<Uuid>, FactoryError> {
        cache
            .prepare(run.services(), items, run.user, &run.options)
            .await?;
        let expand = self.should_expand_episodes_for_collections();
        let has_collections_rules = self.has_collections_rules();
        let mut results = Vec::new();
        for item in items {
            let Some(operand) = cache.operand(*item, run.user, &run.options) else {
                continue;
            };
            if self.match_and_record(*item, &operand, run, cache).await
                || (expand
                    && cache.kind_of(*item) == Some(BaseItemKind::Series)
                    && has_collections_rules
                    && self.do_collections_match_rules(&operand.collections, run))
            {
                results.push(*item);
            }
        }
        Ok(results)
    }

    /// The options of the operand that carries only a series' collections
    /// (`GetSeriesCollectionsOperand`).
    fn series_collections_options(&self) -> ExtractionOptions {
        ExtractionOptions {
            required_groups: ExtractionGroup::COLLECTIONS,
            include_unwatched_series: true,
            additional_user_ids: Vec::new(),
            origin: Some(self.origin.clone()),
            collection_recursion_depth: self.collection_search_depth,
        }
    }

    /// Whether any of `collections` matches any `Collections` rule
    /// (`DoCollectionsMatchRules`).
    fn do_collections_match_rules(&self, collections: &[String], run: &Run<'_>) -> bool {
        !collections.is_empty()
            && all_expressions(&self.expression_sets).any(|e| {
                e.member() == "Collections"
                    && does_collection_match_rule(collections, e, &run.cx.prefilter.affixes)
            })
    }

    /// The rows of `ids` in the list's orders (`ApplyMultipleOrders`).
    fn sort_ids(
        &self,
        ids: &[Uuid],
        cache: &RefreshCache,
        sort: &SortCache,
        user: Uuid,
    ) -> Vec<Uuid> {
        let rows: Vec<&BaseItemEntity> = ids.iter().filter_map(|id| cache.row(*id)).collect();
        let context = SortContext {
            user: Some(user),
            data: Some(sort),
        };
        orders::apply_multiple_orders(
            &rows,
            &self.orders,
            self.sort_options.as_deref(),
            self.collection_search_depth,
            &context,
        )
        .into_iter()
        .filter_map(row_uuid)
        .collect()
    }

    /// What the orders read beyond the rows.
    fn sort_needs(&self) -> SortNeeds {
        let mut needs = SortNeeds::default();
        for order in orders::wrap_orders_with_child_aggregation(
            &self.orders,
            self.sort_options.as_deref(),
            self.collection_search_depth,
        ) {
            add_sort_needs(&order, &mut needs);
        }
        needs
    }

    /// Gives the all-users orders every user on the server, or the current
    /// user alone when the users cannot be read; returns the users given
    /// (`ConfigureAggregateUserOrders`).
    pub async fn configure_aggregate_user_orders(
        &mut self,
        current_user: Uuid,
        users: &dyn UserManager,
    ) -> Vec<Uuid> {
        if !self.orders.iter().any(Order::is_aggregate_users_order) {
            return Vec::new();
        }
        let server_users =
            resolve_all_server_users(users.get_users().await, current_user, &self.name);
        for order in &mut self.orders {
            if order.is_aggregate_users_order() {
                order.set_aggregate_users(&server_users);
            }
        }
        server_users
    }

    /// Keeps one random group of the items, by the selection's field: one
    /// of the groups with at least its minimum, none when no group has
    /// (`ApplyRandomGroupSelection`).
    async fn apply_random_group_selection(
        &self,
        items: Vec<Uuid>,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Vec<Uuid> {
        let Some(selection) = self
            .random_group_selection
            .as_ref()
            .filter(|_| self.has_random_group_selection() && !items.is_empty())
        else {
            return items;
        };
        let group_by = selection.group_by.as_deref().unwrap_or_default();
        let required = fields::random_group_extraction_group(Some(group_by));
        if required == ExtractionGroup::NONE {
            tracing::warn!(
                list = %self.name,
                group_by,
                "smart lists: random group selection uses an unsupported field; no group is picked"
            );
            return items;
        }
        let options = ExtractionOptions {
            required_groups: required,
            include_unwatched_series: true,
            origin: Some(self.origin.clone()),
            ..ExtractionOptions::default()
        };
        if let Err(error) = cache
            .prepare(run.services(), &items, run.user, &options)
            .await
        {
            tracing::error!(
                list = %self.name,
                error = %error,
                "smart lists: random group selection failed; the items stay ungrouped"
            );
            return items;
        }
        let mut groups: IndexMap<String, (String, Vec<Uuid>)> = IndexMap::new();
        for item in &items {
            let Some(operand) = cache.operand(*item, run.user, &options) else {
                continue;
            };
            for key in random_group_keys(&operand, group_by) {
                groups
                    .entry(ordinal_ignore_case_key(&key))
                    .or_insert_with(|| (key, Vec::new()))
                    .1
                    .push(*item);
            }
        }
        let minimum = selection.minimum_items.unwrap_or(0);
        let eligible: Vec<(String, Vec<Uuid>)> = groups
            .into_values()
            .filter(|(_, members)| {
                minimum <= 0
                    || i64::try_from(members.len()).unwrap_or(i64::MAX) >= i64::from(minimum)
            })
            .collect();
        if eligible.is_empty() {
            tracing::info!(
                list = %self.name,
                group_by,
                minimum,
                "smart lists: random group selection found no eligible group; the list is empty"
            );
            return Vec::new();
        }
        let index = rand::rng().random_range(0..eligible.len());
        let (name, members) = eligible.into_iter().nth(index).unwrap_or_default();
        tracing::info!(
            list = %self.name,
            group_by,
            group = %name,
            items = members.len(),
            "smart lists: random group selection picked a group"
        );
        members
    }

    /// Keeps at most each rule group's `MaxItems` of its matches, each group
    /// sorted by the list's orders and taking from what the groups before
    /// it left; each kept item then maps to the one group that took it
    /// (`ApplyPerGroupLimits`).
    fn apply_per_group_limits(
        &mut self,
        items: &[Uuid],
        cache: &RefreshCache,
        sort: &SortCache,
        user: Uuid,
    ) -> Vec<Uuid> {
        if items.is_empty() {
            return Vec::new();
        }
        let count = self.expression_sets.len();
        let mut by_group: Vec<Vec<Uuid>> = vec![Vec::new(); count];
        for item in items {
            if let Some(groups) = self.item_group_mappings.get(item) {
                for group in groups {
                    if *group < count {
                        by_group[*group].push(*item);
                    }
                }
            }
        }
        let mut consumed: HashSet<Uuid> = HashSet::new();
        let mut result = Vec::new();
        for (index, group_items) in by_group.iter().enumerate() {
            if group_items.is_empty() {
                continue;
            }
            // TODO(smart-lists): `PrepareRoundRobinPositions` for this group,
            // once the round-robin orders are ported.
            let available: Vec<Uuid> = self
                .sort_ids(group_items, cache, sort, user)
                .into_iter()
                .filter(|item| !consumed.contains(item))
                .collect();
            let max =
                usize::try_from(self.expression_sets[index].max_items.unwrap_or(0)).unwrap_or(0);
            let selected = if max > 0 && available.len() > max {
                &available[..max]
            } else {
                &available[..]
            };
            for item in selected {
                consumed.insert(*item);
                result.push(*item);
                self.item_group_mappings.insert(*item, vec![index]);
            }
        }
        tracing::debug!(
            from = items.len(),
            to = result.len(),
            groups = count,
            "smart lists: per-group limits applied"
        );
        result
    }

    /// Evaluates the list over `items` for `user`: upstream's
    /// `FilterPlaylistItems`. Returns the matching ids, sorted and limited.
    ///
    /// `cache` is shared by the lists of one refresh for the same user;
    /// `progress`, when given, hears `(processed, total)` before and after
    /// each chunk. Upstream catches every failure and returns an empty list;
    /// here the steps it guards one by one keep upstream's fallbacks (a
    /// failed chunk is skipped, a failed expansion keeps the unexpanded
    /// results), a rule naming a user that no longer exists yields an empty
    /// list, and only the reads before the first step return an error.
    ///
    /// # Errors
    /// [`SmartListError::UserNotFound`] when `user` does not exist (upstream
    /// logs it and returns nothing); [`SmartListError::Service`] when the
    /// pool's rows or the list's own container cannot be read.
    #[tracing::instrument(skip_all, fields(smart_list = %self.id, user_id = %user))]
    pub async fn filter_playlist_items(
        &mut self,
        items: &[Uuid],
        user: Uuid,
        cache: &mut RefreshCache,
        cx: &EvaluationContext,
        progress: Option<&(dyn Fn(usize, usize) + Send + Sync)>,
    ) -> Result<Vec<Uuid>, SmartListError> {
        let started = std::time::Instant::now();
        self.item_group_mappings.clear();
        self.multi_version_ids.clear();
        self.version_options = None;
        let services = &cx.services;
        let entity = cache.user_entity(services, user).await?;
        cache.load_rows(services, items).await?;
        let mut pool: Vec<Uuid> = items
            .iter()
            .copied()
            .filter(|id| cache.row(*id).is_some())
            .collect();

        // The list never holds its own container, in either matching mode.
        let has_container_types = self.media_types.iter().any(|t| model::is_container_type(t));
        let mut container_candidates = Vec::new();
        if has_container_types {
            let mut kept = Vec::with_capacity(pool.len());
            for id in pool {
                if Self::is_container_kind(cache, id)
                    && self.origin_matches(cache, services, id).await?
                {
                    continue;
                }
                kept.push(id);
            }
            pool = kept;
            if self.match_by_members {
                (container_candidates, pool) = pool
                    .into_iter()
                    .partition(|id| Self::is_container_kind(cache, *id));
            }
        }
        tracing::debug!(
            items = pool.len(),
            containers = container_candidates.len(),
            sets = self.expression_sets.len(),
            "smart lists: filtering"
        );
        if pool.is_empty() && container_candidates.is_empty() {
            return Ok(Vec::new());
        }
        // TODO(smart-lists): the round-robin orders read the unfiltered pool
        // here: `BuildCollectionGroupKeyMap` for a "Collections" grouping and
        // `BuildGroupRecencyAndHoldState` for Least Recently Watched.

        let Some(run) = self.start_run(&pool, user, entity, cache, cx).await else {
            return Ok(Vec::new());
        };
        let Some(mut results) = self.evaluate_pool(&pool, &run, cache, progress).await else {
            return Ok(Vec::new());
        };
        let total = pool.len();
        tracing::debug!(
            list = %self.name,
            elapsed_ms = started.elapsed().as_millis(),
            from = total,
            to = results.len(),
            "smart lists: filtering done"
        );
        if !container_candidates.is_empty() {
            let matched = self
                .match_containers_by_members(&container_candidates, &run, cache)
                .await;
            results.extend(matched);
        }
        if has_container_types {
            self.append_nested_collections(&mut results, &run, cache)
                .await;
        }
        Ok(self.finish(results, &run, cache).await)
    }

    /// The pool's matches, chunk by chunk (`FilterPlaylistItems`' chunk
    /// loop): a failed chunk is skipped; `None` when a rule names a user
    /// that no longer exists (upstream returns no items).
    async fn evaluate_pool(
        &mut self,
        pool: &[Uuid],
        run: &Run<'_>,
        cache: &mut RefreshCache,
        progress: Option<&(dyn Fn(usize, usize) + Send + Sync)>,
    ) -> Option<Vec<Uuid>> {
        let candidates = self.build_candidate_set(pool, run, cache).await;
        let mut results = Vec::new();
        let total = pool.len();
        if let Some(progress) = progress {
            progress(0, total);
        }
        for (index, chunk) in pool.chunks(run.batch_size).enumerate() {
            let start = index * run.batch_size;
            if let Some(progress) = progress {
                progress(start, total);
            }
            match self
                .process_item_chunk(chunk, run, candidates.as_ref(), cache)
                .await
            {
                Ok(matched) => results.extend(matched),
                Err(FactoryError::UserNotFound(missing)) => {
                    tracing::warn!(
                        list = %self.name,
                        missing_user = %missing,
                        "smart lists: a rule names a user that no longer exists; the list is empty"
                    );
                    return None;
                }
                Err(FactoryError::Service(error)) => tracing::error!(
                    list = %self.name,
                    start,
                    end = start + chunk.len(),
                    error = %error,
                    "smart lists: a chunk could not be evaluated; it is skipped"
                ),
            }
            if let Some(progress) = progress {
                progress(start + chunk.len(), total);
            }
            if total > run.batch_size * 2 {
                tokio::task::yield_now().await;
            }
        }
        Some(results)
    }

    /// The field requirements, the alternate-version set-up, the rule users'
    /// check and the compiled rules; `None` when a rule names a user that
    /// does not exist (upstream returns no items).
    async fn start_run<'a>(
        &mut self,
        pool: &[Uuid],
        user: Uuid,
        entity: Arc<UserEntity>,
        cache: &mut RefreshCache,
        cx: &'a EvaluationContext,
    ) -> Option<Run<'a>> {
        let order_names: Vec<String> = self.orders.iter().map(Order::name).collect();
        let order_names: Vec<&str> = order_names.iter().map(String::as_str).collect();
        let mut requirements = FieldRequirements::analyze(
            &self.expression_sets,
            Some(&order_names),
            self.random_group_selection.as_ref(),
        );
        requirements.collection_recursion_depth = self.collection_search_depth.max(1);
        // TODO(smart-lists): `refreshCache.BeginExternalListScope(
        // requirements.external_list_urls)` once the external lists are
        // ported, on every call so another list's matches never leak in.

        let similarity_comparison_fields: Vec<String> = match &self.similarity_comparison_fields {
            Some(fields) if !fields.is_empty() => fields.clone(),
            _ => DEFAULT_SIMILARITY_COMPARISON_FIELDS
                .iter()
                .map(|f| (*f).to_owned())
                .collect(),
        };
        if requirements
            .required_groups
            .contains(ExtractionGroup::SIMILAR_TO)
        {
            let has = |name: &str| {
                similarity_comparison_fields
                    .iter()
                    .any(|f| equals_ordinal_ignore_case(f, name))
            };
            if has("Genre") || has("Tags") || has("Studios") {
                requirements.required_groups |= ExtractionGroup::ITEM_LISTS;
            }
            if similarity_comparison_fields
                .iter()
                .any(|f| fields::is_people_field(f))
            {
                requirements.required_groups |= ExtractionGroup::PEOPLE;
            }
            if has("Audio Languages") {
                requirements.required_groups |= ExtractionGroup::AUDIO_LANGUAGES;
            }
            if has("Production Year") {
                requirements.required_groups |= ExtractionGroup::DATES;
            }
        }
        if self.match_alternate_versions {
            self.prepare_alternate_version_matching(
                pool,
                cache,
                &cx.services,
                &requirements,
                &similarity_comparison_fields,
            )
            .await;
        }
        for rule_user in &requirements.additional_user_ids {
            let Some(id) = parse_dotnet_guid(rule_user) else {
                tracing::warn!(
                    list = %self.name,
                    rule_user = %rule_user,
                    "smart lists: a rule names an invalid user id; the list is empty"
                );
                return None;
            };
            if let Err(error) = cache.user_entity(&cx.services, id).await {
                tracing::warn!(
                    list = %self.name,
                    rule_user = %id,
                    error = %error,
                    "smart lists: a rule names a user that no longer exists; the list is empty"
                );
                return None;
            }
        }
        let rules = self.compile_rule_sets(&user.simple().to_string(), &cx.prefilter.affixes);
        let has_any_rules = rules.iter().any(|set| !set.is_empty())
            || all_expressions(&self.expression_sets).any(|e| e.member() == "SimilarTo");
        let has_non_expensive_rules =
            all_expressions(&self.expression_sets).any(is_non_expensive_expression);
        let options = self.extraction_options(&requirements);
        let batch_size = if cx.processing_batch_size > 0 {
            cx.processing_batch_size
        } else {
            DEFAULT_PROCESSING_BATCH_SIZE
        };
        Some(Run {
            cx,
            user,
            entity,
            requirements,
            options,
            rules,
            has_any_rules,
            has_non_expensive_rules,
            batch_size: usize::try_from(batch_size).unwrap_or(300),
        })
    }

    /// The database candidate set, built once per evaluation when expensive
    /// data is needed; `None` when nothing shrinks the pool.
    async fn build_candidate_set(
        &self,
        pool: &[Uuid],
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Option<HashSet<Uuid>> {
        if run
            .requirements
            .required_groups
            .without(ExtractionGroup::CHEAP)
            == ExtractionGroup::NONE
        {
            return None;
        }
        let mut context = run.cx.prefilter.clone();
        context.user = Some(Arc::clone(&run.entity));
        context.media_types = (!self.media_types.is_empty()).then(|| self.media_types.clone());
        // Upstream's `WarmSeriesNameCache` dumps every series' name; the
        // pool's series (its episodes' and its extras' owners) are the ones
        // the series-name resolver looks up, and a series missing from the
        // map is kept for the per-item check.
        if run
            .requirements
            .required_groups
            .contains(ExtractionGroup::SERIES_NAME)
        {
            let owners = cache.extra_owner_series().clone();
            let series: Vec<Uuid> = pool
                .iter()
                .filter_map(|id| {
                    cache
                        .row(*id)
                        .and_then(factory::episode_series_id)
                        .or_else(|| owners.get(id).copied())
                })
                .collect();
            match cache.load_rows(run.services(), &series).await {
                Ok(()) => {
                    let names: HashMap<Uuid, String> = series
                        .iter()
                        .filter_map(|id| {
                            cache
                                .row(*id)
                                .map(|row| (*id, row.name.clone().unwrap_or_default()))
                        })
                        .collect();
                    context.series_names_by_id = Some(Arc::new(names));
                    context.extra_owner_series_ids = Some(Arc::new(owners));
                }
                Err(error) => tracing::debug!(
                    error = %error,
                    "smart lists: the series names could not be read; no series-name narrowing"
                ),
            }
        }
        let rows: Vec<BaseItemEntity> = pool
            .iter()
            .filter_map(|id| cache.row(*id).cloned())
            .collect();
        context.pool_items = Some(rows.into());
        CandidateSetBuilder::create_default()
            .build(Some(&self.expression_sets), &context)
            .await
    }

    /// Everything after matching: the expansion, the random group, the
    /// grouping, the per-group limits, the sort and the limits.
    async fn finish(
        &mut self,
        results: Vec<Uuid>,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Vec<Uuid> {
        let mut expanded = self
            .expand_collections_based_on_media_type(results, run, cache)
            .await;
        // TODO(smart-lists): `DedupExternalMusicListMatches` keeps one
        // library item per matched external-list music track, once the
        // external lists are ported.
        expanded = self
            .apply_random_group_selection(expanded, run, cache)
            .await;
        if self.group_into_collections {
            expanded = self
                .group_results_into_collections(expanded, run, cache)
                .await;
        }
        let aggregate_users = self
            .configure_aggregate_user_orders(run.user, run.services().users.as_ref())
            .await;
        // TODO(smart-lists): the similarity orders take the similarity
        // scores here, before the per-group sort, once SimilarTo scoring is
        // ported.
        let needs = self.sort_needs();
        let sort = match cache.load_rows(run.services(), &expanded).await {
            Ok(()) => {
                cache
                    .sort_cache(run.services(), &expanded, run.user, &aggregate_users, needs)
                    .await
            }
            Err(error) => Err(error),
        };
        let sort = match sort {
            Ok(sort) => sort,
            Err(error) => {
                tracing::error!(
                    list = %self.name,
                    error = %error,
                    "smart lists: the sort data could not be read; the results stay unordered"
                );
                return expanded;
            }
        };
        if self.has_per_group_limits() {
            expanded = self.apply_per_group_limits(&expanded, cache, &sort, run.user);
        }
        // TODO(smart-lists): the rule-block orders take
        // `item_group_mappings` here, and `PrepareRoundRobinPositions` runs
        // over `expanded`, once those orders are ported.
        let ordered = self.sort_ids(&expanded, cache, &sort, run.user);
        if self.max_items <= 0 && self.max_play_time_minutes <= 0 {
            return ordered;
        }
        let rows: Vec<&BaseItemEntity> = ordered.iter().filter_map(|id| cache.row(*id)).collect();
        orders::apply_limits(&rows, self.max_items, self.max_play_time_minutes)
            .into_iter()
            .filter_map(row_uuid)
            .collect()
    }
}

/// Whether `collections` matches one `Collections` rule: `Equal` also
/// against a name without the list prefix and suffix, `Contains`, `IsIn`
/// and `MatchRegex` as the engine has them (`DoesCollectionMatchRule`).
fn does_collection_match_rule(
    collections: &[String],
    expression: &Expression,
    affixes: &NameAffixes,
) -> bool {
    let Some(target) = expression.target_value.as_deref().filter(|t| !t.is_empty()) else {
        return false;
    };
    match expression.operator.as_deref() {
        Some("Equal") => collections.iter().any(|c| {
            equals_ordinal_ignore_case(c, target)
                || equals_ordinal_ignore_case(&affixes.strip(c), target)
        }),
        Some("Contains") => engine::any_item_contains(collections, Some(target)).unwrap_or(false),
        Some("IsIn") => engine::any_item_is_in_list(collections, Some(target)),
        Some("MatchRegex") => engine::any_regex_match(collections, Some(target)).unwrap_or(false),
        _ => false,
    }
}
