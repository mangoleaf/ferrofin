// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Upstream's `AncestorWalkTests` (the walk and `ResolveAncestors`; the
//! compiled-rule and requirement cases come with the engine), against a fake
//! library shaped like upstream's `TestLibraryManager`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use ferrofin_model::data::BaseItemKind;
use uuid::Uuid;

use super::{AncestorTree, TreeNode, resolve, resolve_ancestors};
use crate::smart_lists::operand::AncestorValues;

/// Upstream's `TestLibraryManager`: items by id, `GetCollectionFolders`
/// answers by anchor id, virtual folders, and a count of lookups per id.
#[derive(Default)]
struct FakeLibrary {
    items: HashMap<Uuid, TreeNode>,
    collection_folders: HashMap<Uuid, Vec<Uuid>>,
    /// `(library id, locations)`.
    virtual_folders: Vec<(Uuid, Vec<String>)>,
    calls: RefCell<HashMap<Uuid, usize>>,
}

impl FakeLibrary {
    fn add(&mut self, node: TreeNode) -> Uuid {
        let id = node.id;
        self.items.insert(id, node);
        id
    }

    fn folder(&mut self, name: &str, tag: Option<&str>) -> Uuid {
        self.add(TreeNode {
            id: Uuid::new_v4(),
            kind: Some(BaseItemKind::Folder),
            path: Some(format!("/media/{name}")),
            containing_folder_path: Some(format!("/media/{name}")),
            tags: tag.map_or_else(Vec::new, |t| vec![t.to_owned()]),
            ..TreeNode::default()
        })
    }

    fn item(&mut self, kind: BaseItemKind) -> Uuid {
        self.add(TreeNode {
            id: Uuid::new_v4(),
            kind: Some(kind),
            ..TreeNode::default()
        })
    }

    /// `TestItems.Under`: sets `child`'s parent.
    fn under(&mut self, child: Uuid, parent: Uuid) -> Uuid {
        self.node_mut(child).parent_id = Some(parent);
        child
    }

    fn node_mut(&mut self, id: Uuid) -> &mut TreeNode {
        self.items.get_mut(&id).expect("node")
    }

    fn get(&self, id: Uuid) -> TreeNode {
        self.items[&id].clone()
    }

    fn calls_for(&self, ids: &[Uuid]) -> usize {
        let calls = self.calls.borrow();
        ids.iter()
            .map(|id| calls.get(id).copied().unwrap_or(0))
            .sum()
    }
}

impl AncestorTree for FakeLibrary {
    fn node(&self, id: Uuid) -> Option<&TreeNode> {
        *self.calls.borrow_mut().entry(id).or_default() += 1;
        self.items.get(&id)
    }

    fn collection_folders(&self, anchor: &TreeNode) -> Vec<&TreeNode> {
        *self.calls.borrow_mut().entry(anchor.id).or_default() += 1;
        self.collection_folders
            .get(&anchor.id)
            .into_iter()
            .flatten()
            .filter_map(|id| self.items.get(id))
            .collect()
    }

    fn path_libraries(&self, anchor: &TreeNode) -> Vec<&TreeNode> {
        let paths = [&anchor.path, &anchor.containing_folder_path];
        self.virtual_folders
            .iter()
            .filter(|(_, locations)| {
                locations.iter().any(|location| {
                    paths
                        .iter()
                        .filter_map(|p| p.as_deref())
                        .any(|path| path == location || path.starts_with(&format!("{location}/")))
                })
            })
            .filter_map(|(id, _)| self.items.get(id))
            .collect()
    }
}

fn tags(values: &AncestorValues) -> Vec<&str> {
    values.tags.iter().map(String::as_str).collect()
}

/// series under `top`, season under series, episode under season.
fn show(lib: &mut FakeLibrary, top: Uuid) -> (Uuid, Uuid, Uuid) {
    let series = lib.item(BaseItemKind::Series);
    let season = lib.item(BaseItemKind::Season);
    let episode = lib.item(BaseItemKind::Episode);
    lib.under(series, top);
    lib.under(season, series);
    lib.under(episode, season);
    (series, season, episode)
}

