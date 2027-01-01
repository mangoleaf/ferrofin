//! What a plugin keeps of its own in the library: collections, playlists and
//! tags. It changes no others: the host keeps a record of them in the plugin's
//! state, under keys the plugin can neither read nor write.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::time::Instant;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{ImageType, MetadataField};
use ferrofin_model::playlists::{PlaylistCreationRequest, PlaylistUpdateRequest};
use ferrofin_traits::collections::{CollectionCreationOptions, PlaylistAccessLevel};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::DeleteOptions;
use ferrofin_traits::providers::ItemUpdateType;
use ferrofin_util::string_extensions::{equals_ordinal_ignore_case, get_clean_value};
use serde::{Deserialize, Serialize};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

use crate::access::Access;
use crate::bindings::types::{CollectionChanges, ItemScope, ItemTags};
use crate::capabilities::{
    COLLECTION_IDS_MAX, Collaborators, OUT_OF_TIME, StateMap, block_on_until, change_state,
    hold_files, parse_uuid, put_record, read_record, segment_item_kinds, user_row,
};

/// The most bytes of a list's name, and of the name it is sorted by.
/// Documented in the WIT contract, as are the limits below.
const NAME_MAX: usize = 256;

/// The most items a playlist or collection is given at once.
const LIST_ITEMS_MAX: usize = 5000;

/// The most characters of a collection's description.
const OVERVIEW_MAX: usize = 10_000;

/// The most bytes of a collection's poster.
const IMAGE_MAX: usize = 5 * 1024 * 1024;

/// The most items `set-own-tags` takes at once.
const TAGGED_ITEMS_MAX: usize = 1000;

/// The most tags a plugin has on an item.
const TAGS_MAX: usize = 20;

/// The most characters of a tag.
const TAG_MAX: usize = 100;

/// The record of the collections made before playlists had one: their ids. Each
/// comes into [`LISTS_KEY`] too the first time it is asked for, with the date it
/// has then.
const COLLECTIONS_KEY: &str = "host:collections";

/// The record of the lists: [`Lists`].
const LISTS_KEY: &str = "host:lists";

/// What the records of the tags are under, in parts by the first byte of the
/// item's id, as a state value is limited: a [`Tags`] each.
const TAGS_KEY: &str = "host:tags:";

/// The cap of the state for the record of a list that is in it already: one that
/// is over a limit an administrator lowered still finds and lets go of its lists.
const ROOM_ALREADY: usize = usize::MAX;

/// What a call on a list that is not there any more starts with.
const GONE: &str = "gone: the list was deleted, or is no longer the one this plugin made";

/// A list a plugin made. The id alone does not tell: it follows from the name
/// of the list's folder, so a user who deletes the list and makes one of that
/// name gets the same id.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Made {
    /// When the item was created, in seconds: the web client's metadata editor
    /// and a list's file round what is below.
    at: i64,
    /// Whose playlist it is; none for a collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<Uuid>,
}

type Lists = BTreeMap<Uuid, Made>;

/// The tags the plugin added, by item.
type Tags = BTreeMap<Uuid, Vec<String>>;

/// A list of the plugin that is still there.
struct Kept {
    row: BaseItemEntity,
    owner: Option<Uuid>,
}

/// The plugin a guest call comes from, and what the call may reach.
pub(crate) struct Own<'a> {
    pub access: Access<'a>,
    pub plugin_id: &'a str,
    pub state_path: Option<&'a Path>,
    pub state_cap: usize,
}

/// When `row` was created, as [`Made`] keeps it.
fn created(row: &BaseItemEntity) -> i64 {
    row.date_created.map_or(0, |date| date.timestamp())
}

/// The ids `raw`, at most `max`.
fn parse_items(raw: &[String], max: usize) -> Result<Vec<Uuid>, String> {
    if raw.len() > max {
        return Err(format!("at most {max} items per call"));
    }
    raw.iter().map(|id| parse_uuid("item id", id)).collect()
}

/// Checks a name for a list.
fn check_name(name: &str) -> Result<(), String> {
    if name.len() > NAME_MAX {
        return Err(format!("the name exceeds {NAME_MAX} bytes"));
    }
    if name.trim().is_empty() || name.contains(char::is_control) {
        return Err("a list needs a name on one line".to_owned());
    }
    Ok(())
}

