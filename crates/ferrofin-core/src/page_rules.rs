//! The in-memory [`PageRuleStore`], what plugins put on item pages, and how
//! the details they hide leave an item's response.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::entities::ImageType;
use ferrofin_model::search::SearchHint;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::page_rules::{
    BadgedItems, HiddenDetails, HiddenItems, IsRunning, ItemLink, PageRuleStore, PageRules,
    badge_image, badges_of, carries_badges, hidden_details, hidden_season_title, hidden_title,
    hide_image, hide_in_chapters, hide_in_sources, hide_in_streams,
};
use ferrofin_traits::plugins::PluginManager;
use uuid::Uuid;

/// Takes the `hidden` details of `item` out of its response. Only here: the
/// server sorts and searches by the stored ones, so the item keeps its place.
pub(crate) fn hide_details(dto: &mut BaseItemDto, item: &BaseItemEntity, hidden: HiddenDetails) {
    if hidden.title {
        let title = hidden_title(item);
        if let Some(sort_name) = &mut dto.sort_name {
            *sort_name = ferrofin_util::sort_name::create_sort_name(&title);
        }
        dto.forced_sort_name = None;
        dto.original_title = None;
        // The season of an episode, whose title may tell as much.
        if let Some(season_name) = &mut dto.season_name {
            *season_name = hidden_season_title(item.parent_index_number);
        }
        // An episode still being recorded is called by its series, and has its
        // own title beside it.
        let by_series = dto.episode_title.is_some() && dto.name == dto.series_name;
        if let Some(episode_title) = &mut dto.episode_title {
            episode_title.clone_from(&title);
        }
        if !by_series {
            dto.name = Some(title);
        }
        // Files and trailers are mostly called like the item.
        dto.path = None;
        if let Some(streams) = &mut dto.media_streams {
            hide_in_streams(streams, item);
        }
        for trailer in dto.remote_trailers.iter_mut().flatten() {
            trailer.name = Some("Trailer".to_owned());
        }
    }
    if let Some(sources) = &mut dto.media_sources {
        hide_in_sources(sources, item, hidden);
    }
    if let Some(chapters) = &mut dto.chapters {
        hide_in_chapters(chapters, hidden);
    }
    if hidden.cast
        && let Some(people) = &mut dto.people
    {
        people.clear();
    }
    if hidden.description {
        dto.overview = None;
        if let Some(taglines) = &mut dto.taglines {
            taglines.clear();
        }
    }
    if hidden.images {
        hide_images(dto, item);
    }
}

/// Marks every picture in the response of `item` as [hidden](hide_image), those
/// it borrows too, but for its series': that one the user picked from a list.
fn hide_images(dto: &mut BaseItemDto, item: &BaseItemEntity) {
    let series = series_of(item);
    let borrowed = [
        (
            dto.parent_primary_image_item_id,
            &mut dto.parent_primary_image_tag,
        ),
        (dto.parent_thumb_item_id, &mut dto.parent_thumb_image_tag),
        (dto.parent_logo_item_id, &mut dto.parent_logo_image_tag),
        (dto.parent_art_item_id, &mut dto.parent_art_image_tag),
    ]
    .into_iter()
    .filter(|(owner, _)| *owner != series)
    .filter_map(|(_, tag)| tag.as_mut());
    let backdrops = if dto.parent_backdrop_item_id == series {
        None
    } else {
        dto.parent_backdrop_image_tags.as_mut()
    };
    let own = dto.image_tags.iter_mut().flat_map(HashMap::values_mut);
    let lists = [
        dto.backdrop_image_tags.as_mut(),
        dto.screenshot_image_tags.as_mut(),
        backdrops,
    ];
    let mut marked = HashMap::new();
    for tag in own
        .chain(borrowed)
        .chain(lists.into_iter().flatten().flatten())
    {
        let plain = tag.clone();
        hide_image(tag);
        marked.insert(plain, tag.clone());
    }
    // They show no more than the blurred picture.
    move_previews(dto, &marked, |_| true);
    // Clients ask for the pictures of the seek bar without a tag.
    if let Some(trickplay) = &mut dto.trickplay {
        trickplay.clear();
    }
}

