// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The one ancestor walk: upstream's `AncestorValueResolver`.
//!
//! It serves both the inherited tags, studios and genres ([`resolve`]) and
//! parent favorites ([`resolve_ancestors`]), so both share one set of
//! boundary, cycle, depth-cap, truncation, owner-fallback and library-union
//! rules.
//!
//! The walk is the parent chain (stopping before an `AggregateFolder`,
//! `UserRootFolder` or `UserView`), each step falling back to the owner for
//! an extra, united with the libraries of the chain's top: a library is
//! never in the `ParentId` chain, so a parents-only walk would miss its
//! values. The memo is keyed by ancestor node id and consulted on the item's
//! raw parent id before any node is looked up, so every item under one
//! container after the first costs one map lookup.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::Arc;

use ferrofin_model::data::BaseItemKind;
use uuid::Uuid;

use super::operand::{AncestorValues, NodeValues};

/// Runaway and cycle insurance only; it must never bind on a real library
/// (an episode is 4 deep, `/music/Artist/Album/Disc/track` 5).
pub const MAX_ANCESTOR_DEPTH: usize = 20;

/// One node of the item tree, as the walk reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeNode {
    /// The item id.
    pub id: Uuid,
    /// Its kind; `None` for a type Ferrofin does not know.
    pub kind: Option<BaseItemKind>,
    /// `ParentId`.
    pub parent_id: Option<Uuid>,
    /// `OwnerId` (an extra's owner).
    pub owner_id: Option<Uuid>,
    /// `Path`.
    pub path: Option<String>,
    /// `ContainingFolderPath`: the path itself for a folder, its directory
    /// for a file.
    pub containing_folder_path: Option<String>,
    /// The node's own tags.
    pub tags: Vec<String>,
    /// The node's own studios.
    pub studios: Vec<String>,
    /// The node's own genres.
    pub genres: Vec<String>,
}

impl TreeNode {
    fn values(&self) -> NodeValues<'_> {
        NodeValues {
            tags: &self.tags,
            studios: &self.studios,
            genres: &self.genres,
            is_music_album: self.kind == Some(BaseItemKind::MusicAlbum),
        }
    }

    /// Whether the walk stops before this node.
    fn is_boundary(&self) -> bool {
        matches!(
            self.kind,
            Some(
                BaseItemKind::AggregateFolder
                    | BaseItemKind::UserRootFolder
                    | BaseItemKind::UserView
            )
        )
    }
}

/// What the walk asks of the library: upstream's `ILibraryManager` calls.
pub trait AncestorTree {
    /// The node with `id` (`GetItemById`), or `None`.
    fn node(&self, id: Uuid) -> Option<&TreeNode>;
    /// The libraries `ILibraryManager.GetCollectionFolders(anchor)` answers.
    fn collection_folders(&self, anchor: &TreeNode) -> Vec<&TreeNode>;
    /// The libraries whose locations hold `anchor`'s path or containing
    /// folder (`LibraryManagerHelper.GetLibraryFoldersForItemPath`), which
    /// catches a symlinked or plugin-made library that
    /// [`Self::collection_folders`] resolves to its source.
    fn path_libraries(&self, anchor: &TreeNode) -> Vec<&TreeNode>;
}

/// The ancestors of `item` in walk order (library first, immediate parent
/// last), excluding the item: what [`resolve_ancestors`] memoizes.
pub type AncestorIds = Arc<[Uuid]>;

/// The values `item` inherits from its ancestors, excluding its own (the
/// engine unites the item's own field separately). Never fails: an item with
/// no resolvable ancestors still inherits its libraries' values.
pub fn resolve<S: BuildHasher>(
    item: &TreeNode,
    tree: &dyn AncestorTree,
    memo: &mut HashMap<Uuid, Arc<AncestorValues>, S>,
) -> Arc<AncestorValues> {
    walk(item, tree, memo, &AncestorValues::empty(), |acc, node| {
        acc.union(node.values())
    })
}

/// The ancestor nodes of `item`: the same walk as [`resolve`], returning the
/// node ids, for parent favorites (favorite state is per user, so the nodes
/// are needed rather than folded values). A library found by both of the
/// walk's routes appears once.
pub fn resolve_ancestors<S: BuildHasher>(
    item: &TreeNode,
    tree: &dyn AncestorTree,
    memo: &mut HashMap<Uuid, AncestorIds, S>,
) -> AncestorIds {
    walk(
        item,
        tree,
        memo,
        &Arc::from([]),
        |acc: &AncestorIds, node| {
            if acc.contains(&node.id) {
                Arc::clone(acc)
            } else {
                acc.iter().copied().chain([node.id]).collect()
            }
        },
    )
}

/// `node`'s parent (`GetParent()`), else its owner (`GetOwner()`, an extra's).
fn up<'t>(node: &TreeNode, tree: &'t dyn AncestorTree) -> Option<&'t TreeNode> {
    node.parent_id
        .and_then(|id| tree.node(id))
        .or_else(|| node.owner_id.and_then(|id| tree.node(id)))
}

fn walk<A: Clone, S: BuildHasher>(
    item: &TreeNode,
    tree: &dyn AncestorTree,
    memo: &mut HashMap<Uuid, A, S>,
    empty: &A,
    union: impl Fn(&A, &TreeNode) -> A,
) -> A {
    // Memo first, on the raw parent id: no node is looked up for a hit.
    if let Some(cached) = item.parent_id.and_then(|id| memo.get(&id)) {
        return cached.clone();
    }
    let Some(mut node) = up(item, tree).filter(|node| !node.is_boundary()) else {
        // No walkable ancestors: the libraries still count, which resolve
        // independently of the parent chain.
        return library_values(item, tree, empty, &union);
    };
    let mut chain: Vec<&TreeNode> = Vec::new();
    let mut visited = HashSet::new();
    let mut seed = None;
    let mut truncated = false;
    loop {
        if let Some(hit) = memo.get(&node.id) {
            seed = Some(hit.clone());
            break;
        }
        if !visited.insert(node.id) || chain.len() >= MAX_ANCESTOR_DEPTH {
            tracing::warn!(
                item_id = %node.id,
                "SmartLists ancestor walk stopped early (a cycle or the depth cap)"
            );
            truncated = true;
            break;
        }
        chain.push(node);
        match up(node, tree).filter(|next| !next.is_boundary()) {
            Some(next) => node = next,
            None => break,
        }
    }
    // The libraries come from the deepest node reached, truncated or not.
    let mut acc = match seed {
        Some(seed) => seed,
        None => chain.last().map_or_else(
            || empty.clone(),
            |top| library_values(top, tree, empty, &union),
        ),
    };
    for node in chain.iter().rev() {
        acc = union(&acc, node);
        // A truncated walk misses the chain's top: caching it would make a
        // later result depend on which item warmed the memo first.
        if !truncated {
            memo.insert(node.id, acc.clone());
        }
    }
    acc
}

/// The values of `anchor`'s libraries: `GetCollectionFolders` united with
/// the path-matched libraries (a library found by both counts once, which
/// the union's de-duplication sees to).
fn library_values<A: Clone>(
    anchor: &TreeNode,
    tree: &dyn AncestorTree,
    empty: &A,
    union: &impl Fn(&A, &TreeNode) -> A,
) -> A {
    tree.collection_folders(anchor)
        .into_iter()
        .chain(tree.path_libraries(anchor))
        .fold(empty.clone(), |acc, folder| union(&acc, folder))
}

#[cfg(test)]
mod tests;