#[test]
fn resolve_finds_tag_set_on_the_season_the_level_the_old_code_skipped() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("shows", None);
    let (series, season, episode) = show(&mut lib, top);
    lib.node_mut(series).tags = vec!["seriestag01".into()];
    lib.node_mut(season).tags = vec!["seasontag99".into()];

    let values = resolve(&lib.get(episode), &lib, &mut HashMap::new());

    assert!(tags(&values).contains(&"seasontag99"));
    assert!(tags(&values).contains(&"seriestag01"));
}

#[test]
fn resolve_unions_library_folder_values_not_reachable_via_parent_chain() {
    let mut lib = FakeLibrary::default();
    let library = lib.folder("Serier", Some("librarytag01"));
    let top = lib.folder("shows", None);
    lib.collection_folders.insert(top, vec![library]);
    let (_, _, episode) = show(&mut lib, top);
    assert_eq!(lib.get(top).parent_id, None);

    let values = resolve(&lib.get(episode), &lib, &mut HashMap::new());

    assert!(tags(&values).contains(&"librarytag01"));
}

#[test]
fn resolve_collects_tags_studios_and_genres_in_one_walk() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("shows", None);
    lib.node_mut(top).genres = vec!["Documentary".into()];
    let (series, season, episode) = show(&mut lib, top);
    lib.node_mut(series).studios = vec!["Channel 4".into()];
    lib.node_mut(season).tags = vec!["seasontag99".into()];

    let values = resolve(&lib.get(episode), &lib, &mut HashMap::new());

    assert!(tags(&values).contains(&"seasontag99"));
    assert!(values.studios.contains(&"Channel 4".to_owned()));
    assert!(values.genres.contains(&"Documentary".to_owned()));
}

#[test]
fn resolve_memo_hit_costs_no_library_calls() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("shows", None);
    let (series, season, first) = show(&mut lib, top);
    lib.node_mut(season).tags = vec!["seasontag99".into()];
    let second = lib.item(BaseItemKind::Episode);
    lib.under(second, season);

    let mut memo = HashMap::new();
    resolve(&lib.get(first), &lib, &mut memo);

    let before = lib.calls_for(&[season, series, top, second]);
    let values = resolve(&lib.get(second), &lib, &mut memo);
    let after = lib.calls_for(&[season, series, top, second]);

    assert_eq!(before, after);
    assert!(tags(&values).contains(&"seasontag99"));
}

#[test]
fn resolve_memoizes_one_entry_per_ancestor_node() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("shows", None);
    let (series, season, first) = show(&mut lib, top);
    lib.node_mut(season).tags = vec!["seasontag99".into()];
    let second = lib.item(BaseItemKind::Episode);
    lib.under(second, season);

    let mut memo = HashMap::new();
    resolve(&lib.get(first), &lib, &mut memo);
    resolve(&lib.get(second), &lib, &mut memo);

    assert_eq!(memo.len(), 3);
    for id in [season, series, top] {
        assert!(memo.contains_key(&id));
    }
    assert!(!memo.contains_key(&first));
    assert!(!memo.contains_key(&second));
}

#[test]
fn resolve_cycle_terminates_and_writes_no_memo_entries() {
    let mut lib = FakeLibrary::default();
    let a = lib.folder("cycle-a", Some("atag"));
    let b = lib.folder("cycle-b", Some("btag"));
    lib.under(a, b);
    lib.under(b, a);
    let movie = lib.item(BaseItemKind::Movie);
    lib.under(movie, a);

    let mut memo = HashMap::new();
    let values = resolve(&lib.get(movie), &lib, &mut memo);

    assert!(memo.is_empty());
    assert!(tags(&values).contains(&"atag"));
    assert!(tags(&values).contains(&"btag"));
}

#[test]
fn resolve_truncated_walk_still_returns_library_values() {
    let mut lib = FakeLibrary::default();
    let folders: Vec<Uuid> = (0..25)
        .map(|i| lib.folder(&format!("deep-{i}"), Some(&format!("tag{i}"))))
        .collect();
    for pair in folders.windows(2) {
        lib.under(pair[0], pair[1]);
    }
    let library = lib.folder("Deep Library", Some("librarytag-deep"));
    lib.collection_folders.insert(folders[19], vec![library]);
    let movie = lib.item(BaseItemKind::Movie);
    lib.under(movie, folders[0]);

    let mut memo = HashMap::new();
    let values = resolve(&lib.get(movie), &lib, &mut memo);

    let tags = tags(&values);
    assert!(tags.contains(&"librarytag-deep"));
    assert!(tags.contains(&"tag0"));
    assert!(tags.contains(&"tag19"));
    assert!(!tags.contains(&"tag20"));
    assert!(memo.is_empty());
}

