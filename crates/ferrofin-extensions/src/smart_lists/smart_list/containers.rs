// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The container steps of `SmartList.FilterPlaylistItems`: matching box sets
//! and playlists by their members, the nested-collection walk, the series
//! expansion for `Collections` rules, and grouping matches into the
//! collections that hold them.

use std::collections::{HashMap, HashSet};

use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::smart_lists::CatalogContainer;
use indexmap::IndexSet;
use uuid::Uuid;

use super::{Run, SmartList};
use crate::smart_lists::factory::{FactoryError, RefreshCache};
use crate::smart_lists::orders::natural_cmp;

/// The series a season or an episode belongs to, for grouping
/// (`Episode.SeriesId`, `Season.SeriesId`).
fn grouping_series_id(cache: &RefreshCache, item: Uuid) -> Option<Uuid> {
    let row = cache.row(item)?;
    match cache.kind_of(item) {
        Some(BaseItemKind::Episode | BaseItemKind::Season) => row
            .series_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .filter(|id| !id.is_nil()),
        _ => None,
    }
}

impl SmartList {
    /// Match by members: a container comes in when at least one of its
    /// members passes the rules; every distinct member is evaluated once,
    /// without the candidate set (members can be of any kind), and the
    /// container takes the rule groups of its passing members
    /// (`MatchContainersByMembers`).
    pub(super) async fn match_containers_by_members(
        &mut self,
        candidates: &[Uuid],
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Vec<Uuid> {
        match self
            .try_match_containers_by_members(candidates, run, cache)
            .await
        {
            Ok(matched) => matched,
            Err(error) => {
                tracing::error!(
                    list = %self.name,
                    error = %error,
                    "smart lists: containers could not be matched by their members"
                );
                Vec::new()
            }
        }
    }

    async fn try_match_containers_by_members(
        &mut self,
        candidates: &[Uuid],
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Result<Vec<Uuid>, FactoryError> {
        let mut members_by_container: Vec<(Uuid, Vec<Uuid>)> = Vec::new();
        let mut unique: IndexSet<Uuid> = IndexSet::new();
        for container in candidates {
            let members: Vec<Uuid> = cache
                .container_children(run.services(), *container, run.user)
                .await?
                .into_iter()
                .filter(|member| !Self::is_container_kind(cache, *member))
                .collect();
            unique.extend(members.iter().copied());
            members_by_container.push((*container, members));
        }
        let unique: Vec<Uuid> = unique.into_iter().collect();
        let mut passed: HashSet<Uuid> = HashSet::new();
        for chunk in unique.chunks(run.batch_size) {
            passed.extend(self.process_item_chunk(chunk, run, None, cache).await?);
        }
        tracing::debug!(
            passed = passed.len(),
            members = unique.len(),
            containers = candidates.len(),
            "smart lists: members matched"
        );
        let track_groups = self.needs_group_tracking();
        // TODO(smart-lists): with SimilarTo the container also takes its
        // best passing member's similarity score.
        let mut matched = Vec::new();
        for (container, members) in members_by_container {
            let mut groups: Vec<usize> = Vec::new();
            let mut any_passed = false;
            for member in &members {
                if !passed.contains(member) {
                    continue;
                }
                any_passed = true;
                if !track_groups {
                    break;
                }
                for group in self.item_group_mappings.get(member).into_iter().flatten() {
                    if !groups.contains(group) {
                        groups.push(*group);
                    }
                }
            }
            if !any_passed {
                continue;
            }
            matched.push(container);
            if !groups.is_empty() {
                self.track_container_group_mapping(container, &groups);
            }
        }
        Ok(matched)
    }

    /// Appends the nested collections of every matched collection, to the
    /// list's search depth, through the collections the user sees and never
    /// the list itself; nested ones take their root's rule groups
    /// (`AppendNestedCollections`, `AddCollectionWithNestedCollections`).
    pub(super) async fn append_nested_collections(
        &mut self,
        results: &mut Vec<Uuid>,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) {
        if let Err(error) = self
            .try_append_nested_collections(results, run, cache)
            .await
        {
            tracing::error!(
                list = %self.name,
                error = %error,
                "smart lists: nested collections could not be appended"
            );
        }
    }

    async fn try_append_nested_collections(
        &mut self,
        results: &mut Vec<Uuid>,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Result<(), FactoryError> {
        let max_depth = self.collection_search_depth;
        if max_depth <= 0 || results.is_empty() {
            return Ok(());
        }
        let roots: Vec<Uuid> = results
            .iter()
            .copied()
            .filter(|id| cache.kind_of(*id) == Some(BaseItemKind::BoxSet))
            .collect();
        if roots.is_empty() {
            return Ok(());
        }
        let all: HashSet<Uuid> = cache
            .visible_box_sets(run.services(), run.user)
            .await?
            .into_iter()
            .map(|c| c.id)
            .collect();
        let track_groups = self.needs_group_tracking();
        let mut walked: Vec<Uuid> = Vec::new();
        let mut visited: HashSet<Uuid> = HashSet::new();
        for root in roots {
            let mut encountered: Option<HashSet<Uuid>> = track_groups.then(HashSet::new);
            // The recursive walk in preorder: state changes only when a node
            // is visited, so a stack visits in the same order.
            let mut stack: Vec<(Uuid, i32)> = vec![(root, 0)];
            while let Some((collection, depth)) = stack.pop() {
                let already_added = visited.contains(&collection);
                let revisit = match &mut encountered {
                    None => already_added,
                    Some(encountered) => !encountered.insert(collection),
                };
                if revisit {
                    continue;
                }
                if !already_added {
                    visited.insert(collection);
                    walked.push(collection);
                }
                if depth >= max_depth {
                    continue;
                }
                let children = match cache
                    .container_children(run.services(), collection, run.user)
                    .await
                {
                    Ok(children) => children,
                    Err(error) => {
                        tracing::debug!(
                            item_id = %collection,
                            error = %error,
                            "smart lists: a collection's children could not be read"
                        );
                        Vec::new()
                    }
                };
                let mut next = Vec::new();
                for child in children {
                    if cache.kind_of(child) == Some(BaseItemKind::BoxSet)
                        && all.contains(&child)
                        && !self.origin_matches(cache, run.services(), child).await?
                    {
                        next.push((child, depth + 1));
                    }
                }
                stack.extend(next.into_iter().rev());
            }
            if let Some(encountered) = encountered
                && let Some(root_groups) = self
                    .item_group_mappings
                    .get(&root)
                    .filter(|g| !g.is_empty())
                    .cloned()
            {
                for id in encountered {
                    self.track_container_group_mapping(id, &root_groups);
                }
            }
        }
        let mut existing: HashSet<Uuid> = results.iter().copied().collect();
        let before = results.len();
        results.extend(walked.into_iter().filter(|id| existing.insert(*id)));
        if results.len() > before {
            tracing::debug!(
                appended = results.len() - before,
                depth = max_depth,
                "smart lists: nested collections appended"
            );
        }
        Ok(())
    }

    /// An episodes list with a `Collections` rule that expands series:
    /// every series in the results becomes its episodes that pass the other
    /// rules, each episode once (`ExpandCollectionsBasedOnMediaType`).
    pub(super) async fn expand_collections_based_on_media_type(
        &mut self,
        items: Vec<Uuid>,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Vec<Uuid> {
        if !self.should_expand_episodes_for_collections() {
            return items;
        }
        let mut result = Vec::new();
        let mut episodes_seen: HashSet<Uuid> = HashSet::new();
        for item in items {
            match cache.kind_of(item) {
                Some(BaseItemKind::Episode) => {
                    if episodes_seen.insert(item) {
                        result.push(item);
                    }
                }
                Some(BaseItemKind::Series) => {
                    let episodes = match cache.series_episodes(run.services(), item, run.user).await
                    {
                        Ok(episodes) => episodes,
                        Err(error) => {
                            tracing::error!(
                                item_id = %item,
                                error = %error,
                                "smart lists: a series' episodes could not be read"
                            );
                            Vec::new()
                        }
                    };
                    if episodes.is_empty() {
                        continue;
                    }
                    let matching = self
                        .filter_episodes_against_rules(&episodes, run, cache, Some(item))
                        .await;
                    result.extend(matching.into_iter().filter(|e| episodes_seen.insert(*e)));
                }
                _ => result.push(item),
            }
        }
        result
    }

    /// The episodes that pass the rules, the `Collections` rules skipped
    /// for those of a series that matched them; with group tracking each is
    /// mapped to the groups whose `Collections` rules its series passes
    /// (`FilterEpisodesAgainstRules`). On a read failure every episode
    /// stays.
    async fn filter_episodes_against_rules(
        &mut self,
        episodes: &[Uuid],
        run: &Run<'_>,
        cache: &mut RefreshCache,
        parent_series: Option<Uuid>,
    ) -> Vec<Uuid> {
        if run.rules.is_empty() {
            return episodes.to_vec();
        }
        let track_groups = self.needs_group_tracking();
        let read = async {
            let series_operand = match parent_series.filter(|_| track_groups) {
                Some(series) => {
                    let options = self.series_collections_options();
                    cache
                        .prepare(run.services(), &[series], run.user, &options)
                        .await?;
                    cache.operand(series, run.user, &options)
                }
                None => None,
            };
            cache
                .prepare(run.services(), episodes, run.user, &run.options)
                .await?;
            Ok::<_, FactoryError>(series_operand)
        };
        let series_operand = match read.await {
            Ok(operand) => operand,
            Err(error) => {
                tracing::error!(
                    list = %self.name,
                    error = %error,
                    "smart lists: episodes could not be checked against the rules; all are kept"
                );
                return episodes.to_vec();
            }
        };
        let mut matching = Vec::new();
        for episode in episodes {
            let Some(operand) = cache.operand(*episode, run.user, &run.options) else {
                continue;
            };
            let mut groups = track_groups.then(Vec::new);
            if self.evaluate_logic_groups_for_episode(
                &run.rules,
                &operand,
                parent_series.is_some(),
                groups.as_mut(),
                series_operand.as_ref(),
            ) {
                matching.push(*episode);
                if let Some(groups) = groups.filter(|g| !g.is_empty()) {
                    self.track_container_group_mapping(*episode, &groups);
                }
            }
        }
        tracing::debug!(
            matching = matching.len(),
            total = episodes.len(),
            "smart lists: episodes checked"
        );
        matching
    }

    /// Member → the collections the user sees that directly hold it, the
    /// collections in natural name order (`BuildDirectCollectionMembershipIndex`).
    async fn direct_collection_membership_index(
        &self,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Result<HashMap<Uuid, Vec<CatalogContainer>>, FactoryError> {
        let mut collections = cache.visible_box_sets(run.services(), run.user).await?;
        collections.sort_by(|a, b| natural_cmp(&a.name, &b.name));
        let mut index: HashMap<Uuid, Vec<CatalogContainer>> = HashMap::new();
        for collection in collections {
            for child in cache
                .container_children(run.services(), collection.id, run.user)
                .await?
            {
                index.entry(child).or_default().push(collection.clone());
            }
        }
        Ok(index)
    }

    /// A collection grouping may emit: not this list, and not any other
    /// smart list's collection (`IsEmittableParent`).
    fn is_emittable_parent(&self, parent: &CatalogContainer) -> bool {
        !self.origin.matches(parent) && parent.smart_list_id.as_deref().is_none_or(str::is_empty)
    }

    /// The emittable collections directly holding `item`; none falls
    /// through to the series (`TryGetEmittableParents`).
    fn emittable_parents(
        &self,
        item: Uuid,
        membership: &HashMap<Uuid, Vec<CatalogContainer>>,
    ) -> Vec<CatalogContainer> {
        membership
            .get(&item)
            .into_iter()
            .flatten()
            .filter(|parent| self.is_emittable_parent(parent))
            .cloned()
            .collect()
    }

    /// The collections `item` groups into: its own, else its series' for an
    /// episode or a season (`TryGetGroupingParents`).
    fn grouping_parents(
        &self,
        item: Uuid,
        membership: &HashMap<Uuid, Vec<CatalogContainer>>,
        cache: &RefreshCache,
    ) -> Vec<CatalogContainer> {
        let own = self.emittable_parents(item, membership);
        if !own.is_empty() {
            return own;
        }
        grouping_series_id(cache, item)
            .map_or_default(|series| self.emittable_parents(series, membership))
    }

    /// Replaces every matched item that a collection directly holds (an
    /// episode or a season through its series) with those collections, each
    /// once; containers and items in no collection stay. An emitted
    /// collection takes the rule groups of the items it stands for
    /// (`GroupResultsIntoCollections`).
    pub(super) async fn group_results_into_collections(
        &mut self,
        items: Vec<Uuid>,
        run: &Run<'_>,
        cache: &mut RefreshCache,
    ) -> Vec<Uuid> {
        if items.is_empty() {
            return items;
        }
        let membership = match self.direct_collection_membership_index(run, cache).await {
            Ok(membership) => membership,
            Err(error) => {
                tracing::warn!(
                    list = %self.name,
                    error = %error,
                    "smart lists: collection membership could not be read; it counts as empty"
                );
                HashMap::new()
            }
        };
        if membership.is_empty() {
            return items;
        }
        let track_groups = self.needs_group_tracking();
        let mut emitted: HashSet<Uuid> = HashSet::new();
        let mut grouped = Vec::new();
        let mut collapsed = 0usize;
        for item in &items {
            let parents = if Self::is_container_kind(cache, *item) {
                Vec::new()
            } else {
                self.grouping_parents(*item, &membership, cache)
            };
            if parents.is_empty() {
                if emitted.insert(*item) {
                    grouped.push(*item);
                }
                continue;
            }
            collapsed += 1;
            let item_groups = self
                .item_group_mappings
                .get(item)
                .filter(|g| !g.is_empty())
                .cloned();
            for parent in parents {
                if emitted.insert(parent.id) {
                    grouped.push(parent.id);
                }
                if track_groups && let Some(groups) = &item_groups {
                    self.track_container_group_mapping(parent.id, groups);
                }
                // TODO(smart-lists): with SimilarTo the collection takes the
                // best similarity score of the items it stands for.
            }
        }
        tracing::debug!(
            collapsed,
            from = items.len(),
            to = grouped.len(),
            "smart lists: matches grouped into collections"
        );
        grouped
    }
}