/// The type of the poster `image`.
fn image_type(image: &[u8]) -> Result<&'static str, String> {
    if image.len() > IMAGE_MAX {
        return Err(format!("the image exceeds {IMAGE_MAX} bytes"));
    }
    match ferrofin_providers::sniff_image_ext(image) {
        Some("jpg") => Ok("image/jpeg"),
        Some("png") => Ok("image/png"),
        Some("webp") => Ok("image/webp"),
        _ => Err("the image is no JPEG, PNG or WebP file".to_owned()),
    }
}

impl Own<'_> {
    fn cx(&self) -> &Collaborators {
        self.access.cx
    }

    fn state_path(&self) -> Result<&Path, String> {
        self.state_path
            .ok_or_else(|| "state is not available in this context".to_owned())
    }

    /// Changes the records in a state of at most `cap` bytes, or without `save`
    /// only finds out whether they could be.
    fn record<T>(
        &self,
        cap: usize,
        save: bool,
        change: impl FnOnce(&mut StateMap) -> Result<T, String>,
    ) -> Result<T, String> {
        let path = self.state_path()?;
        let _hold = hold_files(self.cx().plugins.as_ref(), self.plugin_id)?;
        change_state(path, cap, save, change)
    }

    /// Checks that each of `ids` is an item, and one that `fits`.
    fn check_each(
        &self,
        ids: &[Uuid],
        fits: impl Fn(&BaseItemEntity) -> Result<(), String>,
    ) -> Result<(), String> {
        let ids: BTreeSet<&Uuid> = ids.iter().collect();
        let check = async {
            for id in ids {
                let item = self.cx().library.get_item_by_id(*id).await;
                match item.map_err(|e| format!("item lookup failed: {e}"))? {
                    Some(item) => fits(&item)?,
                    None => return Err(format!("no such library item {id}")),
                }
            }
            Ok(())
        };
        block_on_until(self.cx(), self.access.deadline, check)?
    }

    /// Checks the items `raw` for a playlist of `owner`. A folder is refused: a
    /// playlist takes all that is in it, so a call would have no limit.
    fn check_entries(&self, owner: Uuid, raw: &[String], ids: &[Uuid]) -> Result<(), String> {
        self.access.check_items_of(owner, raw)?;
        let single = segment_item_kinds();
        self.check_each(ids, |item| {
            match BaseItemKind::from_stored_type_name(&item.type_) {
                Some(kind) if single.contains(&kind) => Ok(()),
                _ => Err(format!(
                    "a playlist holds films, episodes, tracks and other videos, and {} is none",
                    item.id.to_lowercase()
                )),
            }
        })
    }

    /// Checks that the server can decode the poster `image`, under its own
    /// limits on images. It reads files only, so the poster is one for as long.
    fn check_image(&self, image: &[u8]) -> Result<(), String> {
        let path = self
            .state_path()?
            .with_file_name(format!("{}.poster", self.plugin_id));
        let decoded = std::fs::write(&path, image)
            .map_err(|e| format!("the image cannot be checked: {e}"))
            .and_then(|()| {
                let file = path.to_string_lossy();
                let decode = self.cx().images.get_image_blur_hash(&file);
                block_on_until(self.cx(), self.access.deadline, decode)
            });
        // Written over by the next one if it stays.
        let _ = std::fs::remove_file(&path);
        match decoded? {
            // Without a size to read, the hash is empty and nothing was decoded.
            Ok(hash) if !hash.is_empty() => Ok(()),
            _ => Err(
                "the image is broken, or larger than the server's limits on images allow"
                    .to_owned(),
            ),
        }
    }

    /// Records the list that `create` makes, and answers its id. A record
    /// without room for it is found out before it is made: nobody could change
    /// the list afterwards. The plugin's files are not held while it is made,
    /// which waits on the database: an uninstall in between leaves the list to
    /// the library, as one made before the uninstall is.
    fn make(
        &self,
        owner: Option<Uuid>,
        create: impl Future<Output = Result<Uuid, ServiceError>>,
    ) -> Result<String, String> {
        let add = |id: Uuid, at: i64| {
            move |map: &mut StateMap| {
                let mut lists: Lists = read_record(map, LISTS_KEY)?;
                lists.insert(id, Made { at, owner });
                put_record(map, LISTS_KEY, &lists)
            }
        };
        self.record(self.state_cap, false, add(Uuid::nil(), i64::MAX))?;
        let made = async {
            let id = create.await?;
            let row = self.cx().library.get_item_by_id(id).await?;
            Ok::<_, ServiceError>((id, row.as_ref().map_or(0, created)))
        };
        let (id, at) = (self.cx().handle.block_on(made))
            .map_err(|e| format!("the list was not created: {e}"))?;
        self.record(self.state_cap, true, add(id, at))?;
        Ok(id.to_string())
    }

    /// The list `raw` of this plugin: its id, and `None` for one that is gone. So
    /// is an id with nothing under it that the call may see: a list that is off
    /// the record already.
    ///
    /// # Errors
    /// A list the plugin did not make, or one the call may not change.
    fn find(&self, raw: &str) -> Result<(Uuid, Option<Kept>), String> {
        let id = parse_uuid("list id", raw)?;
        let (made, earlier) = self.record(ROOM_ALREADY, false, |map| {
            let lists: Lists = read_record(map, LISTS_KEY)?;
            let earlier: Vec<Uuid> = read_record(map, COLLECTIONS_KEY)?;
            Ok((lists.get(&id).copied(), earlier.contains(&id)))
        })?;
        let known = made.is_some() || earlier;
        if !known && !self.shows(id)? {
            return Ok((id, None));
        }
        let owner = made.and_then(|made| made.owner);
        match owner {
            Some(owner) => self.access.check_user(&owner.to_string())?,
            None => (self.access)
                .check_permission("manage collections", |p| p.enable_collection_management)?,
        }
        if !known {
            return Err(format!(
                "the list {id} is not owned by this plugin, which may only change those it made"
            ));
        }
        let kind = owner.map_or(BaseItemKind::BoxSet, |_| BaseItemKind::Playlist);
        let kept = async {
            let row = self.cx().library.get_item_by_id(id).await?;
            let Some(row) = row.filter(|row| {
                BaseItemKind::from_stored_type_name(&row.type_) == Some(kind)
                    && made.is_none_or(|made| made.at == created(row))
            }) else {
                return Ok(None);
            };
            if let Some(owner) = owner {
                // The playlists of a deleted user go to somebody else.
                match self.cx().playlists.get_playlist_access(id, owner).await {
                    Ok(access) if access.level == PlaylistAccessLevel::Owner => {}
                    Ok(_) | Err(ServiceError::NotFound(_)) => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
            Ok(Some(Kept { row, owner }))
        };
        let kept = block_on_until(self.cx(), self.access.deadline, kept)?
            .map_err(|e| format!("list lookup failed: {e}"))?;
        if kept.is_some() && owner.is_none() {
            self.access.check_items(&[raw.to_owned()])?;
        }
        if made.is_none() {
            // Or one that no list has: what comes under this id is not it.
            let at = kept.as_ref().map_or(i64::MIN, |kept| created(&kept.row));
            self.record(ROOM_ALREADY, true, |map| {
                let mut lists: Lists = read_record(map, LISTS_KEY)?;
                lists.entry(id).or_insert(Made { at, owner: None });
                put_record(map, LISTS_KEY, &lists)
            })?;
        }
        Ok((id, kept))
    }

    /// Whether the call may see that there is an item `id`.
    fn shows(&self, id: Uuid) -> Result<bool, String> {
        let view = self.access.view(ItemScope::Server)?;
        let library = &self.cx().library;
        let shows = async {
            Ok::<_, ServiceError>(match &view.user {
                Some(user) => !library.get_visible_item_ids(&[id], user).await?.is_empty(),
                None => library.get_item_by_id(id).await?.is_some(),
            })
        };
        block_on_until(self.cx(), self.access.deadline, shows)?
            .map_err(|e| format!("item lookup failed: {e}"))
    }

    /// The list `raw` of this plugin, a playlist or a collection.
    fn list(&self, raw: &str, playlist: bool) -> Result<(Uuid, Kept), String> {
        let (id, kept) = self.find(raw)?;
        let kept = kept.ok_or(GONE)?;
        match (kept.owner.is_some(), playlist) {
            (true, false) => Err(format!("{id} is a playlist")),
            (false, true) => Err(format!("{id} is a collection")),
            _ => Ok((id, kept)),
        }
    }

    /// Executes `create-collection`.
    ///
    /// # Errors
    /// Cap violations, missing state, an uninstalled plugin, or a manager
    /// failure.
    pub fn create_collection(&self, name: &str, item_ids: &[String]) -> Result<String, String> {
        let item_id_list = parse_items(item_ids, COLLECTION_IDS_MAX)?;
        if name.len() > NAME_MAX {
            return Err(format!("the name exceeds {NAME_MAX} bytes"));
        }
        if name.contains(char::is_control) {
            return Err("a collection's name is on one line".to_owned());
        }
        // The manager looks for them once the collection is there, which then
        // stays, and would be nobody's.
        self.check_each(&item_id_list, |_| Ok(()))?;
        let options = CollectionCreationOptions {
            name: name.to_owned(),
            item_id_list,
            ..CollectionCreationOptions::default()
        };
        self.make(None, async {
            let row = self.cx().collections.create_collection(&options).await?;
            Uuid::parse_str(&row.id).map_err(|e| ServiceError::backend(e.to_string()))
        })
    }

    /// Executes `update-collection`.
    ///
    /// # Errors
    /// Cap violations, a collection that is not the plugin's or is gone, or a
    /// manager failure.
    pub fn update_collection(
        &self,
        collection_id: &str,
        add: &[String],
        remove: &[String],
    ) -> Result<(), String> {
        let add = parse_items(add, COLLECTION_IDS_MAX)?;
        let remove = parse_items(remove, COLLECTION_IDS_MAX)?;
        let (id, _) = self.list(collection_id, false)?;
        let collections = &self.cx().collections;
        let change = async {
            if !add.is_empty() {
                collections.add_to_collection(id, &add).await?;
            }
            if !remove.is_empty() {
                collections.remove_from_collection(id, &remove).await?;
            }
            Ok::<_, ServiceError>(())
        };
        (self.cx().handle.block_on(change)).map_err(|e| format!("collection update failed: {e}"))
    }

    /// Executes `update-own-collection`.
    ///
    /// # Errors
    /// A user's web request, a value past its limit, a collection that is not
    /// the plugin's or is gone, or a manager failure.
    pub fn update_own_collection(
        &self,
        collection_id: &str,
        changes: &CollectionChanges,
    ) -> Result<(), String> {
        self.access.check_administrator("edit collections")?;
        if let Some(name) = &changes.name {
            check_name(name)?;
        }
        let sort_name = changes.sort_name.as_deref().map(str::trim);
        if let Some(name) = sort_name.filter(|name| !name.is_empty()) {
            check_name(name)?;
        }
        let overview = changes.overview.as_deref().map(str::trim);
        if overview.is_some_and(|text| text.chars().count() > OVERVIEW_MAX) {
            return Err(format!("the overview exceeds {OVERVIEW_MAX} characters"));
        }
        // A file beside the collection cannot hold the others.
        let bad = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
        if overview.is_some_and(|text| text.contains(bad)) {
            return Err("the overview has a control character in it".to_owned());
        }
        let items = (changes.item_ids.as_deref())
            .map(|ids| parse_items(ids, LIST_ITEMS_MAX))
            .transpose()?;
        let image = (changes.image.as_deref())
            .map(|image| Ok::<_, String>((image, image_type(image)?)))
            .transpose()?;
        let (id, kept) = self.list(collection_id, false)?;
        if let Some((image, _)) = image {
            self.check_image(image)?;
        }
        let text = |text: &str| Some(text.to_owned()).filter(|text| !text.is_empty());
        let edit = |row: &mut BaseItemEntity, locked: &[MetadataField]| {
            let before = row.clone();
            if !row.is_locked {
                if let Some(name) = &changes.name
                    && !locked.contains(&MetadataField::Name)
                {
                    row.name = Some(name.trim().to_owned());
                }
                if let Some(name) = sort_name {
                    row.forced_sort_name = text(name);
                }
                if let Some(overview) = overview
                    && !locked.contains(&MetadataField::Overview)
                {
                    row.overview = text(overview);
                }
            }
            if items.is_some() {
                show_in_order(row);
            }
            (*row != before, ())
        };
        let change = async {
            if let Some(items) = &items {
                self.cx()
                    .collections
                    .set_collection_items(id, items)
                    .await?;
            }
            let held = hold(self.cx(), self.access.deadline, id).await;
            let held = held.ok_or_else(|| ServiceError::backend(OUT_OF_TIME))?;
            if let Some(((), saved)) = edit_item(self.cx(), id, edit).await? {
                saved?;
            }
            // The save of an image holds the item itself.
            drop(held);
            if let Some((image, mime)) = image
                && !kept.row.is_locked
            {
                let save =
                    (self.cx().providers).save_image(id, image, mime, ImageType::Primary, None);
                save.await?;
            }
            Ok::<_, ServiceError>(())
        };
        (self.cx().handle.block_on(change)).map_err(|e| format!("collection update failed: {e}"))
    }

    /// Executes `create-playlist`.
    ///
    /// # Errors
    /// Another user's web request, a value past its limit, an item the owner
    /// may not open, missing state, an uninstalled plugin, or a manager
    /// failure.
    pub fn create_playlist(
        &self,
        owner: &str,
        name: &str,
        item_ids: &[String],
        public: bool,
    ) -> Result<String, String> {
        self.access.check_user(owner)?;
        let owner = parse_uuid("user-id", owner)?;
        check_name(name)?;
        let item_id_list = parse_items(item_ids, LIST_ITEMS_MAX)?;
        user_row(self.cx(), self.access.deadline, owner)?;
        self.check_entries(owner, item_ids, &item_id_list)?;
        let request = PlaylistCreationRequest {
            name: Some(name.trim().to_owned()),
            item_id_list,
            user_id: owner,
            public: Some(public),
            ..PlaylistCreationRequest::default()
        };
        self.make(Some(owner), async {
            let made = self.cx().playlists.create_playlist(&request).await?;
            Uuid::parse_str(&made.id).map_err(|e| ServiceError::backend(e.to_string()))
        })
    }

    /// Executes `update-playlist`.
    ///
    /// # Errors
    /// Another user's web request, a value past its limit, a playlist that is
    /// not the plugin's or is gone, an item its owner may not open, or a
    /// manager failure.
    pub fn update_playlist(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        item_ids: Option<&[String]>,
    ) -> Result<(), String> {
        if let Some(name) = name {
            check_name(name)?;
        }
        let ids = (item_ids.map(|ids| parse_items(ids, LIST_ITEMS_MAX))).transpose()?;
        let (id, kept) = self.list(playlist_id, true)?;
        let owner = kept.owner.ok_or(GONE)?;
        if let (Some(raw), Some(ids)) = (item_ids, &ids) {
            self.check_entries(owner, raw, ids)?;
        }
        if name.is_none() && ids.is_none() {
            return Ok(());
        }
        let request = PlaylistUpdateRequest {
            id,
            user_id: owner,
            name: name.map(|name| name.trim().to_owned()),
            ids,
            ..PlaylistUpdateRequest::default()
        };
        let update = self.cx().playlists.update_playlist(&request);
        (self.cx().handle.block_on(update)).map_err(|e| format!("playlist update failed: {e}"))
    }

    /// Executes `delete-own-list`.
    ///
    /// # Errors
    /// A list that is not the plugin's, or that the call may not delete, or a
    /// manager failure.
    pub fn delete_own_list(&self, list_id: &str) -> Result<(), String> {
        let (id, kept) = self.find(list_id)?;
        if kept.is_some() {
            // As the web client deletes it: with its folder, which holds its
            // poster and its file. Its items are elsewhere.
            let options = DeleteOptions {
                delete_file_location: true,
                ..DeleteOptions::default()
            };
            let delete = self.cx().library.delete_item(id, &options);
            (self.cx().handle.block_on(delete)).map_err(|e| format!("list delete failed: {e}"))?;
        }
        self.record(ROOM_ALREADY, true, |map| {
            let mut lists: Lists = read_record(map, LISTS_KEY)?;
            lists.remove(&id);
            put_record(map, LISTS_KEY, &lists)?;
            let mut earlier: Vec<Uuid> = read_record(map, COLLECTIONS_KEY)?;
            if earlier.contains(&id) {
                earlier.retain(|other| *other != id);
                put_record(map, COLLECTIONS_KEY, &earlier)?;
            }
            Ok(())
        })
    }

    /// Executes `set-own-tags`: how many of `items`, from the first, are done.
    ///
    /// # Errors
    /// A user's web request, a value past its limit, a tag that parental
    /// controls name, missing state, an uninstalled plugin, or a manager
    /// failure.
    pub fn set_own_tags(&self, items: &[ItemTags]) -> Result<u32, String> {
        self.access.check_administrator("edit tags")?;
        if items.len() > TAGGED_ITEMS_MAX {
            return Err(format!("at most {TAGGED_ITEMS_MAX} items per call"));
        }
        let mut wanted = Vec::with_capacity(items.len());
        for item in items {
            wanted.push((
                parse_uuid("item id", &item.item_id)?,
                check_tags(&item.tags)?,
            ));
        }
        let restricted = self.restricted_tags()?;
        if let Some(tag) = (wanted.iter().flat_map(|(_, tags)| tags))
            .find(|tag| restricted.contains(&get_clean_value(tag)))
        {
            return Err(format!("the tag `{tag}` is in a user's parental controls"));
        }
        // Whether there is room for all of it, before any item is tagged. Taking
        // tags away needs none.
        let adds = wanted.iter().any(|(_, tags)| !tags.is_empty());
        let cap = if adds { self.state_cap } else { ROOM_ALREADY };
        let mut own = self.record(cap, false, |map| {
            let own = tags_of(map, &wanted)?;
            let mut all = own.clone();
            for (id, tags) in &wanted {
                let all = all.entry(*id).or_default();
                let new: Vec<_> = tags.iter().filter(|tag| !has(all, tag)).cloned().collect();
                all.extend(new);
            }
            record_tags(map, all)?;
            Ok(own)
        })?;
        // The rest of the call's time is for the record, and for the guest.
        let left = self
            .access
            .deadline
            .saturating_duration_since(Instant::now());
        let stop = Instant::now() + left * 3 / 4;
        let (mut done, mut failed) = (0, None);
        let mut changed = Tags::new();
        for (id, tags) in &wanted {
            if Instant::now() >= stop {
                break;
            }
            let held = self.cx().handle.block_on(hold(self.cx(), stop, *id));
            let Some(_held) = held else { break };
            let before = own.entry(*id).or_default();
            let edit = |row: &mut BaseItemEntity, locked: &[MetadataField]| {
                if row.is_locked || locked.contains(&MetadataField::Tags) {
                    return (false, before.clone());
                }
                let (all, own) = retag(row.tags.as_deref(), before, tags, &restricted);
                let all = Some(all.join("|")).filter(|tags| !tags.is_empty());
                let new = all != row.tags;
                row.tags = all;
                (new, own)
            };
            let edited = edit_item(self.cx(), *id, edit);
            let (after, saved) = match self.cx().handle.block_on(edited) {
                Ok(edited) => edited.unwrap_or((Vec::new(), Ok(()))),
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            };
            if after != *before {
                before.clone_from(&after);
                changed.insert(*id, after);
            }
            // The tags are stored, but not in the item's file.
            if let Err(error) = saved {
                failed = Some(error);
                break;
            }
            done += 1;
        }
        // Only now, so that a server that stops in between leaves tags nobody
        // takes away. One that was taken away is still on the record then, and
        // passes for the plugin's if somebody adds it before the plugin's next
        // call for the item.
        if !changed.is_empty() {
            self.record(cap, true, |map| record_tags(map, changed))?;
        }
        match failed {
            Some(error) => Err(format!("tag update failed: {error}")),
            None => Ok(done),
        }
    }

    /// The tags that decide what some user may see, as they are compared.
    fn restricted_tags(&self) -> Result<HashSet<String>, String> {
        let tags = async {
            let users = &self.cx().users;
            let mut tags = HashSet::new();
            for user in users.get_users().await? {
                let policy = users.get_user_dto(&user, None).await?.policy;
                let policy = policy.ok_or_else(|| ServiceError::backend("a user has no policy"))?;
                let named = policy.allowed_tags.iter().chain(&policy.blocked_tags);
                tags.extend(named.map(|tag| get_clean_value(tag)));
            }
            Ok::<_, ServiceError>(tags)
        };
        block_on_until(self.cx(), self.access.deadline, tags)?
            .map_err(|e| format!("user lookup failed: {e}"))
    }
}

/// Makes clients show the members of the collection `row` in their own order,
/// not by date.
fn show_in_order(row: &mut BaseItemEntity) {
    let data = row.data.as_deref();
    let mut data: serde_json::Map<String, serde_json::Value> = data
        .and_then(|data| serde_json::from_str(data).ok())
        .unwrap_or_default();
    let before = data.insert("DisplayOrder".to_owned(), "Default".into());
    if before.is_some_and(|before| before == "Default") {
        return;
    }
    row.data = Some(serde_json::Value::Object(data).to_string());
}

/// Holds the item `id` for an edit, as a refresh does while it saves. `None`
/// when somebody else still has it at `until`.
async fn hold(cx: &Collaborators, until: Instant, id: Uuid) -> Option<OwnedMutexGuard<()>> {
    let held = tokio::time::timeout_at(until.into(), cx.providers.lock_item_metadata(id));
    held.await.ok()
}

/// Edits the item `id`, which the caller has a [`hold`] on, as the metadata
/// editor does: `edit` changes the row, given the fields that are locked, and
/// says whether there is something to save, with an answer of its own. `None`
/// when there is no such item; otherwise that answer, and whether the item's
/// file and images, which come after the row, were saved too.
async fn edit_item<T>(
    cx: &Collaborators,
    id: Uuid,
    edit: impl FnOnce(&mut BaseItemEntity, &[MetadataField]) -> (bool, T),
) -> Result<Option<(T, Result<(), ServiceError>)>, ServiceError> {
    let Some(mut row) = cx.library.get_item_by_id(id).await? else {
        return Ok(None);
    };
    let locked = cx.library.get_locked_fields_batch(&[id]).await?;
    let locked = locked.get(&id).map_or(&[][..], Vec::as_slice);
    let (changed, answer) = edit(&mut row, locked);
    if !changed {
        return Ok(Some((answer, Ok(()))));
    }
    let too_long = cx.library.texts_too_long(&row, &[], &[]);
    if !too_long.is_empty() {
        let fields = too_long.join(", ");
        return Err(ServiceError::invalid_input(format!(
            "too long for the database to store: {fields}"
        )));
    }
    cx.library
        .update_items(std::slice::from_ref(&row), None)
        .await?;
    let saved = (cx.providers).update_to_repository(id, ItemUpdateType::MetadataEdit);
    let saved = saved.await;
    // For a scan that read the item's file before it was written.
    cx.library.item_edited(id);
    Ok(Some((answer, saved)))
}

/// Whether `tags` has `tag`, whatever its case.
fn has(tags: &[String], tag: &str) -> bool {
    tags.iter().any(|t| equals_ordinal_ignore_case(t, tag))
}

/// The tags `raw`, trimmed and each once.
fn check_tags(raw: &[String]) -> Result<Vec<String>, String> {
    if raw.len() > TAGS_MAX {
        return Err(format!("at most {TAGS_MAX} tags on an item"));
    }
    let mut tags = Vec::with_capacity(raw.len());
    for tag in raw {
        let tag = tag.trim();
        let bad = |c: char| c == '|' || c.is_control();
        if tag.is_empty() || tag.chars().count() > TAG_MAX || tag.contains(bad) {
            return Err(format!(
                "a tag has 1 to {TAG_MAX} characters, on one line and without a `|`"
            ));
        }
        if !has(&tags, tag) {
            tags.push(tag.to_owned());
        }
    }
    Ok(tags)
}

/// An item's `tags` once the plugin that added `own` of them wants `wanted`,
/// and which of them are the plugin's then. A tag in `restricted` stays.
fn retag(
    tags: Option<&str>,
    own: &[String],
    wanted: &[String],
    restricted: &HashSet<String>,
) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::new();
    let mut all: Vec<String> = Vec::new();
    for tag in tags
        .unwrap_or_default()
        .split('|')
        .filter(|t| !t.is_empty())
    {
        if has(own, tag) {
            if !has(wanted, tag) && !restricted.contains(&get_clean_value(tag)) {
                continue;
            }
            kept.push(tag.to_owned());
        }
        all.push(tag.to_owned());
    }
    for tag in wanted {
        if !has(&all, tag) {
            all.push(tag.clone());
            kept.push(tag.clone());
        }
    }
    (all, kept)
}