#[test]
fn resolve_extra_with_no_parent_resolves_via_owner() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("shows", None);
    let series = lib.item(BaseItemKind::Series);
    lib.node_mut(series).tags = vec!["ownertag".into()];
    lib.under(series, top);
    let extra = lib.item(BaseItemKind::Video);
    lib.node_mut(extra).owner_id = Some(series);
    assert_eq!(lib.get(extra).parent_id, None);

    let values = resolve(&lib.get(extra), &lib, &mut HashMap::new());

    assert!(tags(&values).contains(&"ownertag"));
}

#[test]
fn resolve_stops_at_walk_boundary_does_not_climb_into_aggregate_folder() {
    let mut lib = FakeLibrary::default();
    let root = lib.item(BaseItemKind::AggregateFolder);
    lib.node_mut(root).tags = vec!["roottag".into()];
    let top = lib.folder("shows", Some("foldertag"));
    lib.under(top, root);
    let movie = lib.item(BaseItemKind::Movie);
    lib.under(movie, top);

    let values = resolve(&lib.get(movie), &lib, &mut HashMap::new());
    assert!(tags(&values).contains(&"foldertag"));
    assert!(!tags(&values).contains(&"roottag"));

    // Directly off the boundary with no library: the shared empty instance.
    let direct = lib.item(BaseItemKind::Movie);
    lib.under(direct, root);
    let values = resolve(&lib.get(direct), &lib, &mut HashMap::new());
    assert!(Arc::ptr_eq(&values, &AncestorValues::empty()));
}

#[test]
fn resolve_stops_at_user_root_folder_and_user_view_too() {
    for boundary in [BaseItemKind::UserRootFolder, BaseItemKind::UserView] {
        let mut lib = FakeLibrary::default();
        let root = lib.item(boundary);
        lib.node_mut(root).tags = vec!["roottag".into()];
        let movie = lib.item(BaseItemKind::Movie);
        lib.under(movie, root);
        let values = resolve(&lib.get(movie), &lib, &mut HashMap::new());
        assert!(values.tags.is_empty(), "{boundary:?}");
    }
}

#[test]
fn resolve_item_directly_under_boundary_still_inherits_library_values() {
    let mut lib = FakeLibrary::default();
    let root = lib.item(BaseItemKind::AggregateFolder);
    let movie = lib.item(BaseItemKind::Movie);
    lib.under(movie, root);
    let library = lib.folder("Filmer", Some("movielibtag"));
    lib.collection_folders.insert(movie, vec![library]);

    let values = resolve(&lib.get(movie), &lib, &mut HashMap::new());

    assert!(tags(&values).contains(&"movielibtag"));
}

#[test]
fn resolve_symlinked_library_unions_path_matched_library_with_the_wrong_collection_folder() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("shows", None);
    lib.node_mut(top).path = Some("/virtual/recommended/shows".into());
    let movie = lib.item(BaseItemKind::Movie);
    lib.under(movie, top);
    lib.node_mut(movie).path = Some("/virtual/recommended/shows/Symlinked Movie.mkv".into());

    let source = lib.folder("Source Library", Some("sourcelibtag"));
    lib.collection_folders.insert(top, vec![source]);
    let recommended = lib.folder("Recommended", Some("virtuallibtag"));
    lib.virtual_folders
        .push((recommended, vec!["/virtual/recommended".into()]));

    let values = resolve(&lib.get(movie), &lib, &mut HashMap::new());

    assert!(tags(&values).contains(&"virtuallibtag"));
    assert!(tags(&values).contains(&"sourcelibtag"));
}