/// Keeps the previews in `dto` with their pictures, whose tags they are found
/// by, once those of the kinds that `are_marked` are `marked` ones. A poster and
/// a backdrop can have the same tag.
fn move_previews(
    dto: &mut BaseItemDto,
    marked: &HashMap<String, String>,
    are_marked: fn(ImageType) -> bool,
) {
    let all = dto.image_blur_hashes.iter_mut().flatten();
    for (_, previews) in all.filter(|(kind, _)| are_marked(**kind)) {
        for (tag, preview) in std::mem::take(previews) {
            let tag = marked.get(&tag).cloned().unwrap_or(tag);
            previews.insert(tag, preview);
        }
    }
}

/// Marks the posters and thumbnails in `dto` that the badges of `rules` are
/// drawn on, those it borrows too. Not a person's.
pub(crate) fn mark_badges(dto: &mut BaseItemDto, rules: &[Arc<PageRules>]) {
    if rules.iter().all(|rules| rules.badges.is_empty()) || dto.type_ == BaseItemKind::Person {
        return;
    }
    let own = dto.image_tags.iter_mut().flatten();
    let own = own.filter(|(kind, _)| carries_badges(**kind));
    let own = own.map(|(_, tag)| (dto.id, tag));
    let borrowed = [
        (dto.series_id, &mut dto.series_primary_image_tag),
        (dto.series_id, &mut dto.series_thumb_image_tag),
        (dto.album_id, &mut dto.album_primary_image_tag),
        (dto.channel_id, &mut dto.channel_primary_image_tag),
        (
            dto.parent_primary_image_item_id,
            &mut dto.parent_primary_image_tag,
        ),
        (dto.parent_thumb_item_id, &mut dto.parent_thumb_image_tag),
    ];
    let borrowed = borrowed
        .into_iter()
        .filter_map(|(owner, tag)| Some((owner?, tag.as_mut()?)));
    let mut marked = HashMap::new();
    for (owner, tag) in own.chain(borrowed) {
        let badges = badges_of(rules, owner);
        if !badges.is_empty() {
            let plain = tag.clone();
            badge_image(tag, &badges);
            marked.insert(plain, tag.clone());
        }
    }
    move_previews(dto, &marked, carries_badges);
}

/// As [`mark_badges`], for what a search found.
pub(crate) fn mark_hint_badges(hint: &mut SearchHint, rules: &[Arc<PageRules>]) {
    if hint.type_ == BaseItemKind::Person {
        return;
    }
    let thumb_owner = hint.thumb_image_item_id.as_deref();
    let thumb_owner = thumb_owner.and_then(|id| Uuid::parse_str(id).ok());
    for (owner, tag) in [
        (Some(hint.id), &mut hint.primary_image_tag),
        (thumb_owner, &mut hint.thumb_image_tag),
    ] {
        if let (Some(owner), Some(tag)) = (owner, tag) {
            let badges = badges_of(rules, owner);
            if !badges.is_empty() {
                badge_image(tag, &badges);
            }
        }
    }
}

/// As [`hide_images`], for what a search found.
pub(crate) fn hide_hint_images(hint: &mut SearchHint, item: &BaseItemEntity) {
    let series = series_of(item).map(|id| id.simple().to_string());
    for (owner, tag) in [
        (&None, &mut hint.primary_image_tag),
        (&hint.thumb_image_item_id, &mut hint.thumb_image_tag),
        (&hint.backdrop_image_item_id, &mut hint.backdrop_image_tag),
    ] {
        if let Some(tag) = tag
            && (owner.is_none() || *owner != series)
        {
            hide_image(tag);
        }
    }
}

/// The series `item` is in.
fn series_of(item: &BaseItemEntity) -> Option<Uuid> {
    Uuid::parse_str(item.series_id.as_deref()?).ok()
}

