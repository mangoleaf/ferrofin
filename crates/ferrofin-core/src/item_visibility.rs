//! Request-local evaluation of Jellyfin's `IsVisible` and `IsVisibleStandalone`.
//!
//! Raw item reads remain user-less. This service loads policy and the reachable
//! hierarchy once for a batch, without applying browse-query filters to IDs.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::enums::{PermissionKind, PreferenceKind};
use ferrofin_db::row_cache::LibrarySet;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::localization::LocalizationManager;
use ferrofin_traits::options::DescendantQueryRoots;
use ferrofin_traits::persistence::{FolderChild, ItemRepository};
use serde_json::Value;
use uuid::Uuid;

use crate::item_data::stored_physical_locations;
use crate::item_type_lookup::kind_from_type_name;
use crate::item_visibility_repository as repository;
use crate::text_util::get_clean_value;

/// The kind a playlists or boxsets library only links to, from its lower-cased
/// collection type — the `itemKind` 12.2 `GetUserViews` asks
/// [`ItemVisibility::has_visible_item`] about (`UserViewManager.cs:62-73`):
/// `Playlist` for `playlists`, `BoxSet` for `boxsets`, and nothing for any
/// other type.
pub(crate) fn linked_kind(collection_type: Option<&str>) -> Option<BaseItemKind> {
    match collection_type {
        Some("playlists") => Some(BaseItemKind::Playlist),
        Some("boxsets") => Some(BaseItemKind::BoxSet),
        _ => None,
    }
}

/// The collaborators needed to evaluate item access. Results are never cached
/// across requests, so library, sharing and policy changes apply immediately.
pub struct ItemVisibility {
    db: Database,
    items: Arc<dyn ItemRepository>,
    localization: Arc<dyn LocalizationManager>,
    data_path: String,
    paths: crate::virtual_paths::VirtualPathExpander,
    /// How many times [`ItemVisibility::rating_libraries`] found no live library set
    /// and read it, for the scan's once-per-scan test.
    #[cfg(test)]
    library_loads: std::sync::atomic::AtomicUsize,
    /// How many times a hierarchy walk read rows, for the scan's
    /// once-per-parent test.
    #[cfg(test)]
    hierarchy_reads: std::sync::atomic::AtomicUsize,
    /// How many rows those reads returned.
    #[cfg(test)]
    hierarchy_rows: std::sync::atomic::AtomicUsize,
}

/// The library rows and each library's options that visibility and rating
/// evaluations read, from [`ItemVisibility::rating_libraries`]: the database's
/// cached library set ([`ferrofin_db::row_cache`]). A batch job that evaluates
/// one item at a time reads them once and passes them along.
pub(crate) struct RatingLibraries {
    set: Arc<LibrarySet>,
}