#[test]
fn resolve_unresolvable_parent_still_inherits_library_values() {
    let mut lib = FakeLibrary::default();
    let orphan = lib.item(BaseItemKind::Movie);
    lib.node_mut(orphan).parent_id = Some(Uuid::new_v4());
    let library = lib.folder("Filmer", Some("orphanlibtag"));
    lib.collection_folders.insert(orphan, vec![library]);

    let values = resolve(&lib.get(orphan), &lib, &mut HashMap::new());

    assert!(tags(&values).contains(&"orphanlibtag"));
}

#[test]
fn resolve_dedupes_ordinally_across_levels() {
    let mut lib = FakeLibrary::default();
    let library = lib.folder("Serier", Some("Series01"));
    let top = lib.folder("shows", None);
    lib.collection_folders.insert(top, vec![library]);
    let (_, season, episode) = show(&mut lib, top);
    lib.node_mut(season).tags = vec!["series01".into()];

    let values = resolve(&lib.get(episode), &lib, &mut HashMap::new());

    assert_eq!(tags(&values), ["Series01", "series01"]);
}

#[test]
fn resolve_ancestors_returns_chain_and_library_excluding_the_item() {
    let mut lib = FakeLibrary::default();
    let library = lib.folder("Serier", None);
    let top = lib.folder("shows", None);
    lib.collection_folders.insert(top, vec![library]);
    let (series, season, episode) = show(&mut lib, top);

    let ancestors = resolve_ancestors(&lib.get(episode), &lib, &mut HashMap::new());

    assert_eq!(&*ancestors, [library, top, series, season]);
    assert!(!ancestors.contains(&episode));
}

#[test]
fn resolve_ancestors_memo_hit_costs_no_library_calls() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("music", None);
    let album = lib.item(BaseItemKind::MusicAlbum);
    let first = lib.item(BaseItemKind::Audio);
    let second = lib.item(BaseItemKind::Audio);
    lib.under(album, top);
    lib.under(first, album);
    lib.under(second, album);

    let mut memo = HashMap::new();
    let first_ancestors = resolve_ancestors(&lib.get(first), &lib, &mut memo);
    let before = lib.calls_for(&[album, top, second]);
    let second_ancestors = resolve_ancestors(&lib.get(second), &lib, &mut memo);
    let after = lib.calls_for(&[album, top, second]);

    assert_eq!(before, after);
    assert!(Arc::ptr_eq(&first_ancestors, &second_ancestors));
    assert!(second_ancestors.contains(&album));
}

#[test]
fn resolve_ancestors_stops_at_walk_boundary() {
    let mut lib = FakeLibrary::default();
    let root = lib.item(BaseItemKind::AggregateFolder);
    let top = lib.folder("movies", None);
    lib.under(top, root);
    let movie = lib.item(BaseItemKind::Movie);
    lib.under(movie, top);

    assert_eq!(
        &*resolve_ancestors(&lib.get(movie), &lib, &mut HashMap::new()),
        [top]
    );
    let direct = lib.item(BaseItemKind::Movie);
    lib.under(direct, root);
    assert!(resolve_ancestors(&lib.get(direct), &lib, &mut HashMap::new()).is_empty());
}

#[test]
fn resolve_ancestors_extra_resolves_via_owner() {
    let mut lib = FakeLibrary::default();
    let top = lib.folder("shows", None);
    let series = lib.item(BaseItemKind::Series);
    lib.under(series, top);
    let extra = lib.item(BaseItemKind::Video);
    lib.node_mut(extra).owner_id = Some(series);

    let ancestors = resolve_ancestors(&lib.get(extra), &lib, &mut HashMap::new());

    assert!(ancestors.contains(&series));
    assert!(ancestors.contains(&top));
}

/// A library both `GetCollectionFolders` and the path match find is one
/// ancestor, not two (`AppendAncestor`).
#[test]
fn resolve_ancestors_lists_a_library_found_twice_once() {
    let mut lib = FakeLibrary::default();
    let library = lib.folder("Filmer", None);
    let top = lib.folder("movies", None);
    lib.collection_folders.insert(top, vec![library]);
    lib.virtual_folders
        .push((library, vec!["/media/movies".into()]));
    let movie = lib.item(BaseItemKind::Movie);
    lib.under(movie, top);

    let ancestors = resolve_ancestors(&lib.get(movie), &lib, &mut HashMap::new());

    assert_eq!(&*ancestors, [library, top]);
}