/// One plugin's rules, and what tells whether they count.
#[derive(Clone)]
struct Entry {
    plugin: Uuid,
    rules: Arc<PageRules>,
    is_running: IsRunning,
}

/// The [`PageRuleStore`] of the server.
pub struct FerrofinPageRuleStore {
    plugins: Arc<dyn PluginManager>,
    /// Swapped whole on a change, so a page being built keeps the rules it
    /// started with.
    entries: RwLock<Arc<Vec<Entry>>>,
}

impl std::fmt::Debug for FerrofinPageRuleStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinPageRuleStore")
            .finish_non_exhaustive()
    }
}

impl FerrofinPageRuleStore {
    /// An empty store; `plugins` tells which plugins are enabled.
    #[must_use]
    pub fn new(plugins: Arc<dyn PluginManager>) -> Self {
        Self {
            plugins,
            entries: RwLock::default(),
        }
    }

    /// Changes the rules of `plugin`, if it was added.
    fn change_rules(&self, plugin: Uuid, change: impl FnOnce(&mut PageRules)) {
        self.change(|entries| {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.plugin == plugin) {
                change(Arc::make_mut(&mut entry.rules));
            }
        });
    }

    fn change(&self, change: impl FnOnce(&mut Vec<Entry>)) {
        let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let mut changed = entries.as_ref().clone();
        change(&mut changed);
        *entries = Arc::new(changed);
    }
}

#[async_trait]
impl PageRuleStore for FerrofinPageRuleStore {
    fn add_plugin(&self, plugin: Uuid, rules: PageRules, is_running: IsRunning) {
        self.change(|entries| {
            entries.push(Entry {
                plugin,
                rules: Arc::new(rules),
                is_running,
            });
        });
    }

    fn set_item_links(&self, plugin: Uuid, links: Vec<ItemLink>) {
        self.change_rules(plugin, |rules| rules.item_links = links);
    }

    fn set_hidden_items(&self, plugin: Uuid, user: Uuid, items: HiddenItems) {
        self.change_rules(plugin, |rules| {
            if items.is_empty() {
                rules.hidden.remove(&user);
            } else {
                rules.hidden.insert(user, Arc::new(items));
            }
        });
    }

    fn set_badges(&self, plugin: Uuid, badges: BadgedItems) {
        self.change_rules(plugin, |rules| rules.badges = Arc::new(badges));
    }

    fn hidden_from_anyone(
        &self,
        item: &BaseItemEntity,
        owner: Option<&BaseItemEntity>,
    ) -> HiddenDetails {
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let users = entries.iter().flat_map(|entry| entry.rules.hidden.values());
        users
            .map(|rules| hidden_details(rules, item, owner))
            .fold(HiddenDetails::default(), |all, one| all | one)
    }