impl ItemVisibility {
    /// Creates a policy evaluator over the same database and item store as the library.
    #[must_use]
    pub fn new(
        db: Database,
        items: Arc<dyn ItemRepository>,
        localization: Arc<dyn LocalizationManager>,
        data_path: String,
    ) -> Self {
        Self {
            db,
            items,
            localization,
            data_path,
            paths: crate::virtual_paths::VirtualPathExpander::identity(),
            #[cfg(test)]
            library_loads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            hierarchy_reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            hierarchy_rows: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// How many times the library rows were read.
    #[cfg(test)]
    pub(crate) fn library_loads(&self) -> usize {
        self.library_loads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many times a hierarchy walk read rows ([`repository::hierarchy`],
    /// [`repository::reachable`]).
    #[cfg(test)]
    pub(crate) fn hierarchy_reads(&self) -> usize {
        self.hierarchy_reads
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many rows the hierarchy walks read.
    #[cfg(test)]
    pub(crate) fn hierarchy_rows(&self) -> usize {
        self.hierarchy_rows
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Expands the portable data and metadata paths stored in adopted databases.
    #[must_use]
    pub fn with_virtual_paths(mut self, paths: crate::virtual_paths::VirtualPathExpander) -> Self {
        self.paths = paths;
        self
    }

    /// Evaluates rows together, preserving input order. `standalone` includes
    /// parent and collection access; false is the parent-browse `IsVisible` rule.
    ///
    /// # Errors
    /// Returns storage errors or an error for cyclic hierarchy/channel corruption.
    pub async fn visible(
        &self,
        items: &[BaseItemEntity],
        user: &UserEntity,
        standalone: bool,
    ) -> Result<Vec<bool>, ServiceError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let libraries = self.rating_libraries().await?;
        // A repeated id is one context row (`Context::row`: the last copy, as the
        // map keeps it), so it takes no slot of the context and one answer.
        let mut seen = HashSet::new();
        let distinct: Vec<&BaseItemEntity> = items
            .iter()
            .rev()
            .filter(|item| seen.insert(row_id(item)))
            .collect();
        let context = self
            .load_known(distinct.iter().copied(), &[], Some(user), &libraries.set)
            .await?;
        let answers = distinct
            .iter()
            .map(|item| {
                let id = row_id(item);
                let item = context.row(item);
                let answer = if standalone {
                    context.standalone(item)?
                } else {
                    context.visible(item, false)?
                };
                Ok((id, answer))
            })
            .collect::<Result<HashMap<_, _>, ServiceError>>()?;
        Ok(items
            .iter()
            .map(|item| answers.get(&row_id(item)).copied().unwrap_or(false))
            .collect())
    }

    /// `LibraryManager.GetItemById(id, user)`: the item when `user` may see it standalone, else
    /// `None`. The item and the chain above it come in one read, so with the policy and library
    /// rows cached the check reads nothing more (gl-973).
    ///
    /// # Errors
    /// Returns storage errors or an error for cyclic hierarchy/channel corruption.
    pub async fn visible_item(
        &self,
        id: Uuid,
        user: &UserEntity,
    ) -> Result<Option<BaseItemEntity>, ServiceError> {
        Ok(self
            .visible_item_in(id, user, false)
            .await?
            .map(|(item, _)| item))
    }

    /// [`Self::visible_item`], with the rows the check read: the item's chain, item
    /// included, without the placeholder row or a row of an unknown stored `Type` and with
    /// their paths expanded, as `ItemRepository::retrieve_item` returns them. A caller takes
    /// a row above the item from it instead of reading that row again (gl-982).
    ///
    /// # Errors
    /// Returns storage errors or an error for cyclic hierarchy/channel corruption.
    pub async fn visible_item_with_chain(
        &self,
        id: Uuid,
        user: &UserEntity,
    ) -> Result<Option<(BaseItemEntity, Vec<BaseItemEntity>)>, ServiceError> {
        self.visible_item_in(id, user, true).await
    }

    /// [`Self::visible_item`]'s check; `keep_chain` hands the chain back too, for
    /// [`Self::visible_item_with_chain`].
    async fn visible_item_in(
        &self,
        id: Uuid,
        user: &UserEntity,
        keep_chain: bool,
    ) -> Result<Option<(BaseItemEntity, Vec<BaseItemEntity>)>, ServiceError> {
        // `ItemRepository::retrieve_item`'s rows: never the nil id or the placeholder row
        // (`ferrofin_db::PLACEHOLDER_ITEM_ID`, `00000000-0000-0000-0000-000000000001`).
        let placeholder = Uuid::from_u128(1);
        if id.is_nil() || id == placeholder {
            return Ok(None);
        }
        let mut chain = repository::reachable(&self.db, &[id]).await?;
        let Some(index) = chain.iter().position(|row| row_id(row) == id) else {
            return Ok(None);
        };
        if !crate::item_repository::has_known_type(&chain[index]) {
            return Ok(None);
        }
        let libraries = self.rating_libraries().await?;
        let context = self
            .load_known(
                std::slice::from_ref(&chain[index]),
                &chain,
                Some(user),
                &libraries.set,
            )
            .await?;
        let visible = context.standalone(context.row(&chain[index]))?;
        drop(context);
        if !visible {
            return Ok(None);
        }
        // The check borrowed the chain: the item is taken out of it, and copied only when the
        // chain is handed back too. Both are handed out as `ItemRepository::retrieve_item`
        // hands rows out, with the path expanded (`BaseItemMapper.Map`), after the check,
        // which reads the stored rows.
        let (mut item, mut kept) = if keep_chain {
            let item = chain[index].clone();
            chain.retain(|row| {
                row_id(row) != placeholder && crate::item_repository::has_known_type(row)
            });
            (item, chain)
        } else {
            (chain.swap_remove(index), Vec::new())
        };
        for row in std::iter::once(&mut item).chain(&mut kept) {
            self.paths.expand_in_place(&mut row.path);
        }
        Ok(Some((item, kept)))
    }

    /// Whether `Folder.AddChildrenFromCollection`'s walk reaches each of
    /// `found` for `user`, from one read of their rows and the chain above
    /// them: a linked one (`true`) when it passes `IsVisible(user)` and, when
    /// in `per_user` (only box sets and playlists link it), their
    /// `GetLinkedChildren(user)` check against the user's root children
    /// ([`Context::linked_allowed`]); one found in a root's physical tree
    /// (`false`) when it and the folders above it up to the nearest of `roots`
    /// pass ([`Context::reached`]): with `owners` (it is a link owner the walk
    /// would descend into) no music album is among those folders, and without
    /// it (it holds songs) the folders below such an album are not tested. An
    /// id with no row has no answer.
    ///
    /// # Errors
    /// Returns storage errors or an error for cyclic hierarchy/channel corruption.
    pub(crate) async fn reached_ids(
        &self,
        found: &[(Uuid, bool)],
        user: &UserEntity,
        roots: &HashSet<Uuid>,
        per_user: &HashSet<Uuid>,
        owners: bool,
    ) -> Result<HashMap<Uuid, bool>, ServiceError> {
        if found.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<Uuid> = found.iter().map(|(id, _)| *id).collect();
        #[cfg(test)]
        self.hierarchy_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let chain = repository::reachable(&self.db, &ids).await?;
        let linked: HashMap<Uuid, bool> = found.iter().copied().collect();
        let items: Vec<&BaseItemEntity> = chain
            .iter()
            .filter(|row| linked.contains_key(&row_id(row)))
            .collect();
        let libraries = self.rating_libraries().await?;
        let context = self
            .load_known(items.iter().copied(), &chain, Some(user), &libraries.set)
            .await?;
        let open = if per_user.is_empty() {
            HashSet::new()
        } else {
            context.root_children()?
        };
        let (mut seen, mut reached) = (HashMap::new(), HashMap::new());
        for item in items {
            let id = row_id(item);
            let item = context.row(item);
            let kept = if linked[&id] {
                (!per_user.contains(&id) || context.linked_allowed(item, &open)?)
                    && context.visible(item, false)?
            } else {
                context.reached(item, roots, &mut seen, owners)?
            };
            reached.insert(id, kept);
        }
        Ok(reached)
    }

    /// `Folder.GetRecursiveChildren(user, …)`'s walk below `parent`: the
    /// descendant query's roots without the folders `user` cannot see
    /// ([`crate::item_repository::descendant_roots`]).
    ///
    /// # Errors
    /// Returns storage errors or an error for cyclic hierarchy/channel corruption.
    pub(crate) async fn descendant_roots(
        &self,
        parent: Uuid,
        user: &UserEntity,
    ) -> Result<DescendantQueryRoots, ServiceError> {
        crate::item_repository::descendant_roots(&self.db, parent, Some((self, user))).await
    }

    /// The rows of the descendant query over `roots` (from
    /// [`Self::descendant_roots`]) that `Folder.GetRecursiveChildren(user, …)`
    /// reaches: the query takes each closure root's physical tree whole, and
    /// the walk descends only into the folders `user` can see. A row stays
    /// when its parent is reached ([`Self::reached_ids`]) or a root links it.
    /// Of `IsVisible`'s rules only the parental ones (rating, unrated, tags)
    /// can hide the plain folders, artists, albums and series above a song:
    /// the library, channel, playlist and box set rules apply to rows that
    /// hold no song physically. So without them
    /// ([`Self::parental_can_reject`]) nothing is read.
    ///
    /// # Errors
    /// Returns storage errors or an error for cyclic hierarchy/channel corruption.
    pub(crate) async fn walked(
        &self,
        mut rows: Vec<BaseItemEntity>,
        roots: &DescendantQueryRoots,
        user: &UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        if !self.parental_can_reject(user, false).await? {
            return Ok(rows);
        }
        let walked_from: HashSet<Uuid> = roots.link_roots.iter().copied().collect();
        let parents: HashSet<Uuid> = rows
            .iter()
            .filter_map(|row| uuid(row.parent_id.as_deref()))
            .filter(|id| !walked_from.contains(id))
            .collect();
        let found: Vec<(Uuid, bool)> = parents.into_iter().map(|id| (id, false)).collect();
        let reached = self
            .reached_ids(&found, user, &walked_from, &HashSet::new(), false)
            .await?;
        let blocked = |row: &BaseItemEntity| {
            uuid(row.parent_id.as_deref()).is_some_and(|id| reached.get(&id) == Some(&false))
        };
        if !rows.iter().any(blocked) {
            return Ok(rows);
        }
        let linked: HashSet<Uuid> = repository::linked_children(&self.db, &roots.link_roots)
            .await?
            .iter()
            .filter_map(|(_, child)| uuid(Some(child)))
            .collect();
        rows.retain(|row| !blocked(row) || linked.contains(&row_id(row)));
        Ok(rows)
    }

    /// `BaseItem.IsParentalAllowed(user, skipAllowedTagsCheck)` for each row,
    /// preserving input order: the rating, unrated and tag rules with no
    /// folder or library access check. `Person.IsVisible(user)` is this with
    /// the allowed-tags check skipped (`base.IsVisible(user, true)`).
    ///
    /// # Errors
    /// Returns storage errors or an error for cyclic hierarchy corruption.
    pub async fn parentally_allowed(
        &self,
        items: &[BaseItemEntity],
        user: &UserEntity,
        skip_allowed_tags: bool,
    ) -> Result<Vec<bool>, ServiceError> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let libraries = self.rating_libraries().await?;
        let context = self.load(items, Some(user), &libraries.set).await?;
        items
            .iter()
            .map(|item| {
                let item = context.row(item);
                context.parental(item, skip_allowed_tags)
            })
            .collect()
    }

    /// Whether [`Self::parentally_allowed`] with the same `skip_allowed_tags`
    /// can reject any row for `user`. Only these of [`Context::parental`]'s
    /// rules can: a blocked tag, a rating above the user's limit (the sub-score
    /// is read only under one), a blocked unrated category
    /// ([`Context::block_unrated`]), and, unless skipped, the allowed tags.
    /// When none is set every row passes, so a caller may keep its ids without
    /// reading a row. Any stored entry in those preferences counts, even one
    /// the rule would ignore (blank or unparsable).
    ///
    /// # Errors
    /// Propagates a failed policy read.
    pub(crate) async fn parental_can_reject(
        &self,
        user: &UserEntity,
        skip_allowed_tags: bool,
    ) -> Result<bool, ServiceError> {
        if user.max_parental_rating_score.is_some() {
            return Ok(true);
        }
        let mut kinds = vec![
            PreferenceKind::BlockedTags,
            PreferenceKind::BlockUnratedItems,
        ];
        if !skip_allowed_tags {
            kinds.push(PreferenceKind::AllowedTags);
        }
        // Split as `load_known` splits each preference for `Context::preference`.
        Ok(repository::preferences(&self.db, &user.id)
            .await?
            .iter()
            .any(|(kind, value)| {
                kinds.iter().any(|k| i32::from(*k) == *kind)
                    && value.split(',').any(|v| !v.is_empty())
            }))
    }

    /// Drops the libraries whose options disable them (`LibraryOptions.Enabled`),
    /// for a read with no user. Any other row has no options and stays. Reads
    /// the cached library set, as the evaluator's own `Enabled` check does.
    ///
    /// # Errors
    /// Propagates repository failures.
    pub(crate) async fn without_disabled_libraries(
        &self,
        mut rows: Vec<BaseItemEntity>,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let libraries = self.rating_libraries().await?;
        rows.retain(|row| {
            libraries
                .set
                .options
                .get(&row_id(row))
                .is_none_or(|options| options.enabled)
        });
        Ok(rows)
    }

    /// Applies Folder.GetChildren's child visibility and, for playlists and
    /// collections, GetLinkedChildren's owner/library check. Root children are
    /// supplied by the secure UserRootFolder loader; all hierarchy reads are
    /// batched in one request-local context.
    ///
    /// # Errors
    /// Propagates repository failures and hierarchy corruption.
    pub async fn folder_children(
        &self,
        children: Vec<FolderChild>,
        user: &UserEntity,
        filter_linked: bool,
        roots: &[BaseItemEntity],
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        if children.is_empty() {
            return Ok(Vec::new());
        }
        let libraries = self.rating_libraries().await?;
        let context = self
            .load_known(
                children.iter().map(|child| &child.item).chain(roots),
                &[],
                Some(user),
                &libraries.set,
            )
            .await?;
        let root_ids: HashSet<_> = roots
            .iter()
            .filter(|root| crate::kinds::is_folder(kind(root)))
            .map(row_id)
            .collect();
        let keeps = |child: &FolderChild| -> Result<bool, ServiceError> {
            let item = context.row(&child.item);
            if child.linked && filter_linked && !context.linked_allowed(item, &root_ids)? {
                return Ok(false);
            }
            context.visible(item, false)
        };
        let kept = children
            .iter()
            .map(keeps)
            .collect::<Result<Vec<bool>, ServiceError>>()?;
        drop(context);
        // The check borrowed the children: the kept ones are moved out, not copied.
        Ok(children
            .into_iter()
            .zip(kept)
            .filter_map(|(child, kept)| kept.then_some(child.item))
            .collect())
    }

    /// `Playlist.IsVisible` for each of `playlists`, in input order, without
    /// the owner/share test the playlist manager answers itself: a shared
    /// playlist needs only 12.1's `HasParentalAllowedChild`, a playlist file
    /// `base.IsVisible(user) && HasParentalAllowedChild(user)`.
    ///
    /// # Errors
    /// Returns storage errors or an error for a cyclic hierarchy.
    pub async fn playlist_policy(
        &self,
        playlists: &[BaseItemEntity],
        user: &UserEntity,
    ) -> Result<Vec<bool>, ServiceError> {
        if playlists.is_empty() {
            return Ok(Vec::new());
        }
        let libraries = self.rating_libraries().await?;
        let context = self.load(playlists, Some(user), &libraries.set).await?;
        playlists
            .iter()
            .map(|playlist| {
                let row = context.row(playlist);
                if context.shared_playlist(row) {
                    context.has_parental_allowed_child(row, user)
                } else {
                    context.visible(row, false)
                }
            })
            .collect()
    }

    /// The playlists under `top_parents` (every one when none are named) that a
    /// listing leaves out for `user`: those failing `IsVisibleStandalone`, the
    /// check a playlist-only listing runs, so one rule answers both. A shared
    /// playlist is its owner's, its shares' and open access's, a playlist file
    /// takes base visibility, and each needs `HasParentalAllowedChild`.
    ///
    /// The listing excludes them by id, in the SQL that pages and counts it;
    /// the cost follows the playlists, not the library. Upstream runs no such
    /// check on a mixed query (`Folder.QueryRecursive` post-filters only a
    /// playlist- or box-set-only one), so this is a Jellyfin bug not ported
    /// (owner decision 2026-10-31, gl-831). An administrator keeps Jellyfin's
    /// answer: `IsVisible` has no administrator arm, but this exclusion does.
    ///
    /// # Errors
    /// Returns storage errors or an error for a cyclic hierarchy, which fails the
    /// listing as it fails the playlist-only one and the scope's own probe.
    pub(crate) async fn hidden_playlists(
        &self,
        user: &UserEntity,
        top_parents: &[Uuid],
    ) -> Result<Vec<Uuid>, ServiceError> {
        if crate::user_entity_ext::cached_permission(
            &self.db,
            &user.id,
            PermissionKind::IsAdministrator,
        )
        .await?
        {
            return Ok(Vec::new());
        }
        let playlists = repository::playlists(&self.db, top_parents).await?;
        let visible = self.visible(&playlists, user, true).await?;
        Ok(playlists
            .iter()
            .zip(visible)
            .filter(|(_, visible)| !visible)
            .map(|(playlist, _)| row_id(playlist))
            .collect())
    }

    /// [`Self::hidden_playlists`] of `playlists` alone, by the same rule: what a
    /// search asks of the few it found.
    ///
    /// # Errors
    /// As [`Self::hidden_playlists`].
    pub(crate) async fn hidden_playlists_among(
        &self,
        user: &UserEntity,
        playlists: &[Uuid],
    ) -> Result<HashSet<Uuid>, ServiceError> {
        if crate::user_entity_ext::cached_permission(
            &self.db,
            &user.id,
            PermissionKind::IsAdministrator,
        )
        .await?
        {
            return Ok(HashSet::new());
        }
        let playlists = self.items.retrieve_items(playlists).await?;
        let visible = self.visible(&playlists, user, true).await?;
        Ok(playlists
            .iter()
            .zip(visible)
            .filter(|(_, visible)| !visible)
            .map(|(playlist, _)| row_id(playlist))
            .collect())
    }

    /// 12.2 `UserViewManager.HasVisibleItem` (`UserViewManager.cs:161-176`):
    /// whether `user` can see at least one `kind` item (`Playlist` or
    /// `BoxSet`) whose `TopParentId` is one of `top_parent_ids`, wherever
    /// under it the item sits — a playlist file inside a music album counts.
    /// No top parents, no item, as upstream.
    ///
    /// The caller names the top parents: those of the user's root folders
    /// (`folders.SelectMany(GetTopParentIds)`, see
    /// [`Self::has_visible_root_item`]). A probe naming none would be scoped
    /// to the user's views, which is the scope this answer decides.
    ///
    /// It reads ids only, seeking a `(Type, TopParentId)` index;
    /// `items.Any(item => item.IsVisible(user))` then checks them in doubling
    /// batches (1, 2, 4, …), so the common answer costs one row and a library
    /// of hidden ones a handful of visibility loads rather than one per item.
    ///
    /// # Errors
    /// Returns storage errors or an error for a cyclic hierarchy.
    pub async fn has_visible_item(
        &self,
        kind: BaseItemKind,
        user: &UserEntity,
        top_parent_ids: &[Uuid],
    ) -> Result<bool, ServiceError> {
        if top_parent_ids.is_empty() {
            return Ok(false);
        }
        let ids = self
            .items
            .get_item_ids(&crate::user_view_manager::visible_item_query(
                kind,
                user,
                top_parent_ids.to_vec(),
            ))
            .await?;
        let (mut start, mut size) = (0, 1);
        while start < ids.len() {
            let end = (start + size).min(ids.len());
            let rows = self.items.retrieve_items(&ids[start..end]).await?;
            if self.visible(&rows, user, false).await?.contains(&true) {
                return Ok(true);
            }
            (start, size) = (end, size * 2);
        }
        Ok(false)
    }

    /// [`Self::has_visible_item`] over the top parents of the root folders
    /// `user` can see, the libraries and the playlists folder — the question
    /// `GetUserViews` asks before it lists a playlists or boxsets library.
    ///
    /// # Errors
    /// Returns storage errors or an error for a cyclic hierarchy.
    pub async fn has_visible_root_item(
        &self,
        kind: BaseItemKind,
        user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        let top_parents =
            crate::item_repository::root_folder_top_parents(&self.db, &self.paths, user).await?;
        self.has_visible_item(kind, user, &top_parents).await
    }

    /// Recomputes persisted parental scores from effective custom/official ratings
    /// and inherited metadata country, matching `BaseItem.OnMetadataChanged`.
    ///
    /// # Errors
    /// Returns storage errors or an error for a cyclic hierarchy.
    pub async fn update_rating_scores(
        &self,
        items: &mut [BaseItemEntity],
    ) -> Result<(), ServiceError> {
        self.update_rating_scores_with(items, None).await
    }

    /// [`Self::update_rating_scores`] over `libraries` read earlier with
    /// [`Self::rating_libraries`], so a batch job that scores one item at a
    /// time (the library scan) reads the libraries and their options once.
    /// The library rows are the snapshot `libraries` took, as the scan's
    /// library policy is.
    ///
    /// `ancestors` carries the rows above the items from one call to the
    /// next (gl-1252): a call reads only the part of its items' chain that
    /// `ancestors` lacks, then keeps the rows above its own items and nothing
    /// else, so the episodes of a season, scored one after another, read
    /// their chain once. An item is never above itself, so a job that saves
    /// each parent before scoring its children reads every parent after its
    /// save. A caller empties `ancestors` when a row in it may have been
    /// written since; an error empties it too. The rows are for the next
    /// call alone: one this read holds only the columns the checks read
    /// ([`repository::hierarchy`]), every other at its default.
    ///
    /// # Errors
    /// Returns storage errors or an error for a cyclic hierarchy.
    pub(crate) async fn update_rating_scores_in(
        &self,
        items: &mut [BaseItemEntity],
        libraries: &RatingLibraries,
        ancestors: &mut Vec<BaseItemEntity>,
    ) -> Result<(), ServiceError> {
        self.update_rating_scores_with(items, Some((libraries, ancestors)))
            .await
    }

    /// Reads the library rows, each library's options and its stored
    /// physical locations, which every visibility and rating evaluation needs,
    /// and the view and playlists-folder rows an unscoped query's scope reads
    /// ([`library_set`]).
    ///
    /// # Errors
    /// Returns storage errors.
    pub(crate) async fn rating_libraries(&self) -> Result<RatingLibraries, ServiceError> {
        #[cfg(test)]
        if self.db.cached_libraries().is_none() {
            self.library_loads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(RatingLibraries {
            set: library_set(&self.db, &self.paths).await?,
        })
    }

    async fn update_rating_scores_with(
        &self,
        items: &mut [BaseItemEntity],
        batch: Option<(&RatingLibraries, &mut Vec<BaseItemEntity>)>,
    ) -> Result<(), ServiceError> {
        if items.is_empty() {
            return Ok(());
        }
        let read;
        let mut unkept = Vec::new();
        let (libraries, ancestors) = if let Some(batch) = batch {
            batch
        } else {
            read = self.rating_libraries().await?;
            (&read, &mut unkept)
        };
        // Taken while the context borrows them; the rows above `items` go back.
        let mut known = std::mem::take(ancestors);
        // Scored over the rows as passed in, then written: the context borrows them.
        let (scores, (kept, fresh)) = {
            let context = self
                .load_known(items.iter(), &known, None, &libraries.set)
                .await?;
            let scores = items
                .iter()
                .map(|item| context.rating_score(context.row(item)))
                .collect::<Result<Vec<_>, ServiceError>>()?;
            (scores, context.into_ancestors(items))
        };
        known.retain(|row| kept.contains(&row_id(row)));
        known.extend(fresh);
        *ancestors = known;
        for (item, score) in items.iter_mut().zip(scores) {
            item.unrated_type = Some(
                crate::kinds::unrated_item(kind(item), uuid(item.channel_id.as_deref()).is_some())
                    .json_name()
                    .into_owned(),
            );
            item.inherited_parental_rating_value = score.map(|score| i64::from(score.score));
            item.inherited_parental_rating_sub_value =
                score.and_then(|score| score.sub_score.map(i64::from));
        }
        Ok(())
    }

    /// [`rating_to_items`](ferrofin_providers::metadata_merge::rating_to_items)
    /// for a box set or playlist: the least restrictive of its members'
    /// ratings, scored against its `GetPreferredMetadataCountryCode()`, in
    /// link order; its own rating when no member is rated.
    ///
    /// # Errors
    /// Returns storage errors or an error for a cyclic hierarchy.
    pub async fn rating_to_items(
        &self,
        container: &BaseItemEntity,
    ) -> Result<Option<String>, ServiceError> {
        let ratings = repository::member_ratings(&self.db, row_id(container)).await?;
        let libraries = self.rating_libraries().await?;
        let context = self
            .load(std::slice::from_ref(container), None, &libraries.set)
            .await?;
        let row = context.row(container);
        let country = context.metadata_country(row)?;
        Ok(ferrofin_providers::metadata_merge::rating_to_items(
            container.official_rating.as_deref(),
            ratings.iter().map(Option::as_deref),
            |rating| self.localization.get_rating_score(rating, country),
        )
        .map(str::to_owned))
    }

    /// Reads `wanted` and everything `rows` and those rows refer to up the hierarchy, and box
    /// sets' members, into `rows` and `links`. `examined` holds the rows whose references were
    /// already followed, so a later call reads only what its own `wanted` adds. The rows it
    /// reads carry only the columns the checks read ([`repository::hierarchy`]).
    async fn load_hierarchy(
        &self,
        rows: &mut HashMap<Uuid, RowRef<'_>>,
        links: &mut HashMap<Uuid, Vec<Uuid>>,
        examined: &mut HashSet<Uuid>,
        mut wanted: HashSet<Uuid>,
    ) -> Result<(), ServiceError> {
        let mut requested: HashSet<Uuid> = rows.keys().chain(&wanted).copied().collect();
        // Each round batches all new references, including nested collections.
        // Missing references are remembered, so they cannot cause repeated reads.
        loop {
            if !wanted.is_empty() {
                // The whole chain above `wanted` in one read. A reference it could not follow (a
                // missing row) is asked for once more, by itself, in the next round.
                #[cfg(test)]
                self.hierarchy_reads
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                for row in
                    repository::hierarchy(&self.db, &wanted.drain().collect::<Vec<_>>()).await?
                {
                    #[cfg(test)]
                    self.hierarchy_rows
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // What the caller passed (an item with unsaved changes, the cached libraries) wins.
                    rows.entry(row_id(&row))
                        .or_insert_with(|| RowRef::Owned(Box::new(row)));
                }
            }
            let fresh: Vec<_> = rows
                .keys()
                .filter(|id| !examined.contains(*id))
                .copied()
                .collect();
            if fresh.is_empty() {
                break;
            }
            let containers: Vec<_> = fresh
                .iter()
                .filter(|id| kind(&rows[id]) == BaseItemKind::BoxSet)
                .copied()
                .collect();
            for (parent, child) in repository::linked_children(&self.db, &containers).await? {
                if let (Some(parent), Some(child)) = (uuid(Some(&parent)), uuid(Some(&child))) {
                    links.entry(parent).or_default().push(child);
                }
            }
            for id in fresh {
                examined.insert(id);
                let row = &rows[&id];
                for next in references(row).chain(links.get(&id).into_iter().flatten().copied()) {
                    // A row the last read brought in is not asked for again.
                    if !rows.contains_key(&next) && requested.insert(next) {
                        wanted.insert(next);
                    }
                }
            }
        }
        Ok(())
    }

    /// Every reader sees the expanded path; a borrowed row is copied only when it changes.
    fn expand_paths(&self, rows: &mut HashMap<Uuid, RowRef<'_>>) {
        for row in rows.values_mut() {
            let expanded = match row.path.as_deref().map(|path| self.paths.expand_cow(path)) {
                Some(Cow::Owned(path)) => Some(path),
                _ => None,
            };
            if let Some(path) = expanded {
                row.to_mut().path = Some(path);
            }
        }
    }

    /// The member half of `Playlist.HasParentalAllowedChild` (v12.4 `Playlist.cs:261-271`) for
    /// each of `playlists`: no member, or one passing `IsParentalAllowed(user, true)`. Only a
    /// rating-limited user asks it. The member ids are read at once; the members and the chains
    /// above them in doubling batches (1, 2, 4, …) across the playlists still undecided, as
    /// `linkedItems.Any` stops at the first allowed one, so the common playlist reads one member
    /// rather than all of them (gl-1261). A link to a missing item is no member, as in
    /// `GetLinkedChildren`. Members are taken in the order `LinkedChildren` returns them; the
    /// answer does not depend on it. A member that fails its check (a cyclic chain) is that
    /// playlist's answer, returned only when a check asks for it, as the check that asked one
    /// member at a time did.
    async fn parental_members(
        &self,
        context: &mut Context<'_>,
        examined: &mut HashSet<Uuid>,
        playlists: &[Uuid],
    ) -> Result<(), ServiceError> {
        let mut members: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        for (parent, child) in repository::linked_children(&self.db, playlists).await? {
            if let (Some(parent), Some(child)) = (uuid(Some(&parent)), uuid(Some(&child))) {
                members.entry(parent).or_default().push(child);
            }
        }
        // Each undecided playlist, the first of its members not checked yet, and whether one of
        // those checked exists.
        let mut pending: Vec<(Uuid, usize, bool)> =
            playlists.iter().map(|id| (*id, 0, false)).collect();
        let mut size = 1;
        while !pending.is_empty() {
            let batch = |id: &Uuid, start: usize| {
                let ids = members.get(id).map_or(&[][..], Vec::as_slice);
                &ids[start.min(ids.len())..(start + size).min(ids.len())]
            };
            let wanted = pending
                .iter()
                .flat_map(|(id, start, _)| batch(id, *start))
                .filter(|id| !context.rows.contains_key(*id))
                .copied()
                .collect();
            self.load_hierarchy(&mut context.rows, &mut context.links, examined, wanted)
                .await?;
            self.expand_paths(&mut context.rows);
            let mut next = Vec::new();
            for (id, start, mut found) in pending {
                // An error stays this playlist's answer, for a check that asks it.
                let mut answer = None;
                for member in batch(&id, start).iter().filter_map(|m| context.get(m)) {
                    found = true;
                    match context.parental(member, true) {
                        Ok(false) => {}
                        decided => {
                            answer = Some(decided);
                            break;
                        }
                    }
                }
                let end = start + size;
                if answer.is_none() && end >= members.get(&id).map_or(0, Vec::len) {
                    answer = Some(Ok(!found));
                }
                match answer {
                    Some(answer) => {
                        context.parental_members.insert(id, answer);
                    }
                    None => next.push((id, end, found)),
                }
            }
            (pending, size) = (next, size * 2);
        }
        Ok(())
    }

    /// The context that evaluates `items` over `libraries` (from [`Self::rating_libraries`]).
    async fn load<'a>(
        &'a self,
        items: &'a [BaseItemEntity],
        user: Option<&'a UserEntity>,
        libraries: &'a LibrarySet,
    ) -> Result<Context<'a>, ServiceError> {
        self.load_known(items, &[], user, libraries).await
    }

    /// [`Self::load`] when the caller has read some of the hierarchy too: `known` rows are
    /// not read again. The context borrows `items`, `known` and the library set's rows; it owns
    /// the rows [`Self::load_hierarchy`] reads, and a copy of a borrowed row only when its stored
    /// path holds a virtual-path token to expand.
    async fn load_known<'a>(
        &'a self,
        items: impl IntoIterator<Item = &'a BaseItemEntity>,
        known: &'a [BaseItemEntity],
        user: Option<&'a UserEntity>,
        libraries: &'a LibrarySet,
    ) -> Result<Context<'a>, ServiceError> {
        let (permissions, preferences) = if let Some(user) = user {
            (
                repository::permissions(&self.db, &user.id).await?,
                repository::preferences(&self.db, &user.id).await?,
            )
        } else {
            (Vec::new(), Vec::new())
        };
        let mut rows: HashMap<Uuid, RowRef<'a>> = libraries
            .rows
            .iter()
            .chain(items)
            .map(|row| (row_id(row), RowRef::Borrowed(row)))
            .collect();
        for row in known.iter().chain(&libraries.ancestors) {
            rows.entry(row_id(row)).or_insert(RowRef::Borrowed(row));
        }
        let (mut links, mut examined) = (HashMap::new(), HashSet::new());
        self.load_hierarchy(&mut rows, &mut links, &mut examined, HashSet::new())
            .await?;
        self.expand_paths(&mut rows);
        // Each library's list, expanded once for every path match of this context. A caller's
        // copy of a library row stands in for the set's here as in `rows`, so a list is taken
        // from the set only for the `Data` it was parsed from.
        let library_locations = libraries
            .rows
            .iter()
            .map(|cached| {
                let id = row_id(cached);
                let data = &rows[&id].data;
                let locations = match libraries.physical_locations.get(&id) {
                    Some(stored) if *data == cached.data => stored
                        .iter()
                        .map(|path| self.paths.expand_cow(path))
                        .collect(),
                    _ => stored_physical_locations(data.as_deref())
                        .iter()
                        .map(|path| Cow::Owned(self.paths.expand(path)))
                        .collect(),
                };
                (id, locations)
            })
            .collect();
        let mut playlists = HashMap::new();
        let playlist_ids: Vec<_> = rows
            .iter()
            .filter(|(_, row)| kind(row) == BaseItemKind::Playlist)
            .map(|(id, _)| *id)
            .collect();
        if let Some(user) = user {
            for (id, owner, open, shared) in
                repository::playlist_access(&self.db, &user.id, &playlist_ids).await?
            {
                if let Some(id) = uuid(Some(&id)) {
                    playlists.insert(
                        id,
                        open || shared || uuid(owner.as_deref()) == uuid(Some(&user.id)),
                    );
                }
            }
        }
        let mut context = Context {
            service: self,
            user,
            rows,
            library_locations,
            links,
            libraries,
            playlists,
            parental_members: HashMap::new(),
            permissions: permissions.into_iter().collect(),
            preferences: preferences
                .into_iter()
                .map(|(k, v)| {
                    (
                        k,
                        v.split(',')
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect(),
                    )
                })
                .collect(),
        };
        if user.is_some_and(|user| user.max_parental_rating_score.is_some()) {
            self.parental_members(&mut context, &mut examined, &playlist_ids)
                .await?;
        }
        Ok(context)
    }
}

/// The rule the provider manager's refresh stores an item's parental score by,
/// the one the scan and a metadata edit use.
#[async_trait::async_trait]
impl ferrofin_traits::providers::ParentalRatingScorer for ItemVisibility {
    async fn update_rating_scores(&self, items: &mut [BaseItemEntity]) -> Result<(), ServiceError> {
        ItemVisibility::update_rating_scores(self, items).await
    }
}

/// The library set ([`LibrarySet`]): the cached one while it is live, else read
/// and cached, so the first reader after a write or a TTL lapse reads it for
/// the readers after it (gl-1399), as upstream holds the libraries and their
/// options in memory. The visibility check and the query scope's readers take
/// it here.
///
/// # Errors
/// Returns storage errors.
pub(crate) async fn library_set(
    db: &Database,
    paths: &crate::virtual_paths::VirtualPathExpander,
) -> Result<Arc<LibrarySet>, ServiceError> {
    if let Some(set) = db.cached_libraries() {
        return Ok(set);
    }
    // Begun before the reads: a library written meanwhile keeps this set out of the cache.
    let load = db.begin_library_load();
    let (rows, views) = repository::libraries(db).await?;
    let mut options = HashMap::new();
    // Read the existing options without GetVirtualFolders, which also heals
    // library rows and would turn an authorization read into a mutation.
    for row in &rows {
        if let Some(path) = paths.expand_opt(row.path.as_deref()) {
            options.insert(
                row_id(row),
                crate::virtual_folder_manager::FerrofinVirtualFolderManager::read_options(
                    std::path::Path::new(&path),
                    paths,
                )
                .await,
            );
        }
    }
    // The rows above the libraries (the user root, the root folder), where every walk ends.
    let library_ids: HashSet<Uuid> = rows.iter().map(row_id).collect();
    let above: Vec<Uuid> = rows
        .iter()
        .flat_map(references)
        .filter(|id| !library_ids.contains(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let ancestors = if above.is_empty() {
        Vec::new()
    } else {
        repository::reachable(db, &above).await?
    };
    let physical_locations = rows
        .iter()
        .map(|row| (row_id(row), stored_physical_locations(row.data.as_deref())))
        .collect();
    Ok(load.store(LibrarySet {
        rows,
        views,
        ancestors,
        options,
        physical_locations,
    }))
}

/// A [`Context`] row: borrowed from the caller or the library set, or owned. The owned row is
/// boxed so a map slot is two words, not a whole entity as `Cow<BaseItemEntity>`'s is, when
/// nearly every row of a large folder is borrowed (gl-1493).
enum RowRef<'a> {
    Borrowed(&'a BaseItemEntity),
    Owned(Box<BaseItemEntity>),
}

const _: () = assert!(std::mem::size_of::<RowRef<'static>>() <= 16);

impl RowRef<'_> {
    /// The row, copied first when it is borrowed: `Cow::to_mut`.
    fn to_mut(&mut self) -> &mut BaseItemEntity {
        if let Self::Borrowed(row) = *self {
            *self = Self::Owned(Box::new(row.clone()));
        }
        match self {
            Self::Owned(row) => row,
            Self::Borrowed(_) => unreachable!("made owned above"),
        }
    }
}

impl std::ops::Deref for RowRef<'_> {
    type Target = BaseItemEntity;

    fn deref(&self) -> &BaseItemEntity {
        match self {
            Self::Borrowed(row) => row,
            Self::Owned(row) => row,
        }
    }
}

struct Context<'a> {
    service: &'a ItemVisibility,
    user: Option<&'a UserEntity>,
    /// Every row the checks read, by id, its path expanded: borrowed from the caller and the
    /// library set, owned when [`ItemVisibility::load_hierarchy`] read it (with the checks'
    /// columns alone) or its path changed.
    rows: HashMap<Uuid, RowRef<'a>>,
    /// Every library's id, in the set's order, with its `PhysicalLocationsList` expanded.
    library_locations: Vec<(Uuid, Vec<Cow<'a, str>>)>,
    links: HashMap<Uuid, Vec<Uuid>>,
    /// The library set the rows above were read with; its `options` are each library's.
    libraries: &'a LibrarySet,
    playlists: HashMap<Uuid, bool>,
    /// For a rating-limited user, each playlist's member test from
    /// [`ItemVisibility::parental_members`].
    parental_members: HashMap<Uuid, Result<bool, ServiceError>>,
    permissions: HashMap<i32, bool>,
    preferences: HashMap<i32, Vec<String>>,
}

/// The rows `row` refers to up its hierarchy: the columns [`repository::reachable`] and
/// [`repository::hierarchy`] walk.
fn references(row: &BaseItemEntity) -> impl Iterator<Item = Uuid> + '_ {
    [
        row.parent_id.as_deref(),
        row.owner_id.as_deref(),
        row.channel_id.as_deref(),
        row.season_id.as_deref(),
        row.series_id.as_deref(),
    ]
    .into_iter()
    .filter_map(uuid)
}

fn uuid(value: Option<&str>) -> Option<Uuid> {
    value
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| !id.is_nil())
}
fn row_id(item: &BaseItemEntity) -> Uuid {
    uuid(Some(&item.id)).unwrap_or_default()
}
fn kind(item: &BaseItemEntity) -> BaseItemKind {
    kind_from_type_name(&item.type_).unwrap_or(BaseItemKind::Folder)
}
fn data(item: &BaseItemEntity) -> Value {
    item.data
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}
fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.is_empty())
}