/// The key of the record that has the tags of the item `id`.
fn tags_key(id: Uuid) -> String {
    format!("{TAGS_KEY}{:02x}", id.as_bytes()[0])
}

/// The plugin's tags on the items of `wanted`.
fn tags_of(map: &StateMap, wanted: &[(Uuid, Vec<String>)]) -> Result<Tags, String> {
    let mut parts: BTreeMap<String, Tags> = BTreeMap::new();
    let mut own = Tags::new();
    for (id, _) in wanted {
        let key = tags_key(*id);
        if !parts.contains_key(&key) {
            parts.insert(key.clone(), read_record(map, &key)?);
        }
        if let Some(tags) = parts[&key].get(id) {
            own.insert(*id, tags.clone());
        }
    }
    Ok(own)
}

/// Records `tags` as the plugin's: none for an item takes it off the record.
fn record_tags(map: &mut StateMap, tags: Tags) -> Result<(), String> {
    let mut parts: BTreeMap<String, Tags> = BTreeMap::new();
    for (id, tags) in tags {
        let key = tags_key(id);
        if !parts.contains_key(&key) {
            parts.insert(key.clone(), read_record(map, &key)?);
        }
        let part = parts.entry(key).or_default();
        if tags.is_empty() {
            part.remove(&id);
        } else {
            part.insert(id, tags);
        }
    }
    for (key, part) in parts {
        if part.is_empty() {
            map.remove(&key);
        } else {
            put_record(map, &key, &part)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(tags: &[&str]) -> Vec<String> {
        tags.iter().map(|&tag| tag.to_owned()).collect()
    }

    #[test]
    fn a_plugin_takes_away_only_the_tags_it_added() {
        let none = HashSet::new();
        let retag = |all: &str, own: &[&str], wanted: &[&str]| {
            super::retag(Some(all), &tags(own), &tags(wanted), &none)
        };
        // Adds what is missing, and records only that.
        let (all, own) = retag("Heist|4K", &[], &["4k", "HDR"]);
        assert_eq!((all, own), (tags(&["Heist", "4K", "HDR"]), tags(&["HDR"])));
        // Takes its own away, and leaves the others.
        let (all, own) = retag("Heist|4K|HDR", &["HDR"], &["Dolby"]);
        assert_eq!(
            (all, own),
            (tags(&["Heist", "4K", "Dolby"]), tags(&["Dolby"]))
        );
        // One of its own that somebody took away is not its own any more.
        let (all, own) = retag("Heist", &["HDR"], &[]);
        assert_eq!((all, own), (tags(&["Heist"]), tags(&[])));
        // One that has come into parental controls stays, and stays its own.
        let kids = HashSet::from(["kids".to_owned()]);
        let (all, own) = super::retag(Some("Kids!|HDR"), &tags(&["Kids!", "HDR"]), &[], &kids);
        assert_eq!((all, own), (tags(&["Kids!"]), tags(&["Kids!"])));
    }

    #[test]
    fn a_tag_is_one_short_line() {
        let ok = check_tags(&tags(&[" 4K ", "4k", "Dolby Vision"])).unwrap();
        assert_eq!(ok, tags(&["4K", "Dolby Vision"]));
        let long = "é".repeat(TAG_MAX + 1);
        for bad in ["", "  ", "a|b", "a\nb", &long] {
            check_tags(&tags(&[bad])).unwrap_err();
        }
        check_tags(&tags(&["é".repeat(TAG_MAX).as_str()])).unwrap();
        check_tags(&vec!["x".to_owned(); TAGS_MAX + 1]).unwrap_err();
    }

    #[test]
    fn the_record_of_the_tags_is_in_parts_and_never_starts_anew() {
        let ids: Vec<Uuid> = (0..=255).map(|n| Uuid::from_u128(n << 120)).collect();
        let mut map = StateMap::new();
        let all = ids.iter().map(|id| (*id, tags(&["4K"]))).collect();
        record_tags(&mut map, all).unwrap();
        assert_eq!(map.len(), 256);
        assert!(map.keys().all(|key| key.starts_with(TAGS_KEY)));
        let wanted = vec![(ids[7], Vec::new()), (Uuid::from_u128(7), Vec::new())];
        let own = tags_of(&map, &wanted).unwrap();
        assert_eq!(own, Tags::from([(ids[7], tags(&["4K"]))]));
        record_tags(&mut map, Tags::from([(ids[7], Vec::new())])).unwrap();
        assert!(!map.contains_key(&tags_key(ids[7])));

        map.insert(tags_key(ids[8]), "not hex".to_owned());
        let wanted = vec![(ids[8], Vec::new())];
        assert!(tags_of(&map, &wanted).unwrap_err().contains("damaged"));
        record_tags(&mut map, Tags::from([(ids[8], tags(&["HDR"]))])).unwrap_err();
    }

    #[test]
    fn a_name_is_one_line_and_an_image_one_of_three_kinds() {
        check_name(&"x".repeat(NAME_MAX)).unwrap();
        for bad in ["", " \t", "a\nb", &"x".repeat(NAME_MAX + 1)] {
            check_name(bad).unwrap_err();
        }
        assert_eq!(image_type(b"\xFF\xD8\xFF\xE0"), Ok("image/jpeg"));
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\n"), Ok("image/png"));
        assert_eq!(image_type(b"RIFF\0\0\0\0WEBP"), Ok("image/webp"));
        image_type(b"GIF89a").unwrap_err();
        image_type(b"<svg/>").unwrap_err();
        let mut large = b"\xFF\xD8\xFF".to_vec();
        large.resize(IMAGE_MAX + 1, 0);
        assert!(image_type(&large).unwrap_err().contains("exceeds"));
    }
}