    async fn in_effect(&self) -> Result<Vec<Arc<PageRules>>, ServiceError> {
        let entries = Arc::clone(&self.entries.read().unwrap_or_else(PoisonError::into_inner));
        let mut rules = Vec::new();
        for entry in entries.iter() {
            let mut of_plugin = Arc::clone(&entry.rules);
            if !(entry.is_running)() {
                // What it hides stays hidden: a crash must not show it. Nor does
                // one make every client load the badged posters again.
                Arc::make_mut(&mut of_plugin).item_links.clear();
            }
            if *of_plugin != PageRules::default()
                && self
                    .plugins
                    .get_plugin(entry.plugin)
                    .await?
                    .is_some_and(|plugin| plugin.enabled)
            {
                rules.push(of_plugin);
            }
        }
        Ok(rules)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::plugins::{PluginDescriptor, RegisteredPlugin};

    use super::*;
    use crate::plugin_manager::FerrofinPluginManager;

    fn rules(name: &str) -> PageRules {
        PageRules {
            item_links: vec![ItemLink {
                name: name.to_owned(),
                item_kinds: Vec::new(),
                provider: "HelloDb".to_owned(),
                template: "https://example.org/{id}".to_owned(),
            }],
            ..PageRules::default()
        }
    }

    /// What `text` badges: the item `id`.
    fn badges(id: u128, text: &str) -> BadgedItems {
        let badge = ferrofin_traits::page_rules::Badge {
            text: text.to_owned(),
            corner: ferrofin_traits::page_rules::BadgeCorner::TopLeft,
        };
        BadgedItems::from([(Uuid::from_u128(id), [badge].into())])
    }

    /// A badged item's poster and thumbnail are marked wherever they are shown,
    /// with the vague preview of each, and nothing else is.
    #[test]
    fn badges_mark_the_poster_and_the_thumbnail_of_their_item() {
        use ferrofin_traits::page_rules::is_badged_image;
        let tag = |tag: &str| Some(tag.to_owned());
        let hashes = ["poster", "series"].map(|tag| (tag.to_owned(), format!("hash of {tag}")));
        let shown = BaseItemDto {
            id: Uuid::from_u128(1),
            type_: BaseItemKind::Episode,
            image_tags: Some(
                [
                    (ImageType::Primary, "poster"),
                    (ImageType::Thumb, "thumb"),
                    (ImageType::Logo, "logo"),
                ]
                .map(|(kind, tag)| (kind, tag.to_owned()))
                .into(),
            ),
            // The same as the poster's: a tag is made of the item and a file's age.
            backdrop_image_tags: Some(vec!["poster".to_owned()]),
            series_id: Some(Uuid::from_u128(2)),
            series_primary_image_tag: tag("series"),
            parent_thumb_item_id: Some(Uuid::from_u128(2)),
            parent_thumb_image_tag: tag("series-thumb"),
            album_id: Some(Uuid::from_u128(3)),
            album_primary_image_tag: tag("album"),
            image_blur_hashes: Some(
                [
                    (ImageType::Primary, hashes.clone().into()),
                    (ImageType::Backdrop, hashes.into()),
                ]
                .into(),
            ),
            ..BaseItemDto::default()
        };
        let plugin = |badges| {
            Arc::new(PageRules {
                badges: Arc::new(badges),
                ..PageRules::default()
            })
        };
        let marked = |rules: &[Arc<PageRules>], shown: &BaseItemDto| {
            let mut dto = shown.clone();
            mark_badges(&mut dto, rules);
            let own = dto.image_tags.clone().unwrap().into_values();
            let all = own
                .chain(dto.backdrop_image_tags.clone().unwrap())
                .chain(dto.series_primary_image_tag.clone())
                .chain(dto.parent_thumb_image_tag.clone())
                .chain(dto.album_primary_image_tag.clone());
            let mut marked: Vec<String> = all.filter(|tag| is_badged_image(tag)).collect();
            marked.sort();
            for tag in &mut marked {
                tag.truncate(tag.find("-badges-").unwrap());
            }
            (dto, marked.join(" "))
        };
        let (dto, tags) = marked(&[plugin(badges(1, "4K"))], &shown);
        assert_eq!(tags, "poster thumb");
        let poster = &dto.image_tags.unwrap()[&ImageType::Primary];
        let previews = dto.image_blur_hashes.unwrap();
        assert!(previews[&ImageType::Backdrop].contains_key("poster"));
        let previews = &previews[&ImageType::Primary];
        assert_eq!(previews.len(), 2);
        assert_eq!(previews[poster], "hash of poster");
        assert_eq!(previews["series"], "hash of series");

        assert_eq!(
            marked(&[plugin(badges(2, "4K"))], &shown).1,
            "series series-thumb"
        );
        assert_eq!(marked(&[plugin(badges(3, "4K"))], &shown).1, "album");
        assert_eq!(marked(&[plugin(badges(4, "4K"))], &shown).0, shown);
        let person = BaseItemDto {
            type_: BaseItemKind::Person,
            ..shown
        };
        assert_eq!(marked(&[plugin(badges(1, "4K"))], &person).0, person);
    }

    #[tokio::test]
    async fn only_plugins_that_are_on_and_running_have_rules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ids = [1, 2, 3].map(Uuid::from_u128);
        // The third is not installed, as a plugin is not once it was removed.
        let installed = ids[..2].iter().map(|&id| {
            let descriptor = PluginDescriptor {
                id,
                enabled: true,
                ..PluginDescriptor::default()
            };
            RegisteredPlugin::new(descriptor, None)
        });
        let plugins: Arc<dyn PluginManager> = Arc::new(FerrofinPluginManager::new(
            installed.collect(),
            dir.path().to_path_buf(),
        ));
        let store = FerrofinPageRuleStore::new(Arc::clone(&plugins));
        let names = async || -> Vec<String> {
            let rules = store.in_effect().await.expect("the rules");
            let links = rules.iter().flat_map(|rules| &rules.item_links);
            links.map(|link| link.name.clone()).collect()
        };
        assert!(names().await.is_empty(), "no plugin");

        let running = Arc::new(AtomicBool::new(true));
        store.add_plugin(ids[0], rules("One"), {
            let running = Arc::clone(&running);
            Arc::new(move || running.load(Ordering::Relaxed))
        });
        store.add_plugin(ids[1], PageRules::default(), Arc::new(|| true));
        store.add_plugin(ids[2], rules("Removed"), Arc::new(|| true));
        assert_eq!(names().await, ["One"]);
        store.set_item_links(ids[1], rules("Two").item_links);
        assert_eq!(names().await, ["One", "Two"]);

        plugins.disable_plugin(ids[0]).await.expect("disabled");
        assert_eq!(names().await, ["Two"]);
        plugins.enable_plugin(ids[0]).await.expect("enabled");
        assert_eq!(names().await, ["One", "Two"]);

        // What it hides and what it links do not replace each other.
        let user = Uuid::from_u128(9);
        let film = BaseItemEntity {
            id: Uuid::from_u128(10).to_string().to_uppercase(),
            type_: BaseItemKind::Movie.stored_type_name().unwrap().to_owned(),
            ..BaseItemEntity::default()
        };
        let title = HiddenDetails {
            title: true,
            ..HiddenDetails::default()
        };
        let hide = |hidden| HiddenItems::from([(Uuid::from_u128(10), hidden)]);
        let hidden = async || -> Vec<HiddenDetails> {
            let rules = store.in_effect().await.expect("the rules");
            let of_user = rules.iter().filter_map(|rules| rules.hidden.get(&user));
            of_user
                .map(|rules| hidden_details(rules, &film, None))
                .collect()
        };
        assert!(store.hidden_from_anyone(&film, None).is_empty());
        store.set_hidden_items(ids[0], user, hide(title));
        assert_eq!(names().await, ["One", "Two"]);
        store.set_item_links(ids[0], rules("Three").item_links);
        assert_eq!(names().await, ["Three", "Two"]);
        assert_eq!(hidden().await, [title]);

        store.set_badges(ids[0], badges(10, "4K"));
        let badged = async || {
            let rules = store.in_effect().await.expect("the rules");
            badges_of(&rules, Uuid::from_u128(10)).len()
        };
        assert_eq!((badged().await, hidden().await), (1, vec![title]));

        running.store(false, Ordering::Relaxed);
        assert_eq!(names().await, ["Two"], "the first failed for good");
        assert_eq!(hidden().await, [title], "which shows nothing");
        assert_eq!(badged().await, 1, "and draws no poster anew");

        // Off, it hides nothing; what was loaded before is still not saved.
        plugins.disable_plugin(ids[0]).await.expect("disabled");
        assert_eq!(hidden().await, []);
        assert_eq!(badged().await, 0);
        assert_eq!(store.hidden_from_anyone(&film, None), title);
        store.set_hidden_items(ids[0], user, HiddenItems::new());
        assert!(store.hidden_from_anyone(&film, None).is_empty());
    }
}