impl Context<'_> {
    /// The row with id `id`.
    fn get(&self, id: &Uuid) -> Option<&BaseItemEntity> {
        self.rows.get(id).map(|row| &**row)
    }

    /// The context's row for `item`'s id, path expanded; `item` itself when it has none.
    fn row<'r>(&'r self, item: &'r BaseItemEntity) -> &'r BaseItemEntity {
        self.get(&row_id(item)).unwrap_or(item)
    }

    /// The rows above `items` by the references [`ItemVisibility::load_hierarchy`] follows, short
    /// of the library set's: the ids of those borrowed from the caller's `known` rows, and those
    /// this context owns. One it read holds only the columns the checks read.
    fn into_ancestors(mut self, items: &[BaseItemEntity]) -> (HashSet<Uuid>, Vec<BaseItemEntity>) {
        let mut seen: HashSet<Uuid> = items
            .iter()
            .chain(&self.libraries.rows)
            .chain(&self.libraries.ancestors)
            .map(row_id)
            .collect();
        let mut next: Vec<Uuid> = items.iter().flat_map(references).collect();
        let (mut borrowed, mut owned) = (HashSet::new(), Vec::new());
        while let Some(id) = next.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(row) = self.rows.remove(&id) else {
                continue;
            };
            next.extend(references(&row));
            match row {
                RowRef::Borrowed(_) => {
                    borrowed.insert(id);
                }
                RowRef::Owned(row) => owned.push(*row),
            }
        }
        (borrowed, owned)
    }

    fn preference(&self, kind: PreferenceKind) -> &[String] {
        self.preferences
            .get(&i32::from(kind))
            .map_or(&[], Vec::as_slice)
    }

    fn folder_allowed(&self, id: Uuid, channel: bool) -> bool {
        let (blocked, enabled, all) = if channel {
            (
                PreferenceKind::BlockedChannels,
                PreferenceKind::EnabledChannels,
                PermissionKind::EnableAllChannels,
            )
        } else {
            (
                PreferenceKind::BlockedMediaFolders,
                PreferenceKind::EnabledFolders,
                PermissionKind::EnableAllFolders,
            )
        };
        // `GetPreferenceValues<Guid>`: each value parsed as .NET parses a GUID,
        // and the ones that do not parse dropped, so a blocked list of only
        // those counts as empty.
        let parsed = |kind| {
            self.preference(kind)
                .iter()
                .filter_map(|v| ferrofin_util::guid_extensions::parse_dotnet_guid(v))
        };
        let mut blocked = parsed(blocked).peekable();
        if blocked.peek().is_some() {
            return !blocked.any(|v| v == id);
        }
        self.permissions
            .get(&i32::from(all))
            .copied()
            .unwrap_or(false)
            || parsed(enabled).any(|v| v == id)
    }

    fn chain<'a>(
        &'a self,
        item: &'a BaseItemEntity,
        display: bool,
    ) -> Result<Vec<&'a BaseItemEntity>, ServiceError> {
        let mut chain = vec![item];
        let mut seen = HashSet::from([row_id(item)]);
        let mut current = item;
        loop {
            let next = if display {
                match kind(current) {
                    BaseItemKind::Episode => current.season_id.as_deref(),
                    BaseItemKind::Season => current.series_id.as_deref(),
                    _ => current.parent_id.as_deref(),
                }
            } else {
                current.parent_id.as_deref()
            };
            let Some(parent) = uuid(next).and_then(|id| self.get(&id)) else {
                break;
            };
            if !seen.insert(row_id(parent)) {
                return Err(ServiceError::backend("cycle in item visibility ancestry"));
            }
            chain.push(parent);
            current = parent;
        }
        Ok(chain)
    }

    /// The row `LibraryManager.GetCollectionFolders` matches for `item`: the
    /// first library up its parent (else owner) chain, or the topmost row
    /// below the aggregate root.
    fn collection_root<'r>(
        &'r self,
        item: &'r BaseItemEntity,
    ) -> Result<&'r BaseItemEntity, ServiceError> {
        let mut current = item;
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(row_id(current)) {
                return Err(ServiceError::backend("cycle in item visibility ownership"));
            }
            if kind(current) == BaseItemKind::CollectionFolder {
                return Ok(current);
            }
            let parent = uuid(current.parent_id.as_deref()).and_then(|id| self.get(&id));
            if parent.is_some_and(|r| kind(r) == BaseItemKind::AggregateFolder) {
                return Ok(current);
            }
            let next =
                parent.or_else(|| uuid(current.owner_id.as_deref()).and_then(|id| self.get(&id)));
            let Some(next) = next else {
                return Ok(current);
            };
            current = next;
        }
    }

    fn libraries(&self, item: &BaseItemEntity) -> Result<Vec<Uuid>, ServiceError> {
        let current = self.collection_root(item)?;
        if kind(current) == BaseItemKind::CollectionFolder {
            return Ok(vec![row_id(current)]);
        }
        let Some(path) = nonempty(current.path.as_deref()) else {
            return Ok(Vec::new());
        };
        Ok(self
            .library_locations
            .iter()
            .filter(|(id, locations)| {
                let row = &self.rows[id];
                row.path
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(path))
                    || locations.iter().any(|p| p.eq_ignore_ascii_case(path))
                    // `read_options` has already expanded these.
                    || self.libraries.options.get(id).is_some_and(|opts| {
                        opts.path_infos
                            .iter()
                            .any(|p| p.path.eq_ignore_ascii_case(path))
                    })
            })
            .map(|(id, _)| *id)
            .collect())
    }

    fn in_data_directory(&self, item: &BaseItemEntity) -> bool {
        let Some(path) = nonempty(item.path.as_deref()) else {
            return false;
        };
        // Paths may come from an adopted Windows database; compare components,
        // not a lexical prefix (data2 must not be treated as inside data).
        let base = self
            .service
            .data_path
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_lowercase();
        !base.is_empty()
            && path
                .replace('\\', "/")
                .to_lowercase()
                .starts_with(&(base + "/"))
    }

    fn shared_playlist(&self, item: &BaseItemEntity) -> bool {
        kind(item) == BaseItemKind::Playlist
            && (self.in_data_directory(item)
                || (nonempty(item.path.as_deref()).is_none()
                    && self.playlists.contains_key(&row_id(item))))
    }

    fn modern_boxset(&self, item: &BaseItemEntity) -> bool {
        kind(item) == BaseItemKind::BoxSet
            && (nonempty(item.path.as_deref()).is_none()
                || self.in_data_directory(item)
                || self.links.get(&row_id(item)).is_some_and(|v| !v.is_empty()))
    }

    /// The ids of what `UserRootFolder.GetChildren(user, true)` lists: the
    /// libraries and the playlists folder, the aggregate root's virtual child,
    /// that pass `IsVisible(user)`.
    fn root_children(&self) -> Result<HashSet<Uuid>, ServiceError> {
        let playlists = self.libraries.views.iter().filter(|row| {
            matches!(
                kind(row),
                BaseItemKind::PlaylistsFolder | BaseItemKind::ManualPlaylistsFolder
            )
        });
        let mut open = HashSet::new();
        for row in self.libraries.rows.iter().chain(playlists) {
            if self.visible(self.row(row), false)? {
                open.insert(row_id(row));
            }
        }
        Ok(open)
    }

    /// `Folder.GetLinkedChildren(user)`'s check on a box set's or playlist's
    /// linked `item` (`FilterLinkedChildrenPerUser`): an item by name passes;
    /// else its owner (`GetOwner() ?? item`) must, for a file path, belong to
    /// one of `open`, the ids of the user's root children
    /// (`GetCollectionFolders`), and otherwise pass `IsVisibleStandalone(user)`.
    fn linked_allowed(
        &self,
        item: &BaseItemEntity,
        open: &HashSet<Uuid>,
    ) -> Result<bool, ServiceError> {
        if crate::kinds::is_item_by_name(kind(item)) {
            return Ok(true);
        }
        // BaseItem.GetOwner is a single optional owner lookup.
        let owner = uuid(item.owner_id.as_deref())
            .and_then(|id| self.get(&id))
            .unwrap_or(item);
        if owner
            .path
            .as_deref()
            .filter(|path| !path.is_empty())
            .is_some_and(crate::media_info_resolver::is_file_protocol)
        {
            // GetCollectionFoldersInternal matches every root child, not only the libraries:
            // the playlists folder holds the data directory's playlists.
            Ok(open.contains(&row_id(self.collection_root(owner)?))
                || self.libraries(owner)?.iter().any(|id| open.contains(id)))
        } else {
            self.standalone(owner)
        }
    }

    /// `Folder.AddChildrenFromCollection`'s walk down to `item`, found in a
    /// root's physical tree: `item` and each folder above it, up to the
    /// nearest of `roots`, pass `IsVisible(user)`. A library's physical
    /// folder (a child of the aggregate root), whose children a
    /// `CollectionFolder` lists as its own, ends the walk untested. A music
    /// album above `item`, up to and including that root, takes only its
    /// `Tracks` (`MusicAlbum.GetEligibleChildrenForRecursiveChildren`), which
    /// `AddChildrenToList` collects below it with no visibility test and no
    /// link followed. So with `owner` (`item` is a folder the walk would
    /// descend into for its links) the album ends the walk, and without it
    /// (`item` holds songs) the folders below the album go untested. `seen`
    /// keeps each row's answer across calls.
    fn reached(
        &self,
        item: &BaseItemEntity,
        roots: &HashSet<Uuid>,
        seen: &mut HashMap<Uuid, bool>,
        owner: bool,
    ) -> Result<bool, ServiceError> {
        let chain = self.chain(item, false)?;
        // A folder below the rows tested so far failed IsVisible(user).
        let mut hidden = false;
        for (index, row) in chain.iter().enumerate() {
            let id = row_id(row);
            if index > 0 && kind(row) == BaseItemKind::MusicAlbum {
                if owner {
                    return Ok(false);
                }
                hidden = false;
            }
            let library_folder = chain
                .get(index + 1)
                .is_some_and(|parent| kind(parent) == BaseItemKind::AggregateFolder);
            if roots.contains(&id) || library_folder {
                return Ok(!hidden);
            }
            if hidden {
                continue;
            }
            let visible = if let Some(visible) = seen.get(&id) {
                *visible
            } else {
                let visible = self.visible(row, false)?;
                seen.insert(id, visible);
                visible
            };
            if !visible {
                if owner {
                    return Ok(false);
                }
                hidden = true;
            }
        }
        Ok(!hidden)
    }

    fn visible(&self, item: &BaseItemEntity, skip_allowed: bool) -> Result<bool, ServiceError> {
        let id = row_id(item);
        let user = self
            .user
            .ok_or_else(|| ServiceError::backend("missing visibility user"))?;
        if self.shared_playlist(item) {
            let shared = if let Some(allowed) = self.playlists.get(&id) {
                *allowed
            } else {
                let value = data(item);
                value
                    .get("OpenAccess")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || uuid(value.get("OwnerUserId").and_then(Value::as_str))
                        == uuid(Some(&user.id))
                    || value
                        .get("Shares")
                        .and_then(Value::as_array)
                        .is_some_and(|shares| {
                            shares.iter().any(|share| {
                                uuid(share.get("UserId").and_then(Value::as_str))
                                    == uuid(Some(&user.id))
                            })
                        })
            };
            return Ok(shared && self.has_parental_allowed_child(item, user)?);
        }
        if kind(item) == BaseItemKind::CollectionFolder
            && (!self.folder_allowed(id, false)
                || self.libraries.options.get(&id).is_some_and(|o| !o.enabled))
        {
            return Ok(false);
        }
        if kind(item) == BaseItemKind::Channel && !self.folder_allowed(id, true) {
            return Ok(false);
        }
        if !self.parental(item, skip_allowed || kind(item) == BaseItemKind::Person)? {
            return Ok(false);
        }
        if self.modern_boxset(item) {
            let children = self.links.get(&id).map_or(&[][..], Vec::as_slice);
            if children.is_empty() {
                return Ok(true);
            }
            let mut library_ids = HashSet::new();
            let value = data(item);
            if let Some(stored) = value.get("LibraryFolderIds").and_then(Value::as_array) {
                library_ids.extend(stored.iter().filter_map(|v| uuid(v.as_str())));
            } else {
                let mut queue = children.to_vec();
                let mut seen = HashSet::from([id]);
                while let Some(child) = queue.pop() {
                    if !seen.insert(child) {
                        continue;
                    }
                    if let Some(row) = self.get(&child) {
                        if kind(row) == BaseItemKind::BoxSet {
                            queue.extend(self.links.get(&child).into_iter().flatten());
                        } else {
                            library_ids.extend(self.libraries(row)?);
                        }
                    }
                }
            }
            // Upstream returns immediately when no linked library is known.
            if library_ids.is_empty() {
                return Ok(true);
            }
            let mut accessible = false;
            for library in library_ids {
                if let Some(row) = self.get(&library) {
                    accessible |= self.visible(row, false)?;
                }
            }
            // `BoxSet.IsVisible` applies the same member rule.
            if !accessible || !self.has_parental_allowed_child(item, user)? {
                return Ok(false);
            }
        }
        if kind(item) == BaseItemKind::Playlist {
            return self.has_parental_allowed_child(item, user);
        }
        Ok(true)
    }

    /// `Playlist.HasParentalAllowedChild` (v12.4 Playlist.cs:261-271): a
    /// rating-limited user sees a playlist only when it has no members or one
    /// of them passes `IsParentalAllowed(user, true)`. A playlist's answer comes
    /// from [`ItemVisibility::parental_members`]; a box set's members are all read
    /// already, for its library check.
    fn has_parental_allowed_child(
        &self,
        item: &BaseItemEntity,
        user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        if user.max_parental_rating_score.is_none() {
            return Ok(true);
        }
        if kind(item) == BaseItemKind::Playlist {
            return match self.parental_members.get(&row_id(item)) {
                Some(Ok(allowed)) => Ok(*allowed),
                Some(Err(ServiceError::Backend(why))) => Err(ServiceError::backend(why.clone())),
                Some(Err(other)) => Err(ServiceError::backend(other.to_string())),
                None => Err(ServiceError::backend(format!(
                    "members of playlist {} not read",
                    row_id(item)
                ))),
            };
        }
        let mut members = self
            .links
            .get(&row_id(item))
            .into_iter()
            .flatten()
            .filter_map(|id| self.get(id))
            .peekable();
        if members.peek().is_none() {
            return Ok(true);
        }
        for member in members {
            if self.parental(member, true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn standalone(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        if kind(item) == BaseItemKind::UserRootFolder {
            return Ok(true);
        }
        if !self.visible(item, false)? {
            return Ok(false);
        }
        if self.shared_playlist(item) || self.modern_boxset(item) {
            return Ok(true);
        }
        let chain = self.chain(item, false)?;
        for parent in chain.iter().skip(1) {
            if !self.visible(parent, true)? {
                return Ok(false);
            }
        }
        // LiveTvProgram/LiveTvChannel override SourceType to LiveTV. Their
        // ChannelId is guide metadata, not a plugin-channel access reference.
        if let Some(channel_id) = uuid(item.channel_id.as_deref())
            && !matches!(
                kind(item),
                BaseItemKind::LiveTvProgram | BaseItemKind::LiveTvChannel | BaseItemKind::TvChannel
            )
        {
            let channel = self
                .get(&channel_id)
                .ok_or_else(|| ServiceError::backend("missing item channel"))?;
            return self.visible(channel, false);
        }
        if kind(item) == BaseItemKind::Channel {
            return Ok(true);
        }
        if nonempty(chain.last().and_then(|row| row.path.as_deref())).is_none() {
            return Ok(true);
        }
        let libraries = self.libraries(item)?;
        Ok(libraries.is_empty() || libraries.iter().any(|id| self.folder_allowed(*id, false)))
    }

    /// `IsParentalAllowed`: the tag, rating and unrated rules. A user none of them can reject
    /// ([`ItemVisibility::parental_can_reject`] with the allowed tags counted) passes without
    /// the walks they read, which `visible` would take for the row and again for each row
    /// above it (gl-2362); a cycle only those walks would meet is then no error.
    fn parental(&self, item: &BaseItemEntity, skip_allowed: bool) -> Result<bool, ServiceError> {
        let blocked = self.preference(PreferenceKind::BlockedTags);
        let allowed = self.preference(PreferenceKind::AllowedTags);
        if blocked.is_empty()
            && allowed.is_empty()
            && self
                .preference(PreferenceKind::BlockUnratedItems)
                .is_empty()
            && self
                .user
                .is_some_and(|user| user.max_parental_rating_score.is_none())
        {
            return Ok(true);
        }
        let parents = self.chain(item, false)?;
        let libraries = self.libraries(item)?;
        if !blocked.is_empty() || !allowed.is_empty() {
            let tags: HashSet<_> = parents
                .iter()
                .copied()
                .chain(libraries.iter().filter_map(|id| self.get(id)))
                .flat_map(|row| {
                    row.tags
                        .as_deref()
                        .into_iter()
                        .flat_map(|tags| tags.split('|'))
                })
                .map(get_clean_value)
                .collect();
            if blocked
                .iter()
                .filter(|t| !t.trim().is_empty())
                .any(|t| tags.contains(&get_clean_value(t)))
            {
                return Ok(false);
            }
            let parent = parents.get(1).copied().unwrap_or(item);
            let root_context = matches!(
                kind(parent),
                BaseItemKind::UserRootFolder
                    | BaseItemKind::AggregateFolder
                    | BaseItemKind::UserView
            );
            if !skip_allowed
                && !root_context
                && !allowed.is_empty()
                && !allowed
                    .iter()
                    .filter(|t| !t.trim().is_empty())
                    .any(|t| tags.contains(&get_clean_value(t)))
            {
                return Ok(false);
            }
        }
        let user = self
            .user
            .ok_or_else(|| ServiceError::backend("missing visibility user"))?;
        let score = self.rating_score(item)?;
        let Some(score) = score else {
            return Ok(!self.block_unrated(item));
        };
        let Some(max) = user.max_parental_rating_score else {
            return Ok(true);
        };
        if i64::from(score.score) != max {
            return Ok(i64::from(score.score) < max);
        }
        Ok(user
            .max_parental_rating_sub_score
            .is_none_or(|max| i64::from(score.sub_score.unwrap_or(0)) <= max))
    }

    fn rating_score(
        &self,
        item: &BaseItemEntity,
    ) -> Result<Option<ferrofin_model::entities_media::ParentalRatingScore>, ServiceError> {
        let display = self.chain(item, true)?;
        let rating = display
            .iter()
            .find_map(|row| nonempty(row.custom_rating.as_deref()))
            .or_else(|| {
                display
                    .iter()
                    .find_map(|row| nonempty(row.official_rating.as_deref()))
            });
        let country = self.metadata_country(item)?;
        Ok(rating.and_then(|r| self.service.localization.get_rating_score(r, country)))
    }

    /// `GetPreferredMetadataCountryCode()` short of the server's country,
    /// which the rating tables fall back to on `None`.
    fn metadata_country<'a>(
        &'a self,
        item: &'a BaseItemEntity,
    ) -> Result<Option<&'a str>, ServiceError> {
        let parents = self.chain(item, false)?;
        let libraries = self.libraries(item)?;
        Ok(parents
            .iter()
            .find_map(|row| nonempty(row.preferred_metadata_country_code.as_deref()))
            .or_else(|| {
                libraries
                    .iter()
                    .filter_map(|id| self.get(id))
                    .find_map(|row| nonempty(row.preferred_metadata_country_code.as_deref()))
            })
            .or_else(|| {
                // `GetLibraryOptions` is the first library's, whatever the others set.
                let options = self.libraries.options.get(libraries.first()?)?;
                nonempty(options.metadata_country_code.as_deref())
            }))
    }

    fn block_unrated(&self, item: &BaseItemEntity) -> bool {
        let kind = kind(item);
        if kind == BaseItemKind::Season {
            return false;
        }
        if !matches!(
            kind,
            BaseItemKind::Series | BaseItemKind::MusicAlbum | BaseItemKind::BoxSet
        ) && (item.is_folder
            || matches!(
                kind,
                BaseItemKind::Person
                    | BaseItemKind::Genre
                    | BaseItemKind::MusicGenre
                    | BaseItemKind::Studio
                    | BaseItemKind::Year
                    | BaseItemKind::MusicArtist
            ))
        {
            return false;
        }
        let category = crate::kinds::unrated_item(kind, uuid(item.channel_id.as_deref()).is_some());
        self.preference(PreferenceKind::BlockUnratedItems)
            .iter()
            .filter_map(|value| crate::query_restrictions::parse_unrated(value).ok())
            .any(|value| value == category)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        item_repository_over, seed_named_item, seed_user_with_defaults, test_db,
    };
    use crate::user_entity_ext::{set_permission, set_preference};
    use ferrofin_model::configuration::LibraryOptions;
    use ferrofin_traits::persistence::{ItemPersistenceService, LinkedChildrenService};

    struct Fixture {
        db: Database,
        service: ItemVisibility,
        user: UserEntity,
    }

    impl Fixture {
        async fn new() -> Self {
            let db = test_db().await;
            // The server's caches, on (ferrofin_db::row_cache): every test below also checks that
            // the writes it makes through the persistence service and the policy setters reach
            // the next evaluation.
            db.enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
            let user = seed_user_with_defaults(&db, Uuid::from_u128(0x9000)).await;
            let service = ItemVisibility::new(
                db.clone(),
                item_repository_over(db.clone()),
                Arc::new(crate::localization_manager::LocalizationManager::new("US")),
                "/server/data".to_owned(),
            );
            Self { db, service, user }
        }

        async fn item(
            &self,
            id: u128,
            kind: BaseItemKind,
            path: Option<&str>,
            parent: Option<&BaseItemEntity>,
        ) -> BaseItemEntity {
            let id = Uuid::from_u128(id);
            seed_named_item(&self.db, id, kind, "fixture").await;
            let mut row = self
                .service
                .items
                .retrieve_item(id)
                .await
                .expect("retrieve")
                .expect("item");
            row.path = path.map(str::to_owned);
            row.parent_id = parent.map(|p| p.id.clone());
            row.is_folder = crate::kinds::is_folder(kind);
            self.save(&row).await;
            row
        }

        async fn save(&self, row: &BaseItemEntity) {
            crate::item_persistence_service::FerrofinItemPersistenceService::new(self.db.clone())
                .save_items(std::slice::from_ref(row))
                .await
                .expect("save");
        }

        async fn pref(&self, kind: PreferenceKind, values: &[&str]) {
            set_preference(
                &self.db,
                &self.user.id,
                kind,
                &values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>(),
            )
            .await
            .expect("preference");
        }

        async fn visible(&self, row: &BaseItemEntity) -> bool {
            self.service
                .visible(std::slice::from_ref(row), &self.user, true)
                .await
                .expect("visibility")[0]
        }
    }

    /// `visible_item` reads an item with the chain above it at once, and answers as the trait's
    /// lookup-then-check does: the stored row when it is visible standalone, else `None` (gl-973).
    #[tokio::test]
    async fn visible_item_answers_as_the_lookup_then_check_does() {
        let f = Fixture::new().await;
        let allowed = f
            .item(
                30,
                BaseItemKind::CollectionFolder,
                Some("/views/allowed"),
                None,
            )
            .await;
        let hidden = f
            .item(
                31,
                BaseItemKind::CollectionFolder,
                Some("/views/hidden"),
                None,
            )
            .await;
        let folder = f
            .item(32, BaseItemKind::Folder, Some("/media/a"), Some(&allowed))
            .await;
        let seen = f
            .item(
                33,
                BaseItemKind::Movie,
                Some("/media/a/seen.mkv"),
                Some(&folder),
            )
            .await;
        let unseen = f
            .item(
                34,
                BaseItemKind::Movie,
                Some("/media/b/unseen.mkv"),
                Some(&hidden),
            )
            .await;
        set_permission(&f.db, &f.user.id, PermissionKind::EnableAllFolders, false)
            .await
            .expect("permission");
        f.pref(PreferenceKind::EnabledFolders, &[&allowed.id]).await;
        for item in [&seen, &unseen, &folder, &hidden] {
            let id = row_id(item);
            let found = f.service.visible_item(id, &f.user).await.expect("lookup");
            assert_eq!(found.is_some(), f.visible(item).await, "{:?}", item.path);
            if let Some(found) = found {
                let stored = f.service.items.retrieve_item(id).await.expect("read");
                assert_eq!(Some(found), stored, "the stored row, as read");
            }
        }
        assert!(f.visible(&seen).await && !f.visible(&unseen).await);
        let missing = f
            .service
            .visible_item(Uuid::from_u128(0x9999), &f.user)
            .await;
        assert!(missing.expect("lookup").is_none());
        let placeholder = Uuid::parse_str(ferrofin_db::PLACEHOLDER_ITEM_ID).expect("id");
        assert!(
            f.service
                .visible_item(placeholder, &f.user)
                .await
                .expect("lookup")
                .is_none()
        );
    }

    /// A row passed more than once, as a playlist lists a repeated member, is
    /// answered in each place it holds (gl-1492).
    #[tokio::test]
    async fn a_repeated_row_is_answered_in_each_place() {
        let f = Fixture::new().await;
        let allowed = f
            .item(
                40,
                BaseItemKind::CollectionFolder,
                Some("/views/allowed"),
                None,
            )
            .await;
        let hidden = f
            .item(
                41,
                BaseItemKind::CollectionFolder,
                Some("/views/hidden"),
                None,
            )
            .await;
        let folder = f
            .item(42, BaseItemKind::Folder, Some("/media/a"), Some(&allowed))
            .await;
        let seen = f
            .item(
                43,
                BaseItemKind::Movie,
                Some("/media/a/seen.mkv"),
                Some(&folder),
            )
            .await;
        let unseen = f
            .item(
                44,
                BaseItemKind::Movie,
                Some("/media/b/unseen.mkv"),
                Some(&hidden),
            )
            .await;
        set_permission(&f.db, &f.user.id, PermissionKind::EnableAllFolders, false)
            .await
            .expect("permission");
        f.pref(PreferenceKind::EnabledFolders, &[&allowed.id]).await;
        let rows = [&seen, &unseen, &seen, &unseen, &seen].map(Clone::clone);
        let answers = f
            .service
            .visible(&rows, &f.user, true)
            .await
            .expect("visibility");
        assert_eq!(answers, [true, false, true, false, true]);
    }

    /// `visible_item_with_chain` answers as `visible_item` does and hands back the rows its
    /// one read returned, each as `retrieve_item` reads it: a season's series among them, the
    /// placeholder row never (gl-982).
    #[tokio::test]
    async fn visible_item_with_chain_hands_back_the_chain_as_retrieve_item_reads_it() {
        let f = Fixture::new().await;
        let library = f
            .item(
                40,
                BaseItemKind::CollectionFolder,
                Some("/views/shows"),
                None,
            )
            .await;
        let series = f
            .item(
                41,
                BaseItemKind::Series,
                Some("/media/show"),
                Some(&library),
            )
            .await;
        let mut season = f
            .item(
                42,
                BaseItemKind::Season,
                Some("/media/show/s1"),
                Some(&series),
            )
            .await;
        season.series_id = Some(series.id.clone());
        season.channel_id = Some(ferrofin_db::PLACEHOLDER_ITEM_ID.to_owned());
        f.save(&season).await;
        let (item, chain) = f
            .service
            .visible_item_with_chain(row_id(&season), &f.user)
            .await
            .expect("lookup")
            .expect("visible");
        assert_eq!(
            Some(&item),
            f.service
                .visible_item(row_id(&season), &f.user)
                .await
                .expect("lookup")
                .as_ref()
        );
        let walked = repository::reachable(&f.db, &[row_id(&season)])
            .await
            .expect("walk");
        assert!(
            walked.iter().any(|row| row_id(row) == Uuid::from_u128(1)),
            "the walk reaches the placeholder through ChannelId"
        );
        let mut ids: Vec<Uuid> = chain.iter().map(row_id).collect();
        ids.sort();
        assert_eq!(ids, [row_id(&library), row_id(&series), row_id(&season)]);
        for row in &chain {
            let stored = f.service.items.retrieve_item(row_id(row)).await;
            assert_eq!(
                Some(row),
                stored.expect("read").as_ref(),
                "as retrieve_item reads it"
            );
        }
        set_permission(&f.db, &f.user.id, PermissionKind::EnableAllFolders, false)
            .await
            .expect("permission");
        assert!(
            f.service
                .visible_item_with_chain(row_id(&season), &f.user)
                .await
                .expect("lookup")
                .is_none(),
            "hidden"
        );
    }

    /// With the server's caches on, any number of evaluations read the library set once, and
    /// read it again only after a library's own row is written (gl-973), or a view's (gl-1283).
    #[tokio::test]
    async fn the_library_set_is_read_once_until_a_row_in_it_is_written() {
        let f = Fixture::new().await;
        let library = f
            .item(20, BaseItemKind::CollectionFolder, Some("/views/one"), None)
            .await;
        let movie = f
            .item(
                21,
                BaseItemKind::Movie,
                Some("/media/one.mkv"),
                Some(&library),
            )
            .await;
        let before = f.service.library_loads();
        for _ in 0..3 {
            assert!(f.visible(&movie).await);
        }
        assert_eq!(f.service.library_loads(), before + 1);
        f.save(&movie).await;
        f.visible(&movie).await;
        assert_eq!(
            f.service.library_loads(),
            before + 1,
            "another row: the set is kept"
        );
        f.save(&library).await;
        f.visible(&movie).await;
        assert_eq!(
            f.service.library_loads(),
            before + 2,
            "the library's row: read again"
        );
        let view = f
            .item(22, BaseItemKind::UserView, Some("/views/two"), None)
            .await;
        f.visible(&movie).await;
        assert_eq!(
            f.service.library_loads(),
            before + 3,
            "a new view: read again"
        );
        f.save(&view).await;
        f.visible(&movie).await;
        assert_eq!(
            f.service.library_loads(),
            before + 4,
            "the view's row: read again"
        );
    }

    /// C# `Person.IsVisible(user)` is `base.IsVisible(user, skipAllowedTagsCheck:
    /// true)`, the parental check alone: a blocked tag on the person hides it,
    /// and an allowed-tags policy, which an untagged person cannot meet, is not
    /// applied. The full check applies both.
    #[tokio::test]
    async fn a_person_is_parentally_allowed_without_the_allowed_tags_check() {
        let f = Fixture::new().await;
        let mut hidden = f.item(0x9101, BaseItemKind::Person, None, None).await;
        hidden.tags = Some("Hidden".into());
        f.save(&hidden).await;
        let shown = f.item(0x9102, BaseItemKind::Person, None, None).await;
        f.pref(PreferenceKind::BlockedTags, &["hidden"]).await;
        f.pref(PreferenceKind::AllowedTags, &["Kids"]).await;
        let rows = [hidden, shown];
        assert_eq!(
            f.service
                .parentally_allowed(&rows, &f.user, true)
                .await
                .unwrap(),
            [false, true]
        );
        assert_eq!(
            f.service
                .parentally_allowed(&rows, &f.user, false)
                .await
                .unwrap(),
            [false, false]
        );
    }

    /// Allowed tags alone can reject a row only when they are not skipped, so
    /// they keep the full check for the full check's callers alone.
    #[tokio::test]
    async fn allowed_tags_can_reject_only_when_not_skipped() {
        let f = Fixture::new().await;
        let can_reject = async |skip| f.service.parental_can_reject(&f.user, skip).await.unwrap();
        assert!(
            !can_reject(false).await && !can_reject(true).await,
            "no rule"
        );
        f.pref(PreferenceKind::AllowedTags, &["Kids"]).await;
        assert!(can_reject(false).await, "allowed tags, applied");
        assert!(!can_reject(true).await, "allowed tags, skipped");
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "one fixture contrasts linked-child ownership with visible-library membership"
    )]
    async fn linked_folder_children_use_owner_and_visible_library_membership() {
        use ferrofin_traits::persistence::FolderChild;
        let f = Fixture::new().await;
        let allowed = f
            .item(
                0x501,
                BaseItemKind::CollectionFolder,
                Some("/views/allowed"),
                None,
            )
            .await;
        let hidden = f
            .item(
                0x502,
                BaseItemKind::CollectionFolder,
                Some("/views/hidden"),
                None,
            )
            .await;
        let allowed_movie = f
            .item(
                0x503,
                BaseItemKind::Movie,
                Some("/media/allowed.mkv"),
                Some(&allowed),
            )
            .await;
        let hidden_movie = f
            .item(
                0x504,
                BaseItemKind::Movie,
                Some("/media/hidden.mkv"),
                Some(&hidden),
            )
            .await;
        let unmapped = f
            .item(0x505, BaseItemKind::Movie, Some("/outside/movie.mkv"), None)
            .await;
        let mut owned = f.item(0x506, BaseItemKind::Video, None, None).await;
        owned.owner_id = Some(hidden_movie.id.clone());
        f.save(&owned).await;
        let virtual_item = f.item(0x507, BaseItemKind::Movie, None, None).await;
        let by_name = f
            .item(0x508, BaseItemKind::Person, Some("/metadata/person"), None)
            .await;
        f.pref(PreferenceKind::BlockedMediaFolders, &[&hidden.id])
            .await;
        let rows = [
            allowed_movie.clone(),
            hidden_movie.clone(),
            unmapped,
            owned,
            virtual_item.clone(),
            by_name.clone(),
        ];
        let make = || {
            rows.iter()
                .cloned()
                .map(|item| FolderChild { item, linked: true })
                .collect()
        };
        let visible = f
            .service
            .folder_children(make(), &f.user, true, std::slice::from_ref(&allowed))
            .await
            .unwrap();
        assert_eq!(
            visible
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            [
                allowed_movie.id.as_str(),
                virtual_item.id.as_str(),
                by_name.id.as_str()
            ]
        );
        // Ordinary folders do not filter their linked children by owning
        // library. Physical children also retain this plain IsVisible rule.
        let visible = f
            .service
            .folder_children(make(), &f.user, false, &[])
            .await
            .unwrap();
        assert_eq!(visible.len(), rows.len());
        let physical = vec![FolderChild {
            item: hidden_movie.clone(),
            linked: false,
        }];
        assert_eq!(
            f.service
                .folder_children(physical, &f.user, true, &[])
                .await
                .unwrap()
                .len(),
            1
        );
        let mut blocked = allowed_movie;
        blocked.tags = Some("blocked".into());
        f.save(&blocked).await;
        f.pref(PreferenceKind::BlockedTags, &["blocked"]).await;
        let visible = f
            .service
            .folder_children(
                vec![FolderChild {
                    item: blocked,
                    linked: true,
                }],
                &f.user,
                true,
                std::slice::from_ref(&allowed),
            )
            .await
            .unwrap();
        assert!(visible.is_empty(), "{visible:?}");
    }

    /// `GetCollectionFoldersInternal` matches a linked member's top folder
    /// against every root child, not only the libraries: a playlist in the
    /// data directory, below the playlists folder (the aggregate root's
    /// virtual child), stays among a box set's linked children while the
    /// user's root children list that folder.
    #[tokio::test]
    async fn a_linked_playlist_belongs_to_the_playlists_folder_root_child() {
        use ferrofin_traits::persistence::FolderChild;
        let f = Fixture::new().await;
        let folder = f
            .item(
                0x501,
                BaseItemKind::PlaylistsFolder,
                Some("/server/data/playlists"),
                None,
            )
            .await;
        let mut playlist = f
            .item(
                0x502,
                BaseItemKind::Playlist,
                Some("/server/data/playlists/Mine"),
                Some(&folder),
            )
            .await;
        playlist.data = Some(serde_json::json!({"OpenAccess": true}).to_string());
        f.save(&playlist).await;
        let library = f
            .item(
                0x503,
                BaseItemKind::CollectionFolder,
                Some("/views/music"),
                None,
            )
            .await;
        for (roots, kept) in [(&folder, 1), (&library, 0)] {
            let linked = vec![FolderChild {
                item: playlist.clone(),
                linked: true,
            }];
            let visible = f
                .service
                .folder_children(linked, &f.user, true, std::slice::from_ref(roots))
                .await
                .unwrap();
            assert_eq!(visible.len(), kept, "roots {}", roots.type_);
        }
    }

    #[tokio::test]
    async fn hidden_libraries_owners_and_policy_changes() {
        let f = Fixture::new().await;
        let allowed = f
            .item(
                10,
                BaseItemKind::CollectionFolder,
                Some("/views/allowed"),
                None,
            )
            .await;
        let hidden = f
            .item(
                11,
                BaseItemKind::CollectionFolder,
                Some("/views/hidden"),
                None,
            )
            .await;
        let movie = f
            .item(
                12,
                BaseItemKind::Movie,
                Some("/media/movie.mkv"),
                Some(&hidden),
            )
            .await;
        let mut extra = f
            .item(13, BaseItemKind::Video, Some("/media/extra.mkv"), None)
            .await;
        extra.owner_id = Some(movie.id.clone());
        f.save(&extra).await;
        assert!(f.visible(&movie).await);
        set_permission(&f.db, &f.user.id, PermissionKind::EnableAllFolders, false)
            .await
            .expect("permission");
        f.pref(PreferenceKind::EnabledFolders, &[&allowed.id]).await;
        assert!(!f.visible(&movie).await);
        assert!(!f.visible(&extra).await);
        // `GetPreferenceValues<Guid>` parses as .NET does: a padded or
        // parenthesized id counts, a `urn:uuid:` one does not.
        let hidden_id = Uuid::parse_str(&hidden.id).expect("id").hyphenated();
        let urn = format!("urn:uuid:{hidden_id}");
        f.pref(PreferenceKind::EnabledFolders, &[&urn]).await;
        assert!(!f.visible(&movie).await);
        let parenthesized = format!(" ({hidden_id}) ");
        f.pref(PreferenceKind::EnabledFolders, &[&parenthesized])
            .await;
        assert!(f.visible(&movie).await);
        // A blocked list whose values all fail to parse counts as empty, so
        // the allow-list still decides.
        f.pref(PreferenceKind::BlockedMediaFolders, &[&urn]).await;
        assert!(f.visible(&movie).await);
        f.pref(PreferenceKind::BlockedMediaFolders, &[]).await;
        f.pref(PreferenceKind::EnabledFolders, &[&allowed.id]).await;
        // Blocked folders replace the allow-list, even when EnableAllFolders is false.
        f.pref(PreferenceKind::BlockedMediaFolders, &[&allowed.id])
            .await;
        assert!(f.visible(&movie).await);
        f.pref(PreferenceKind::BlockedMediaFolders, &[&hidden.id])
            .await;
        set_permission(&f.db, &f.user.id, PermissionKind::IsAdministrator, true)
            .await
            .expect("admin");
        assert!(!f.visible(&movie).await);
        let root = f
            .item(14, BaseItemKind::UserRootFolder, None, Some(&hidden))
            .await;
        assert!(f.visible(&root).await);
    }

    #[tokio::test]
    async fn adopted_physical_folder_can_belong_to_two_libraries() {
        let f = Fixture::new().await;
        let root = f
            .item(20, BaseItemKind::AggregateFolder, Some("/root"), None)
            .await;
        let physical = f
            .item(21, BaseItemKind::Folder, Some("/media/shared"), Some(&root))
            .await;
        let mut a = f
            .item(22, BaseItemKind::CollectionFolder, Some("/views/a"), None)
            .await;
        a.data = Some(serde_json::json!({"PhysicalLocationsList":["/MEDIA/SHARED"]}).to_string());
        f.save(&a).await;
        let mut b = f
            .item(23, BaseItemKind::CollectionFolder, Some("/views/b"), None)
            .await;
        b.data = a.data.clone();
        f.save(&b).await;
        let movie = f
            .item(
                24,
                BaseItemKind::Movie,
                Some("/media/shared/a.mkv"),
                Some(&physical),
            )
            .await;
        f.pref(PreferenceKind::BlockedMediaFolders, &[&a.id]).await;
        assert!(f.visible(&movie).await);
        f.pref(PreferenceKind::BlockedMediaFolders, &[&a.id, &b.id])
            .await;
        assert!(!f.visible(&movie).await);
        // Items outside all collections are not denied solely for lacking membership.
        let orphan = f
            .item(25, BaseItemKind::Movie, Some("/outside/a.mkv"), None)
            .await;
        assert!(f.visible(&orphan).await);
    }

    #[tokio::test]
    async fn inherited_tags_and_parent_rating_are_checked_independently() {
        let mut f = Fixture::new().await;
        let library = f
            .item(30, BaseItemKind::CollectionFolder, Some("/library"), None)
            .await;
        let mut parent = f
            .item(
                31,
                BaseItemKind::Folder,
                Some("/library/parent"),
                Some(&library),
            )
            .await;
        let mut item = f
            .item(
                32,
                BaseItemKind::Movie,
                Some("/library/parent/item"),
                Some(&parent),
            )
            .await;
        item.tags = Some("Café".to_owned());
        f.save(&item).await;
        f.pref(PreferenceKind::AllowedTags, &["cafe"]).await;
        assert!(
            f.visible(&item).await,
            "parents skip the allowed-tag requirement"
        );
        parent.tags = Some("Private".to_owned());
        f.save(&parent).await;
        f.pref(PreferenceKind::BlockedTags, &["PRIVATE"]).await;
        assert!(
            !f.visible(&item).await,
            "a parent's blocked tag overrides an allowed child tag"
        );
        f.pref(PreferenceKind::BlockedTags, &[]).await;
        parent.official_rating = Some("R".to_owned());
        f.save(&parent).await;
        item.official_rating = Some("G".to_owned());
        f.save(&item).await;
        f.user.max_parental_rating_score = Some(13);
        assert!(
            !f.visible(&item).await,
            "a child's lower rating does not authorize its parent"
        );
        parent.official_rating = Some("PG".to_owned());
        f.save(&parent).await;
        item.official_rating = Some("R".to_owned());
        item.custom_rating = Some("G".to_owned());
        f.save(&item).await;
        assert!(f.visible(&item).await, "custom rating takes precedence");
    }

    #[rstest::rstest]
    #[case(BaseItemKind::Movie, "Movie", false)]
    #[case(BaseItemKind::Series, "Series", false)]
    #[case(BaseItemKind::Season, "Series", true)]
    #[case(BaseItemKind::MusicAlbum, "Music", false)]
    #[case(BaseItemKind::MusicArtist, "Music", true)]
    #[case(BaseItemKind::Folder, "Other", true)]
    #[case(BaseItemKind::Person, "Other", true)]
    #[case(BaseItemKind::Audio, "Music", false)]
    #[case(BaseItemKind::AudioBook, "Book", false)]
    #[case(BaseItemKind::LiveTvChannel, "LiveTvChannel", false)]
    #[tokio::test]
    async fn unrated_kind_overrides(
        #[case] kind: BaseItemKind,
        #[case] category: &str,
        #[case] visible: bool,
    ) {
        let f = Fixture::new().await;
        let item = f.item(40, kind, Some("/media/item"), None).await;
        f.pref(PreferenceKind::BlockUnratedItems, &[category]).await;
        assert_eq!(f.visible(&item).await, visible);
    }

    #[tokio::test]
    async fn private_shared_and_file_playlists() {
        let f = Fixture::new().await;
        let mut playlist = f
            .item(
                50,
                BaseItemKind::Playlist,
                Some("/server/data/playlists/private"),
                None,
            )
            .await;
        playlist.data = Some(
            serde_json::json!({"OwnerUserId":Uuid::from_u128(999),"OpenAccess":false}).to_string(),
        );
        f.save(&playlist).await;
        assert!(!f.visible(&playlist).await);
        playlist.data = Some(
            serde_json::json!({"Shares":[{"UserId":f.user.id}],"OpenAccess":false}).to_string(),
        );
        f.save(&playlist).await;
        assert!(f.visible(&playlist).await);
        playlist.data = Some(serde_json::json!({"OpenAccess":true}).to_string());
        f.save(&playlist).await;
        f.pref(PreferenceKind::AllowedTags, &["unmatched"]).await;
        assert!(
            f.visible(&playlist).await,
            "shared playlist override bypasses base parental checks"
        );
        playlist.path = Some("/server/data2/file.m3u".to_owned());
        f.save(&playlist).await;
        assert!(
            !f.visible(&playlist).await,
            "file playlists use base visibility"
        );
    }

    /// A playlist only the hierarchy walk finds, here as an item's parent, has its access checked
    /// like one the caller asks about: the permission row decides, not what the item's `Data` says.
    #[tokio::test]
    async fn a_playlist_found_by_the_walk_has_its_access_checked() {
        let mut f = Fixture::new().await;
        let me = uuid(Some(&f.user.id)).unwrap();
        let mut playlists = Vec::new();
        for (id, name) in [(0x2331, "theirs"), (0x2332, "mine")] {
            let path = format!("/server/data/playlists/{name}");
            let mut row = f.item(id, BaseItemKind::Playlist, Some(&path), None).await;
            row.data = Some(serde_json::json!({ "OpenAccess": name == "theirs" }).to_string());
            f.save(&row).await;
            let owner = if name == "mine" {
                me
            } else {
                Uuid::from_u128(0x9001)
            };
            crate::item_data::seed_playlist_owner(&f.db, Uuid::from_u128(id), owner).await;
            playlists.push(row);
        }
        let [theirs, mine] = playlists.try_into().expect("two playlists");
        let member = f
            .item(0x2333, BaseItemKind::Movie, None, Some(&theirs))
            .await;
        let own = f.item(0x2334, BaseItemKind::Movie, None, Some(&mine)).await;
        assert!(!f.visible(&member).await, "not shared with the user");
        assert!(f.visible(&own).await, "their own");

        // Beside a playlist the caller asks about.
        let rows = [mine, member.clone(), theirs.clone()];
        let visible =
            async |rows: &[BaseItemEntity]| f.service.visible(rows, &f.user, true).await.unwrap();
        assert_eq!(visible(&rows[..2]).await, [true, false]);
        assert_eq!(visible(&rows).await, [true, false, false]);

        let mut conn = f.db.writer().acquire().await.unwrap();
        crate::item_data::share_playlist_in(&mut conn, row_id(&theirs), me, false)
            .await
            .unwrap();
        drop(conn);
        assert_eq!(visible(&rows[..2]).await, [true, true], "shared now");

        // With a rating limit its members count too, though only the walk found it.
        f.user.max_parental_rating_score = Some(13);
        for (order, rating, allowed) in [(0, "R", false), (1, "G", true)] {
            let id = 0x2335 + u128::try_from(order).unwrap();
            let mut movie = f.item(id, BaseItemKind::Movie, None, None).await;
            movie.official_rating = Some(rating.to_owned());
            f.save(&movie).await;
            crate::FerrofinLinkedChildrenService::new(f.db.clone())
                .upsert_linked_child(row_id(&theirs), row_id(&movie), order)
                .await
                .unwrap();
            assert_eq!(
                f.visible(&member).await,
                allowed,
                "with a film rated {rating}"
            );
        }
    }

    #[tokio::test]
    async fn metadata_scores_follow_parent_country_custom_rating_and_clear_unknowns() {
        let f = Fixture::new().await;
        let mut parent = f.item(56, BaseItemKind::Series, None, None).await;
        parent.official_rating = Some("PG".into());
        parent.preferred_metadata_country_code = Some("CA".into());
        f.save(&parent).await;
        let mut child = f.item(57, BaseItemKind::Movie, None, Some(&parent)).await;
        f.service
            .update_rating_scores(std::slice::from_mut(&mut child))
            .await
            .unwrap();
        assert_eq!(child.inherited_parental_rating_value, Some(8));
        assert_eq!(child.inherited_parental_rating_sub_value, Some(1));
        child.official_rating = Some("FSK-18".into());
        parent.custom_rating = Some("12".into());
        f.save(&parent).await;
        f.service
            .update_rating_scores(std::slice::from_mut(&mut child))
            .await
            .unwrap();
        assert_eq!(child.inherited_parental_rating_value, Some(12));
        child.custom_rating = Some("Unrated".into());
        f.service
            .update_rating_scores(std::slice::from_mut(&mut child))
            .await
            .unwrap();
        assert_eq!(child.inherited_parental_rating_value, None);
        assert_eq!(child.inherited_parental_rating_sub_value, None);
    }

    /// A movie rated PG in a folder that two libraries hold. They are added in the order given,
    /// each `(its sort name, the country its row prefers, the country its options set)`.
    async fn movie_in_two_libraries(
        f: &Fixture,
        views: &std::path::Path,
        libraries: [(&str, Option<&str>, Option<&str>); 2],
    ) -> (Vec<BaseItemEntity>, BaseItemEntity) {
        let root = f
            .item(0xc0, BaseItemKind::AggregateFolder, Some("/root"), None)
            .await;
        let physical = f
            .item(0xc1, BaseItemKind::Folder, Some("/media/both"), Some(&root))
            .await;
        let mut rows = Vec::new();
        for (id, (name, preferred, option)) in (0xc2..).zip(libraries) {
            let path = views.join(id.to_string());
            std::fs::create_dir(&path).expect("library folder");
            let options = LibraryOptions {
                metadata_country_code: option.map(str::to_owned),
                ..LibraryOptions::default()
            };
            let options = serde_json::to_string(&options).expect("options");
            std::fs::write(path.join("options.json"), options).expect("options file");
            let mut row = f
                .item(id, BaseItemKind::CollectionFolder, path.to_str(), None)
                .await;
            row.data = Some(locations_data(&["/media/both"]));
            row.sort_name = Some(name.to_owned());
            row.preferred_metadata_country_code = preferred.map(str::to_owned);
            f.save(&row).await;
            rows.push(row);
        }
        let path = Some("/media/both/a.mkv");
        let mut movie = f
            .item(0xc4, BaseItemKind::Movie, path, Some(&physical))
            .await;
        movie.official_rating = Some("PG".to_owned());
        (rows, movie)
    }

    /// `movie`'s rating score, computed anew: PG is 8 in Canada and 10 in the United States.
    async fn score(f: &Fixture, movie: &mut BaseItemEntity) -> Option<i64> {
        f.service
            .update_rating_scores(std::slice::from_mut(movie))
            .await
            .expect("scores");
        movie.inherited_parental_rating_value
    }

    /// An item in two libraries that prefer different countries is rated by the country of the
    /// first by name, whichever was added first; of two with one name, by the one added first.
    /// Saving a library again, which moves its row on PostgreSQL, changes nothing.
    #[rstest::rstest]
    #[case::added_in_the_order_of_the_names(["a", "b"], 8)]
    #[case::added_against_it(["b", "a"], 10)]
    #[case::of_one_name(["a", "a"], 8)]
    #[tokio::test]
    async fn an_item_in_two_libraries_is_rated_by_the_country_of_the_first_by_name(
        #[case] names: [&str; 2],
        #[case] expected: i64,
    ) {
        let f = Fixture::new().await;
        let views = tempfile::tempdir().expect("views");
        let libraries = [(names[0], Some("CA"), None), (names[1], Some("US"), None)];
        let (libraries, mut movie) = movie_in_two_libraries(&f, views.path(), libraries).await;

        assert_eq!(score(&f, &mut movie).await, Some(expected));
        for library in [0, 1, 0] {
            f.save(&libraries[library]).await;
            let score = score(&f, &mut movie).await;
            assert_eq!(score, Some(expected), "library {library} saved again");
        }
    }

    /// Where no library's row prefers a country, only the first library's options are asked
    /// (`GetLibraryOptions`): when they set none, the server's country rates the item, not
    /// the second library's. The first by name is the one added second.
    #[rstest::rstest]
    #[case::the_first_sets_one(Some("CA"), None, 8)]
    #[case::the_first_sets_an_empty_one(Some(""), Some("CA"), 10)]
    #[case::only_the_second_sets_one(None, Some("CA"), 10)]
    #[case::neither_sets_one(None, None, 10)]
    #[tokio::test]
    async fn only_the_first_librarys_options_name_the_rating_country(
        #[case] first: Option<&str>,
        #[case] second: Option<&str>,
        #[case] expected: i64,
    ) {
        let f = Fixture::new().await;
        let views = tempfile::tempdir().expect("views");
        let libraries = [("b", None, second), ("a", None, first)];
        let (libraries, mut movie) = movie_in_two_libraries(&f, views.path(), libraries).await;

        assert_eq!(score(&f, &mut movie).await, Some(expected));
        f.save(&libraries[1]).await;
        assert_eq!(score(&f, &mut movie).await, Some(expected), "saved again");
    }

    /// A library holding a series rated PG for Canada, one season of it and three episodes:
    /// `[library, series, season, episode, episode, episode]` (gl-1252).
    async fn rated_season(f: &Fixture) -> [BaseItemEntity; 6] {
        let library = f
            .item(70, BaseItemKind::CollectionFolder, Some("/shows"), None)
            .await;
        let mut series = f
            .item(71, BaseItemKind::Series, Some("/shows/a"), Some(&library))
            .await;
        series.official_rating = Some("PG".into());
        series.preferred_metadata_country_code = Some("CA".into());
        f.save(&series).await;
        let mut season = f
            .item(72, BaseItemKind::Season, Some("/shows/a/s1"), Some(&series))
            .await;
        season.series_id = Some(series.id.clone());
        f.save(&season).await;
        let mut episodes = Vec::new();
        for id in 73..76 {
            let path = format!("/shows/a/s1/{id}.mkv");
            let mut episode = f
                .item(id, BaseItemKind::Episode, Some(&path), Some(&season))
                .await;
            episode.season_id = Some(season.id.clone());
            episode.series_id = Some(series.id.clone());
            f.save(&episode).await;
            episodes.push(episode);
        }
        let [first, second, third] = <[BaseItemEntity; 3]>::try_from(episodes).expect("three");
        [library, series, season, first, second, third]
    }

    /// Each row's stored parental score and sub-score.
    fn scores(rows: &[BaseItemEntity]) -> Vec<(Option<i64>, Option<i64>)> {
        rows.iter()
            .map(|row| {
                (
                    row.inherited_parental_rating_value,
                    row.inherited_parental_rating_sub_value,
                )
            })
            .collect()
    }

    /// The batch scorer reads the rows above a season's episodes once, scores each as the one-off
    /// scorer does, and carries only the rows above the item it scored last (gl-1252).
    #[tokio::test]
    async fn batch_scores_carry_only_the_chain_above_the_last_item() {
        let f = Fixture::new().await;
        let [library, series, season, episodes @ ..] = rated_season(&f).await;
        let movie = f
            .item(
                76,
                BaseItemKind::Movie,
                Some("/shows/b.mkv"),
                Some(&library),
            )
            .await;

        let libraries = f.service.rating_libraries().await.expect("libraries");
        let mut ancestors = Vec::new();
        let before = f.service.hierarchy_reads();
        let mut batch = episodes.clone();
        for episode in &mut batch {
            f.service
                .update_rating_scores_in(std::slice::from_mut(episode), &libraries, &mut ancestors)
                .await
                .expect("batch score");
        }
        assert_eq!(
            f.service.hierarchy_reads() - before,
            1,
            "one read for the season"
        );
        let mut held: Vec<_> = ancestors.iter().map(row_id).collect();
        held.sort();
        assert_eq!(
            held,
            [row_id(&series), row_id(&season)],
            "the library set's rows stay out"
        );
        let mut single = episodes;
        f.service
            .update_rating_scores(&mut single)
            .await
            .expect("single score");
        assert_eq!(scores(&batch), [(Some(8), Some(1)); 3]);
        assert_eq!(scores(&batch), scores(&single));
        let before = f.service.hierarchy_reads();
        let mut movie = movie;
        f.service
            .update_rating_scores_in(std::slice::from_mut(&mut movie), &libraries, &mut ancestors)
            .await
            .expect("movie score");
        assert_eq!(
            f.service.hierarchy_reads(),
            before,
            "the library is in the set"
        );
        assert!(
            ancestors.is_empty(),
            "the series' chain is not above the movie"
        );
    }

    /// The rows a check reads above its items carry the columns the checks read and no other
    /// (gl-2362). The batch scorer shows them: it hands back the rows it read above its item.
    #[tokio::test]
    async fn the_rows_read_above_an_item_carry_the_checks_columns_alone() {
        let f = Fixture::new().await;
        let [_, series, season, mut episode, ..] = rated_season(&f).await;
        let libraries = f.service.rating_libraries().await.expect("libraries");
        let mut ancestors = Vec::new();
        f.service
            .update_rating_scores_in(
                std::slice::from_mut(&mut episode),
                &libraries,
                &mut ancestors,
            )
            .await
            .expect("score");
        assert_eq!(scores(std::slice::from_ref(&episode)), [(Some(8), Some(1))]);
        ancestors.sort_by(|a, b| a.id.cmp(&b.id));
        let read: Vec<BaseItemEntity> = [series, season]
            .into_iter()
            .map(|stored| {
                assert_eq!(stored.name.as_deref(), Some("fixture"));
                BaseItemEntity {
                    id: stored.id,
                    type_: stored.type_,
                    is_folder: stored.is_folder,
                    parent_id: stored.parent_id,
                    owner_id: stored.owner_id,
                    channel_id: stored.channel_id,
                    season_id: stored.season_id,
                    series_id: stored.series_id,
                    path: stored.path,
                    data: stored.data,
                    tags: stored.tags,
                    custom_rating: stored.custom_rating,
                    official_rating: stored.official_rating,
                    preferred_metadata_country_code: stored.preferred_metadata_country_code,
                    ..BaseItemEntity::default()
                }
            })
            .collect();
        assert_eq!(ancestors, read);
    }

    /// One read brings the rows above every item of a batch, whatever their parents: a
    /// search's rows (gl-2362).
    #[tokio::test]
    async fn one_read_brings_the_rows_above_every_item_of_a_batch() {
        let f = Fixture::new().await;
        let [_, _, _, first, second, _] = rated_season(&f).await;
        let movies = f
            .item(77, BaseItemKind::CollectionFolder, Some("/movies"), None)
            .await;
        let mut rows = vec![first, second];
        for (id, folder) in [(78, "/movies/a"), (80, "/movies/b")] {
            let folder_row = f
                .item(id, BaseItemKind::Folder, Some(folder), Some(&movies))
                .await;
            let path = format!("{folder}/movie.mkv");
            rows.push(
                f.item(id + 1, BaseItemKind::Movie, Some(&path), Some(&folder_row))
                    .await,
            );
        }
        let (reads, read) = (f.service.hierarchy_reads(), f.service.hierarchy_rows());
        let visible = f
            .service
            .visible(&rows, &f.user, true)
            .await
            .expect("check");
        assert_eq!(visible, [true; 4]);
        assert_eq!(f.service.hierarchy_reads() - reads, 1);
        assert_eq!(
            f.service.hierarchy_rows() - read,
            6,
            "the season, the series, the two folders and the two libraries above them"
        );
    }

    /// A user no rating, tag or unrated rule can reject passes them without the walk they
    /// read (gl-2362): a season that names its own episode as its series, a cycle only the
    /// rating's walk follows, fails the check of a rating-limited user alone. The walk up the
    /// parents, which decides access, is still taken for that user: a row that is its own
    /// parent fails the check.
    #[tokio::test]
    async fn a_user_no_parental_rule_can_reject_takes_no_rating_walk() {
        let mut f = Fixture::new().await;
        let [_, _, mut season, episode, ..] = rated_season(&f).await;
        season.series_id = Some(episode.id.clone());
        f.save(&season).await;
        assert!(
            !f.service
                .parental_can_reject(&f.user, false)
                .await
                .expect("policy")
        );
        assert!(f.visible(&episode).await);
        f.user.max_parental_rating_score = Some(13);
        let limited = f
            .service
            .visible(std::slice::from_ref(&episode), &f.user, true)
            .await;
        assert!(limited.is_err(), "{limited:?}");
        f.user.max_parental_rating_score = None;
        let mut looped = episode.clone();
        looped.parent_id = Some(episode.id.clone());
        f.save(&looped).await;
        let cyclic = f.service.visible(&[looped], &f.user, true).await;
        assert!(cyclic.is_err(), "{cyclic:?}");
    }

    /// A parent the batch scorer carries is scored and saved again: it leaves the carry with its
    /// own scoring, so its next child reads the saved row (gl-1252).
    #[tokio::test]
    async fn a_carried_parent_scored_again_is_read_after_its_save() {
        let f = Fixture::new().await;
        let [_, mut series, _, mut first, mut second, _] = rated_season(&f).await;
        let libraries = f.service.rating_libraries().await.expect("libraries");
        let mut ancestors = Vec::new();
        f.service
            .update_rating_scores_in(std::slice::from_mut(&mut first), &libraries, &mut ancestors)
            .await
            .expect("first score");
        assert_eq!(scores(std::slice::from_ref(&first)), [(Some(8), Some(1))]);
        assert!(ancestors.iter().any(|row| row_id(row) == row_id(&series)));
        series.official_rating = Some("18A".into());
        f.service
            .update_rating_scores_in(
                std::slice::from_mut(&mut series),
                &libraries,
                &mut ancestors,
            )
            .await
            .expect("series score");
        assert!(
            ancestors.iter().all(|row| row_id(row) != row_id(&series)),
            "an item is never carried above itself"
        );
        f.save(&series).await;
        let mut fresh = second.clone();
        f.service
            .update_rating_scores_in(
                std::slice::from_mut(&mut second),
                &libraries,
                &mut ancestors,
            )
            .await
            .expect("second score");
        f.service
            .update_rating_scores(std::slice::from_mut(&mut fresh))
            .await
            .expect("fresh score");
        assert_ne!(scores(std::slice::from_ref(&second)), [(Some(8), Some(1))]);
        assert_eq!(
            scores(std::slice::from_ref(&second)),
            scores(std::slice::from_ref(&fresh)),
            "the saved rating, as a fresh read scores it"
        );
    }

    #[tokio::test]
    async fn channel_content_and_cycles_fail_closed() {
        let f = Fixture::new().await;
        let channel = f.item(60, BaseItemKind::Channel, None, None).await;
        let mut movie = f
            .item(
                61,
                BaseItemKind::Movie,
                Some("https://example.invalid/movie"),
                None,
            )
            .await;
        movie.channel_id = Some(channel.id.clone());
        f.save(&movie).await;
        f.pref(PreferenceKind::BlockedChannels, &[&channel.id])
            .await;
        assert!(!f.visible(&movie).await);
        f.pref(PreferenceKind::BlockedChannels, &[]).await;
        assert!(f.visible(&movie).await);
        movie.parent_id = Some(movie.id.clone());
        f.save(&movie).await;
        assert!(f.service.visible(&[movie], &f.user, true).await.is_err());
    }

    #[tokio::test]
    async fn channel_selection_and_legacy_block_precedence_apply_to_admins_too() {
        let f = Fixture::new().await;
        let channel = f.item(62, BaseItemKind::Channel, None, None).await;
        let other = Uuid::from_u128(64).to_string();
        let mut movie = f.item(63, BaseItemKind::Movie, None, None).await;
        movie.channel_id = Some(channel.id.clone());
        f.save(&movie).await;
        for admin in [false, true] {
            set_permission(&f.db, &f.user.id, PermissionKind::IsAdministrator, admin)
                .await
                .expect("admin");
            for (all, selected, blocked, expected) in [
                (true, false, None, true),
                (false, false, None, false),
                (false, true, None, true),
                (true, true, Some(&channel.id), false),
                (false, false, Some(&other), true),
            ] {
                set_permission(&f.db, &f.user.id, PermissionKind::EnableAllChannels, all)
                    .await
                    .expect("channels");
                let enabled = if selected {
                    vec![channel.id.as_str()]
                } else {
                    vec![]
                };
                f.pref(PreferenceKind::EnabledChannels, &enabled).await;
                f.pref(
                    PreferenceKind::BlockedChannels,
                    &blocked.map(String::as_str).into_iter().collect::<Vec<_>>(),
                )
                .await;
                assert_eq!(
                    f.visible(&channel).await,
                    expected,
                    "channel: admin={admin}, all={all}"
                );
                assert_eq!(
                    f.visible(&movie).await,
                    expected,
                    "content: admin={admin}, all={all}"
                );
            }
        }
    }

    #[tokio::test]
    async fn live_tv_program_channel_id_is_not_a_plugin_channel_reference() {
        let f = Fixture::new().await;
        let mut program = f.item(65, BaseItemKind::LiveTvProgram, None, None).await;
        program.channel_id = Some(Uuid::from_u128(66).to_string());
        program.tags = Some("safe".into());
        f.save(&program).await;
        f.pref(PreferenceKind::AllowedTags, &["safe"]).await;
        f.pref(
            PreferenceKind::BlockedChannels,
            &[program.channel_id.as_deref().unwrap()],
        )
        .await;
        assert!(f.visible(&program).await);
        f.pref(PreferenceKind::BlockUnratedItems, &["LiveTvProgram"])
            .await;
        assert!(!f.visible(&program).await);
    }

    #[tokio::test]
    async fn disabled_library_and_parent_vs_standalone() {
        let f = Fixture::new().await;
        let library = f
            .item(70, BaseItemKind::CollectionFolder, Some("/library"), None)
            .await;
        let item = f
            .item(
                71,
                BaseItemKind::Movie,
                Some("/library/item"),
                Some(&library),
            )
            .await;
        let mut libraries = (*f.service.rating_libraries().await.expect("libraries").set).clone();
        libraries.options.insert(
            row_id(&library),
            ferrofin_model::configuration::LibraryOptions {
                enabled: false,
                ..Default::default()
            },
        );
        let context = f
            .service
            .load(std::slice::from_ref(&item), Some(&f.user), &libraries)
            .await
            .expect("context");
        assert!(context.visible(&item, false).expect("own policy"));
        assert!(!context.standalone(&item).expect("parent policy"));
    }

    #[tokio::test]
    async fn boxset_checks_linked_libraries_and_children() {
        let mut f = Fixture::new().await;
        let library = f
            .item(80, BaseItemKind::CollectionFolder, Some("/library"), None)
            .await;
        let mut movie = f
            .item(
                81,
                BaseItemKind::Movie,
                Some("/library/movie"),
                Some(&library),
            )
            .await;
        movie.official_rating = Some("R".to_owned());
        f.save(&movie).await;
        let boxset = f.item(82, BaseItemKind::BoxSet, None, None).await;
        let nested = f.item(83, BaseItemKind::BoxSet, None, None).await;
        for (parent, child) in [(&boxset, &nested), (&nested, &movie)] {
            crate::FerrofinLinkedChildrenService::new(f.db.clone())
                .upsert_linked_child(row_id(parent), row_id(child), 0)
                .await
                .expect("link");
        }
        f.pref(PreferenceKind::BlockedMediaFolders, &[&library.id])
            .await;
        assert!(!f.visible(&boxset).await);
        f.pref(PreferenceKind::BlockedMediaFolders, &[]).await;
        f.user.max_parental_rating_score = Some(13);
        assert!(
            !f.visible(&nested).await,
            "all linked children exceed the limit"
        );
        f.user.max_parental_rating_score = None;
        assert!(f.visible(&nested).await);
    }

    /// `Playlist.HasParentalAllowedChild` gates every arm of `Playlist.IsVisible`
    /// for a rating-limited user: the owner's own playlist hides when every
    /// member exceeds the limit, an empty one stays visible, and a file
    /// playlist outside the data directory follows the same rule.
    #[tokio::test]
    async fn playlists_need_a_parentally_allowed_member() {
        let mut f = Fixture::new().await;
        let library = f
            .item(90, BaseItemKind::CollectionFolder, Some("/library"), None)
            .await;
        let mut members = Vec::new();
        for (id, rating) in [(91, "R"), (92, "G")] {
            let mut movie = f
                .item(
                    id,
                    BaseItemKind::Movie,
                    Some(&format!("/library/{id}")),
                    Some(&library),
                )
                .await;
            movie.official_rating = Some(rating.to_owned());
            f.save(&movie).await;
            members.push(movie);
        }
        let mut owned = f
            .item(
                93,
                BaseItemKind::Playlist,
                Some("/server/data/playlists/owned"),
                None,
            )
            .await;
        owned.data = Some(serde_json::json!({"OwnerUserId": f.user.id}).to_string());
        f.save(&owned).await;
        let file = f
            .item(
                94,
                BaseItemKind::Playlist,
                Some("/library/list.m3u"),
                Some(&library),
            )
            .await;
        f.user.max_parental_rating_score = Some(13);
        assert!(f.visible(&owned).await, "an empty playlist stays visible");
        for playlist in [&owned, &file] {
            crate::FerrofinLinkedChildrenService::new(f.db.clone())
                .upsert_linked_child(row_id(playlist), row_id(&members[0]), 0)
                .await
                .expect("link");
        }
        assert!(!f.visible(&owned).await, "every member exceeds the limit");
        assert!(!f.visible(&file).await, "file playlists apply it too");
        f.user.max_parental_rating_score = None;
        assert!(f.visible(&owned).await && f.visible(&file).await);
        f.user.max_parental_rating_score = Some(13);
        crate::FerrofinLinkedChildrenService::new(f.db.clone())
            .upsert_linked_child(row_id(&owned), row_id(&members[1]), 1)
            .await
            .expect("link");
        assert!(f.visible(&owned).await, "one allowed member is enough");
    }

    /// `hidden_playlists` is the rule a playlist-only listing runs: another
    /// user's private playlist goes, the user's own, a share and open access
    /// stay, a playlist file takes base visibility, every arm needs
    /// `HasParentalAllowedChild`, and an administrator loses nothing.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn hidden_playlists_follow_the_playlist_rule() {
        let mut f = Fixture::new().await;
        let library = f
            .item(95, BaseItemKind::CollectionFolder, Some("/library"), None)
            .await;
        let mut rated = f
            .item(96, BaseItemKind::Movie, Some("/library/96"), Some(&library))
            .await;
        rated.official_rating = Some("R".to_owned());
        f.save(&rated).await;
        let shared = |id: u128, data: serde_json::Value| {
            let f = &f;
            async move {
                let mut row = f
                    .item(
                        id,
                        BaseItemKind::Playlist,
                        Some(&format!("/server/data/playlists/{id}")),
                        None,
                    )
                    .await;
                row.data = Some(data.to_string());
                f.save(&row).await;
                row
            }
        };
        let stranger = Uuid::from_u128(999);
        let private = shared(
            110,
            serde_json::json!({"OwnerUserId": stranger, "OpenAccess": false}),
        )
        .await;
        let own = shared(111, serde_json::json!({"OwnerUserId": f.user.id})).await;
        shared(
            112,
            serde_json::json!({"OwnerUserId": stranger, "Shares": [{"UserId": f.user.id}]}),
        )
        .await;
        shared(
            113,
            serde_json::json!({"OwnerUserId": stranger, "OpenAccess": true}),
        )
        .await;
        let file = f
            .item(
                114,
                BaseItemKind::Playlist,
                Some("/library/list.m3u"),
                Some(&library),
            )
            .await;
        let hidden = async |f: &Fixture| {
            f.service
                .hidden_playlists(&f.user, &[])
                .await
                .unwrap()
                .into_iter()
                .collect::<HashSet<Uuid>>()
        };
        assert_eq!(hidden(&f).await, HashSet::from([row_id(&private)]));

        // A playlist file does not take the share rule; base visibility hides it.
        f.pref(PreferenceKind::AllowedTags, &["unmatched"]).await;
        assert_eq!(
            hidden(&f).await,
            HashSet::from([row_id(&private), row_id(&file)])
        );
        f.pref(PreferenceKind::AllowedTags, &[]).await;

        // `HasParentalAllowedChild`: the owner's own and a file both need a member.
        for playlist in [&own, &file] {
            crate::FerrofinLinkedChildrenService::new(f.db.clone())
                .upsert_linked_child(row_id(playlist), row_id(&rated), 0)
                .await
                .expect("link");
        }
        f.user.max_parental_rating_score = Some(13);
        assert_eq!(
            hidden(&f).await,
            HashSet::from([row_id(&private), row_id(&own), row_id(&file)])
        );
        f.user.max_parental_rating_score = None;

        // Only the named top parents are read: nothing hangs off this one.
        assert_eq!(
            f.service
                .hidden_playlists(&f.user, &[Uuid::from_u128(0x5A5A)])
                .await
                .unwrap(),
            Vec::<Uuid>::new()
        );

        set_permission(&f.db, &f.user.id, PermissionKind::IsAdministrator, true)
            .await
            .expect("admin");
        assert_eq!(hidden(&f).await, HashSet::new(), "Jellyfin's answer");
    }

    /// A rating-limited user's `HasParentalAllowedChild` reads a playlist's members in doubling
    /// batches and stops at the first allowed one, with `linkedItems.Any`'s answer: a playlist
    /// whose first member is allowed reads that member alone, one whose only allowed member comes
    /// last still finds it, and one with none stays hidden (gl-1261).
    #[tokio::test]
    async fn playlist_members_are_read_until_one_is_allowed() {
        let mut f = Fixture::new().await;
        let library = f
            .item(120, BaseItemKind::CollectionFolder, Some("/library"), None)
            .await;
        let mut movies = Vec::new();
        for id in 121..=129 {
            let mut movie = f
                .item(
                    id,
                    BaseItemKind::Movie,
                    Some(&format!("/library/{id}")),
                    Some(&library),
                )
                .await;
            movie.official_rating = Some(if id == 121 { "G" } else { "R" }.to_owned());
            f.save(&movie).await;
            movies.push(movie);
        }
        let (allowed, rated) = movies.split_first().expect("movies");
        let playlist = async |f: &Fixture, id: u128, members: &[&BaseItemEntity]| {
            let mut row = f
                .item(
                    id,
                    BaseItemKind::Playlist,
                    Some(&format!("/server/data/playlists/{id}")),
                    None,
                )
                .await;
            row.data = Some(serde_json::json!({"OwnerUserId": f.user.id}).to_string());
            f.save(&row).await;
            for member in members {
                crate::FerrofinLinkedChildrenService::new(f.db.clone())
                    .upsert_linked_child(row_id(&row), row_id(member), 0)
                    .await
                    .expect("link");
            }
            row
        };
        let first = playlist(
            &f,
            130,
            &std::iter::once(allowed).chain(rated).collect::<Vec<_>>(),
        )
        .await;
        let last = playlist(&f, 131, &rated.iter().chain([allowed]).collect::<Vec<_>>()).await;
        let none = playlist(&f, 132, &rated.iter().collect::<Vec<_>>()).await;
        f.user.max_parental_rating_score = Some(13);

        let before = f.service.hierarchy_rows();
        assert!(f.visible(&first).await, "the first member is allowed");
        assert_eq!(
            f.service.hierarchy_rows() - before,
            2,
            "that member and the library above it, not the other eight"
        );
        assert!(f.visible(&last).await, "the last member is allowed");
        assert!(!f.visible(&none).await, "no member is allowed");
        let hidden = f.service.hidden_playlists(&f.user, &[]).await.unwrap();
        assert_eq!(hidden, vec![row_id(&none)], "one rule for the listing");
    }

    /// A member whose chain is cyclic fails only the playlist checks that ask for it: another
    /// user's private playlist holding it is hidden by its owner test, as it was when members
    /// were checked one at a time, and the listing goes on; the user's own fails (gl-1261).
    #[tokio::test]
    async fn a_cyclic_member_fails_only_the_playlist_that_asks() {
        let mut f = Fixture::new().await;
        let mut first = f.item(140, BaseItemKind::Folder, None, None).await;
        let second = f.item(141, BaseItemKind::Folder, None, Some(&first)).await;
        first.parent_id = Some(second.id.clone());
        f.save(&first).await;
        let movie = f
            .item(142, BaseItemKind::Movie, Some("/cycle/142"), Some(&second))
            .await;
        let playlist = async |f: &Fixture, id: u128, owner: Uuid| {
            let mut row = f
                .item(
                    id,
                    BaseItemKind::Playlist,
                    Some(&format!("/server/data/playlists/{id}")),
                    None,
                )
                .await;
            row.data = Some(serde_json::json!({"OwnerUserId": owner}).to_string());
            f.save(&row).await;
            crate::FerrofinLinkedChildrenService::new(f.db.clone())
                .upsert_linked_child(row_id(&row), row_id(&movie), 0)
                .await
                .expect("link");
            row
        };
        let private = playlist(&f, 143, Uuid::from_u128(999)).await;
        f.user.max_parental_rating_score = Some(13);
        assert_eq!(
            f.service.hidden_playlists(&f.user, &[]).await.unwrap(),
            vec![row_id(&private)]
        );
        let own = playlist(&f, 144, Uuid::parse_str(&f.user.id).expect("user id")).await;
        assert!(
            f.service
                .visible(std::slice::from_ref(&own), &f.user, true)
                .await
                .is_err()
        );
    }

    /// `playlist_policy` is `Playlist.IsVisible` minus the owner/share test,
    /// which the playlist manager answers itself: a shared playlist owned by
    /// someone else passes it, and only `HasParentalAllowedChild` can reject
    /// it; a playlist file also answers to `base.IsVisible`, its tags here.
    #[tokio::test]
    async fn playlist_policy_leaves_the_owner_check_to_the_manager() {
        let mut f = Fixture::new().await;
        let library = f
            .item(95, BaseItemKind::CollectionFolder, Some("/library"), None)
            .await;
        let mut movie = f
            .item(96, BaseItemKind::Movie, Some("/library/96"), Some(&library))
            .await;
        movie.official_rating = Some("R".to_owned());
        f.save(&movie).await;
        let mut shared = f
            .item(
                97,
                BaseItemKind::Playlist,
                Some("/server/data/playlists/theirs"),
                None,
            )
            .await;
        shared.data = Some(
            serde_json::json!({"OwnerUserId": Uuid::from_u128(999), "OpenAccess": false})
                .to_string(),
        );
        f.save(&shared).await;
        let mut file = f
            .item(
                98,
                BaseItemKind::Playlist,
                Some("/library/list.m3u"),
                Some(&library),
            )
            .await;
        assert_eq!(
            f.service
                .playlist_policy(&[shared.clone(), file.clone()], &f.user)
                .await
                .expect("policy"),
            [true, true],
            "another user's private playlist: the owner check is the manager's"
        );
        for playlist in [&shared, &file] {
            crate::FerrofinLinkedChildrenService::new(f.db.clone())
                .upsert_linked_child(row_id(playlist), row_id(&movie), 0)
                .await
                .expect("link");
        }
        f.user.max_parental_rating_score = Some(13);
        assert_eq!(
            f.service
                .playlist_policy(&[shared.clone(), file.clone()], &f.user)
                .await
                .expect("policy"),
            [false, false],
            "only an R member"
        );
        f.user.max_parental_rating_score = None;
        file.tags = Some("Private".to_owned());
        f.save(&file).await;
        f.pref(PreferenceKind::BlockedTags, &["private"]).await;
        assert_eq!(
            f.service
                .playlist_policy(&[file, shared], &f.user)
                .await
                .expect("policy"),
            [false, true],
            "a blocked tag hides the file, not the shared playlist"
        );
    }

    #[tokio::test]
    async fn adopted_playlist_tokens_and_rating_subscores() {
        let mut f = Fixture::new().await;
        let paths = Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            "/server",
            "/server/log",
            "/server/config",
            "/server/cache",
            "/server/web",
        ));
        f.service.paths = crate::virtual_paths::VirtualPathExpander::from_paths(paths);
        let mut playlist = f
            .item(
                85,
                BaseItemKind::Playlist,
                Some("%AppDataPath%/playlists/private"),
                None,
            )
            .await;
        playlist.data = Some(
            serde_json::json!({"OpenAccess":false,"OwnerUserId":Uuid::from_u128(999)}).to_string(),
        );
        f.save(&playlist).await;
        assert!(!f.visible(&playlist).await);
        let mut movie = f.item(86, BaseItemKind::Movie, None, None).await;
        movie.official_rating = Some("PG-13".to_owned());
        f.user.max_parental_rating_score = Some(13);
        f.user.max_parental_rating_sub_score = Some(-1);
        assert!(!f.visible(&movie).await);
        f.user.max_parental_rating_sub_score = None;
        assert!(f.visible(&movie).await);
    }

    /// gl-848: `visible_item` hands its rows out as `ItemRepository::retrieve_item`
    /// does, with the path expanded (`BaseItemMapper.Map`); the chain rows too.
    #[tokio::test]
    async fn visible_item_hands_out_expanded_paths() {
        let mut f = Fixture::new().await;
        f.service.paths = crate::virtual_paths::VirtualPathExpander::from_paths(Arc::new(
            crate::app_paths::FerrofinServerApplicationPaths::new(
                "/server",
                "/server/log",
                "/server/config",
                "/server/cache",
                "/server/web",
            ),
        ));
        let library = f
            .item(
                87,
                BaseItemKind::CollectionFolder,
                Some("/views/recordings"),
                None,
            )
            .await;
        let folder = f
            .item(
                88,
                BaseItemKind::Folder,
                Some("%AppDataPath%/livetv/recordings"),
                Some(&library),
            )
            .await;
        let recording = f
            .item(
                89,
                BaseItemKind::Movie,
                Some("%AppDataPath%/livetv/recordings/a.ts"),
                Some(&folder),
            )
            .await;
        let (found, chain) = f
            .service
            .visible_item_with_chain(row_id(&recording), &f.user)
            .await
            .expect("lookup")
            .expect("visible");
        assert_eq!(
            found.path.as_deref(),
            Some("/server/data/livetv/recordings/a.ts")
        );
        let folder_row = chain
            .iter()
            .find(|row| row_id(row) == row_id(&folder))
            .expect("the folder in the chain");
        assert_eq!(
            folder_row.path.as_deref(),
            Some("/server/data/livetv/recordings")
        );
    }

    /// gl-425: `GetItemById(id, user)` finds nothing for a row whose stored `Type` names no
    /// kind (`DeserializeBaseItem` returns null for it), and the chain handed back leaves such
    /// an ancestor out, as `retrieve_item` does.
    #[tokio::test]
    async fn visible_item_skips_a_row_of_an_unknown_type() {
        let f = Fixture::new().await;
        let library = f
            .item(90, BaseItemKind::CollectionFolder, Some("/media"), None)
            .await;
        let mut folder = f
            .item(
                91,
                BaseItemKind::Folder,
                Some("/media/gone"),
                Some(&library),
            )
            .await;
        let movie = f
            .item(
                92,
                BaseItemKind::Movie,
                Some("/media/gone/a.mkv"),
                Some(&folder),
            )
            .await;
        folder.type_ = "Jellyfin.Plugin.Gone.Folder".to_owned();
        f.save(&folder).await;

        let gone = f.service.visible_item(row_id(&folder), &f.user).await;
        assert!(gone.expect("lookup").is_none());
        let (_, chain) = f
            .service
            .visible_item_with_chain(row_id(&movie), &f.user)
            .await
            .expect("lookup")
            .expect("visible");
        assert!(chain.iter().all(|row| row_id(row) != row_id(&folder)));
        assert!(chain.iter().any(|row| row_id(row) == row_id(&library)));
    }

    /// A layout under a server rooted at `/server` whose library row and root row store
    /// `%AppDataPath%` paths, the token Jellyfin writes for a row under its data directory (a box
    /// set's or a playlist's, in a real database), to give every path reader a token to expand:
    /// the root, the user root, the library `shared` (stored `%AppDataPath%/media/shared`), the
    /// library `other`, the physical folder `/server/data/media/shared` under the root, and a
    /// movie in it.
    async fn virtual_path_layout(f: &mut Fixture) -> [BaseItemEntity; 6] {
        let paths = Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            "/server",
            "/server/log",
            "/server/config",
            "/server/cache",
            "/server/web",
        ));
        f.service.paths = crate::virtual_paths::VirtualPathExpander::from_paths(paths);
        let root = f
            .item(
                0xa0,
                BaseItemKind::AggregateFolder,
                Some("%AppDataPath%/root"),
                None,
            )
            .await;
        let user_root = f
            .item(
                0xa1,
                BaseItemKind::UserRootFolder,
                Some("/server/root/default"),
                Some(&root),
            )
            .await;
        let shared = f
            .item(
                0xa2,
                BaseItemKind::CollectionFolder,
                Some("%AppDataPath%/media/shared"),
                Some(&user_root),
            )
            .await;
        let other = f
            .item(
                0xa3,
                BaseItemKind::CollectionFolder,
                Some("/views/other"),
                Some(&user_root),
            )
            .await;
        let physical = f
            .item(
                0xa4,
                BaseItemKind::Folder,
                Some("/server/data/media/shared"),
                Some(&root),
            )
            .await;
        let movie = f
            .item(
                0xa5,
                BaseItemKind::Movie,
                Some("/server/data/media/shared/a.mkv"),
                Some(&physical),
            )
            .await;
        [root, user_root, shared, other, physical, movie]
    }

    /// A library row served from the cached library set, whose stored path holds
    /// `%AppDataPath%`, still decides membership on its expanded path: blocking it hides the
    /// movie, blocking the other library does not, and a linked child counts as in it
    /// (gl-1001).
    #[tokio::test]
    async fn a_cached_library_with_a_virtual_path_still_decides_membership() {
        /// How many of a box set's children `folder_children` keeps: `movie`, linked, with
        /// `root` as the user's one root folder.
        async fn linked(f: &Fixture, movie: &BaseItemEntity, root: &BaseItemEntity) -> usize {
            let child = FolderChild {
                item: movie.clone(),
                linked: true,
            };
            f.service
                .folder_children(vec![child], &f.user, true, std::slice::from_ref(root))
                .await
                .expect("children")
                .len()
        }
        let mut f = Fixture::new().await;
        let [root, _, shared, other, _, movie] = virtual_path_layout(&mut f).await;
        assert!(f.visible(&movie).await);
        // The rows handed back are expanded as `ItemRepository::retrieve_item` reads them
        // (gl-848), after the check; the check's own expansion stays inside it, and the cached
        // set keeps the stored path (`the_context_borrows_caller_and_cached_rows`).
        let (item, chain) = f
            .service
            .visible_item_with_chain(row_id(&shared), &f.user)
            .await
            .expect("lookup")
            .expect("visible");
        assert_eq!(
            item.path.as_deref(),
            Some("/server/data/media/shared"),
            "the library, expanded"
        );
        let above = chain.iter().find(|row| row.id == root.id).expect("root");
        assert_eq!(
            above.path.as_deref(),
            Some("/server/data/root"),
            "the root, expanded"
        );
        assert_eq!(linked(&f, &movie, &shared).await, 1, "in a root");
        assert_eq!(linked(&f, &movie, &other).await, 0, "in no root");
        f.pref(PreferenceKind::BlockedMediaFolders, &[&other.id])
            .await;
        assert!(f.visible(&movie).await, "another library blocked");
        f.pref(PreferenceKind::BlockedMediaFolders, &[&shared.id])
            .await;
        assert!(!f.visible(&movie).await, "its library blocked");
        let found = f.service.visible_item(row_id(&movie), &f.user).await;
        assert!(found.expect("lookup").is_none());
    }

    /// The context holds the caller's rows and the cached library set's rows themselves, not
    /// copies; a cached row whose stored path holds a token is the one copied, its path expanded,
    /// and the cached set keeps the stored path (gl-1001). A row only the hierarchy walk read is
    /// owned, beside the borrowed and the copied ones in the same context (gl-1493).
    #[tokio::test]
    async fn the_context_borrows_caller_and_cached_rows() {
        let mut f = Fixture::new().await;
        let [root, user_root, shared, other, physical, movie] = virtual_path_layout(&mut f).await;
        let libraries = f.service.rating_libraries().await.expect("libraries");
        let items = [movie];
        let context = f
            .service
            .load(&items, Some(&f.user), &libraries.set)
            .await
            .expect("context");
        let held = |row: &BaseItemEntity| -> &BaseItemEntity { &context.rows[&row_id(row)] };
        let cached = |row: &BaseItemEntity| {
            context
                .libraries
                .rows
                .iter()
                .chain(&context.libraries.ancestors)
                .find(|cached| cached.id == row.id)
                .expect("cached")
        };
        let caller = &items[0];
        assert!(std::ptr::eq(held(caller), caller), "the caller's row");
        assert!(
            std::ptr::eq(held(&other), cached(&other)),
            "a cached library"
        );
        assert!(
            std::ptr::eq(held(&user_root), cached(&user_root)),
            "a cached ancestor"
        );
        for (row, expanded) in [
            (&shared, "/server/data/media/shared"),
            (&root, "/server/data/root"),
        ] {
            assert!(!std::ptr::eq(held(row), cached(row)), "{expanded}: a copy");
            assert_eq!(held(row).path.as_deref(), Some(expanded));
            assert_eq!(cached(row).path, row.path, "the stored path stays cached");
        }
        assert!(
            matches!(context.rows[&row_id(&physical)], RowRef::Owned(_)),
            "read by the hierarchy walk"
        );
        assert_eq!(
            held(&physical).path,
            physical.path,
            "a path without a token"
        );
        assert_eq!(
            context.libraries(&items[0]).expect("libraries"),
            [row_id(&shared)]
        );
    }

    /// A library only its `PhysicalLocationsList` ties to `/media/only`: its row's own path is
    /// elsewhere and it has no options file, so no `PathInfos` either. Returned with a movie in
    /// that location, under a location folder parented to the root folder, Jellyfin's layout.
    async fn location_only_library(
        f: &Fixture,
        location: &str,
    ) -> (BaseItemEntity, BaseItemEntity) {
        let root = f
            .item(0xb0, BaseItemKind::AggregateFolder, Some("/root"), None)
            .await;
        let physical = f
            .item(0xb1, BaseItemKind::Folder, Some("/media/only"), Some(&root))
            .await;
        let mut library = f
            .item(
                0xb2,
                BaseItemKind::CollectionFolder,
                Some("/views/only"),
                None,
            )
            .await;
        library.data = Some(locations_data(&[location]));
        f.save(&library).await;
        let movie = f
            .item(
                0xb3,
                BaseItemKind::Movie,
                Some("/media/only/a.mkv"),
                Some(&physical),
            )
            .await;
        (library, movie)
    }

    fn locations_data(locations: &[&str]) -> String {
        serde_json::json!({ "PhysicalLocationsList": locations }).to_string()
    }

    /// A library reached only through `PhysicalLocationsList` decides its item's access, whatever
    /// the case of the stored path, and a save of the library's row replaces the list by the
    /// next check: the list goes with the rows.
    #[tokio::test]
    async fn a_library_matched_only_through_physical_locations_decides_access() {
        let f = Fixture::new().await;
        let (mut library, movie) = location_only_library(&f, "/MEDIA/ONLY").await;
        let other = f
            .item(
                0xb4,
                BaseItemKind::CollectionFolder,
                Some("/views/other"),
                None,
            )
            .await;
        let libraries = f.service.rating_libraries().await.expect("libraries");
        assert!(
            libraries
                .set
                .options
                .values()
                .all(|options| options.path_infos.is_empty()),
            "nothing but the list can match"
        );
        let items = [movie.clone()];
        let context = f
            .service
            .load(&items, Some(&f.user), &libraries.set)
            .await
            .expect("context");
        assert_eq!(
            context.libraries(&items[0]).expect("libraries"),
            [row_id(&library)]
        );
        drop(context);

        assert!(f.visible(&movie).await, "nothing blocked");
        f.pref(PreferenceKind::BlockedMediaFolders, &[&other.id])
            .await;
        assert!(f.visible(&movie).await, "only another library blocked");
        f.pref(PreferenceKind::BlockedMediaFolders, &[&library.id])
            .await;
        assert!(!f.visible(&movie).await, "its library blocked");

        library.data = Some(locations_data(&["/media/elsewhere"]));
        f.save(&library).await;
        assert!(
            f.visible(&movie).await,
            "the saved list no longer reaches it, so no library holds it"
        );
    }

    /// The load parses each library's list once. A check, which asks for the item's libraries
    /// several times over, then parses none (gl-1060).
    #[tokio::test]
    async fn a_check_parses_no_library_data_once_the_set_is_loaded() {
        let f = Fixture::new().await;
        let (_, movie) = location_only_library(&f, "/media/only").await;
        f.item(
            0xb4,
            BaseItemKind::CollectionFolder,
            Some("/views/other"),
            None,
        )
        .await;
        let parses = crate::item_data::physical_location_parses();
        let _ = f.service.rating_libraries().await.expect("libraries");
        assert_eq!(
            crate::item_data::physical_location_parses() - parses,
            2,
            "one parse per library"
        );
        let parses = crate::item_data::physical_location_parses();
        assert!(f.visible(&movie).await);
        assert_eq!(crate::item_data::physical_location_parses() - parses, 0);
    }

    /// A caller's copy of a library row stands in for the set's in the context, and its
    /// `PhysicalLocationsList` with it: `folder_children` passes the roots it read as items, and
    /// such a row can be newer than the set. Here one copy has left the path the set's row names
    /// and the other has moved onto it.
    #[tokio::test]
    async fn a_callers_copy_of_a_library_row_is_matched_on_its_own_locations() {
        let f = Fixture::new().await;
        let (library, movie) = location_only_library(&f, "/media/only").await;
        let other = f
            .item(
                0xb4,
                BaseItemKind::CollectionFolder,
                Some("/views/other"),
                None,
            )
            .await;
        let libraries = f.service.rating_libraries().await.expect("libraries");
        let mut left = library.clone();
        left.data = Some(locations_data(&["/media/moved"]));
        let mut arrived = other.clone();
        arrived.data = Some(locations_data(&["/media/only"]));
        let items = [movie, left, arrived];
        let context = f
            .service
            .load(&items, Some(&f.user), &libraries.set)
            .await
            .expect("context");
        assert_eq!(
            context.libraries(&items[0]).expect("libraries"),
            [row_id(&other)]
        );
    }

    /// The set keeps each list as stored, so a token expands with the current directories: a
    /// changed metadata directory holds at the next check, with the same set still cached.
    #[tokio::test]
    async fn physical_locations_expand_with_the_current_directories() {
        let mut f = Fixture::new().await;
        let paths = Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            "/server",
            "/server/log",
            "/server/config",
            "/server/cache",
            "/server/web",
        ));
        f.service.paths = crate::virtual_paths::VirtualPathExpander::from_paths(Arc::clone(&paths));
        let (library, movie) = location_only_library(&f, "%MetadataPath%/only").await;
        let libraries = f.service.rating_libraries().await.expect("libraries");
        assert_eq!(
            libraries.set.physical_locations[&row_id(&library)],
            ["%MetadataPath%/only"],
            "held as stored"
        );
        let cached = libraries
            .set
            .rows
            .iter()
            .find(|row| row.id == library.id)
            .expect("cached");
        assert_eq!(cached.data, library.data, "the stored row stays as stored");
        let items = [movie];
        let context = f
            .service
            .load(&items, Some(&f.user), &libraries.set)
            .await
            .expect("context");
        let matched = context.libraries(&items[0]).expect("libraries");
        assert!(
            matched.is_empty(),
            "/server/data/metadata/only is not the folder's path: {matched:?}"
        );
        drop(context);
        paths.set_internal_metadata_path(Some("/media"));
        let cached = f.service.rating_libraries().await.expect("libraries");
        assert!(Arc::ptr_eq(&cached.set, &libraries.set), "the same set");
        let context = f
            .service
            .load(&items, Some(&f.user), &cached.set)
            .await
            .expect("context");
        assert_eq!(
            context.libraries(&items[0]).expect("libraries"),
            [row_id(&library)]
        );
    }

    #[tokio::test]
    async fn reading_adopted_library_options_does_not_write() {
        let f = Fixture::new().await;
        let dir = tempfile::tempdir().expect("tempdir");
        tokio::fs::write(
            dir.path().join("options.xml"),
            "<LibraryOptions><Enabled>false</Enabled></LibraryOptions>",
        )
        .await
        .expect("xml");
        let folder = f
            .item(
                87,
                BaseItemKind::CollectionFolder,
                dir.path().to_str(),
                None,
            )
            .await;
        assert!(!f.visible(&folder).await);
        assert!(!dir.path().join("options.json").exists());
    }

    #[tokio::test]
    async fn only_a_library_whose_options_disable_it_is_dropped() {
        let f = Fixture::new().await;
        let dir = tempfile::tempdir().expect("dir");
        tokio::fs::write(
            dir.path().join("options.xml"),
            "<LibraryOptions><Enabled>false</Enabled></LibraryOptions>",
        )
        .await
        .expect("xml");
        let disabled = f
            .item(
                88,
                BaseItemKind::CollectionFolder,
                dir.path().to_str(),
                None,
            )
            .await;
        let open = f
            .item(89, BaseItemKind::CollectionFolder, Some("/open"), None)
            .await;
        let playlists = f.item(91, BaseItemKind::PlaylistsFolder, None, None).await;
        let kept = f
            .service
            .without_disabled_libraries(vec![disabled, open.clone(), playlists.clone()])
            .await
            .expect("kept");
        let kept: Vec<_> = kept.iter().map(row_id).collect();
        assert_eq!(kept, [row_id(&open), row_id(&playlists)]);
    }

    #[tokio::test]
    async fn policy_storage_errors_are_not_invisibility() {
        let f = Fixture::new().await;
        let item = f.item(90, BaseItemKind::Movie, None, None).await;
        f.db.pool().close().await;
        assert!(f.service.visible(&[item], &f.user, true).await.is_err());
    }
}
