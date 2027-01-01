//! What plugins put on item pages and hide there: rules they hand over ahead of
//! time and the server applies itself, so no plugin code runs because somebody
//! browses.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::MediaSourceInfo;
use ferrofin_model::entities::MediaStreamType;
use ferrofin_model::entities_media::{ChapterInfo, MediaStream};
use ferrofin_model::media_info::MediaProtocol;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ServiceError;

/// The place in an [`ItemLink::template`] an item's id goes into.
pub const ID_SLOT: &str = "{id}";

/// A link a plugin puts on item pages, beside those to TheMovieDb and the
/// others (what a plugin's `IExternalUrlProvider` is upstream).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemLink {
    /// What the link is called.
    pub name: String,
    /// The kinds of item it is for; empty for every kind.
    pub item_kinds: Vec<BaseItemKind>,
    /// The provider id it is made of; an item without one has no link.
    pub provider: String,
    /// The address, with [`ID_SLOT`] where the id goes.
    pub template: String,
}

/// What of an item a user does not want to see before they watched it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)] // one per part that can be hidden
pub struct HiddenDetails {
    /// Its title, with the original and the sort title, and the names of its
    /// files. A search does not find it by them.
    pub title: bool,
    /// Its description and tagline.
    pub description: bool,
    /// Who is in it and made it.
    pub cast: bool,
    /// The names of its chapters.
    pub chapters: bool,
    /// Its pictures, those of its chapters too, which are blurred.
    pub images: bool,
}

impl HiddenDetails {
    /// Whether nothing is hidden.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

impl std::ops::BitOr for HiddenDetails {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self {
            title: self.title || other.title,
            description: self.description || other.description,
            cast: self.cast || other.cast,
            chapters: self.chapters || other.chapters,
            images: self.images || other.images,
        }
    }
}

/// What the tag of a hidden picture ends with.
const HIDDEN_IMAGE: &str = "-blurred";

/// Marks `tag`, that of a picture in an answer, as one hidden from the user the
/// answer is for. A client sends the tag back when it loads the picture, and is
/// given a blurred one ([`is_hidden_image`]).
pub fn hide_image(tag: &mut String) {
    tag.push_str(HIDDEN_IMAGE);
}

/// Whether `tag`, which a picture was asked for with, was
/// [marked](hide_image). Only how the tag ends counts: a picture is drawn
/// blurred in one way, whatever else it says.
#[must_use]
pub fn is_hidden_image(tag: &str) -> bool {
    tag.ends_with(HIDDEN_IMAGE)
}

/// What one user wants hidden, by the id of the movie, episode, season or
/// series it is hidden of.
pub type HiddenItems = HashMap<Uuid, HiddenDetails>;

/// What `rules` hide of `item`: those on a movie or an episode itself, or on
/// the video it is another version of, and those on the season and the series
/// it is in. A season or series named by a rule is what the user picked from a
/// list, so the rule hides what is in it and not itself.
///
/// `owner` is the row of what `item` [belongs to](belongs_to), if it does: what
/// is hidden of that is hidden of `item`, which is in the season or the series
/// it is an extra of.
#[must_use]
pub fn hidden_details(
    rules: &HiddenItems,
    item: &BaseItemEntity,
    owner: Option<&BaseItemEntity>,
) -> HiddenDetails {
    let is_extra = owner.is_some();
    let item = owner.unwrap_or(item);
    let (id, version_of) = (Some(&item.id), item.primary_version_id.as_ref());
    let (season, series) = (item.season_id.as_ref(), item.series_id.as_ref());
    let covering = match BaseItemKind::from_stored_type_name(&item.type_) {
        Some(BaseItemKind::Movie) => [id, version_of, None, None],
        Some(BaseItemKind::Episode) => [id, version_of, season, series],
        Some(BaseItemKind::Season) => [series, id.filter(|_| is_extra), None, None],
        Some(BaseItemKind::Series) => [id.filter(|_| is_extra), None, None, None],
        _ => return HiddenDetails::default(),
    };
    covering
        .into_iter()
        .flatten()
        .filter_map(|id| rules.get(&Uuid::parse_str(id).ok()?))
        .fold(HiddenDetails::default(), |all, one| all | *one)
}

/// The film, episode or other item that `item` belongs to, as an extra, a
/// trailer or a further part of it. Another version of a film or an episode
/// goes by its own row.
#[must_use]
pub fn belongs_to(item: &BaseItemEntity) -> Option<Uuid> {
    match BaseItemKind::from_stored_type_name(&item.type_) {
        Some(BaseItemKind::Movie | BaseItemKind::Episode | BaseItemKind::Season) => None,
        _ => Uuid::parse_str(item.owner_id.as_ref()?).ok(),
    }
}

/// What a client shows for the hidden title of `item`: "Episode 5", "Movie".
#[must_use]
pub fn hidden_title(item: &BaseItemEntity) -> String {
    match BaseItemKind::from_stored_type_name(&item.type_) {
        Some(BaseItemKind::Episode) => numbered("Episode", item.index_number),
        Some(BaseItemKind::Season) => hidden_season_title(item.index_number),
        Some(BaseItemKind::Movie) => "Movie".to_owned(),
        Some(BaseItemKind::Trailer) => "Trailer".to_owned(),
        _ => "Video".to_owned(),
    }
}

/// What a client shows for the hidden title of the season `number`.
#[must_use]
pub fn hidden_season_title(number: Option<i64>) -> String {
    match number {
        Some(0) => "Specials".to_owned(),
        number => numbered("Season", number),
    }
}

fn numbered(what: &str, number: Option<i64>) -> String {
    number.map_or_else(|| what.to_owned(), |number| format!("{what} {number}"))
}

/// Takes what is `hidden` of `item` out of the files it plays from. What a
/// client picks and plays one by stays: its id, container and streams, and the
/// address of one that is no file.
pub fn hide_in_sources(
    sources: &mut [MediaSourceInfo],
    item: &BaseItemEntity,
    hidden: HiddenDetails,
) {
    for (number, source) in (1..).zip(sources) {
        hide_in_chapters(&mut source.chapters, hidden);
        if hidden.title {
            // The versions of a film are still told apart.
            let resolution = source.video_stream();
            let resolution = resolution.and_then(MediaStream::get_resolution_text);
            let resolution = resolution.map_or_default(|text| format!(" ({text})"));
            source.name = Some(format!("Version {number}{resolution}"));
            if source.protocol == MediaProtocol::File {
                // As a tuner's address is withheld from a user.
                source.path = Some(String::new());
            }
            for attachment in &mut source.media_attachments {
                attachment.file_name.take_if(|name| tells_title(name, item));
            }
            hide_in_streams(&mut source.media_streams, item);
        }
    }
}

/// Takes the hidden title of `item` out of its streams.
pub fn hide_in_streams(streams: &mut [MediaStream], item: &BaseItemEntity) {
    for stream in streams {
        // A subtitle file is called like the video beside it.
        stream.path = None;
        // Nobody picks the video stream by its title, which is often that of
        // the whole file; the others are "Commentary" or "Signs".
        let hidden = stream.title.take_if(|title| {
            stream.stream_type == MediaStreamType::Video || tells_title(title, item)
        });
        if hidden.is_some() {
            stream.display_title = stream.display_title();
        }
    }
}

/// Takes what is `hidden` out of the chapters of an item.
pub fn hide_in_chapters(chapters: &mut [ChapterInfo], hidden: HiddenDetails) {
    for (number, chapter) in (1..).zip(chapters) {
        if hidden.chapters {
            chapter.name = Some(format!("Chapter {number}"));
        }
        if hidden.title {
            // The picture may be a file beside the video.
            chapter.image_path = None;
        }
        if hidden.images
            && let Some(tag) = &mut chapter.image_tag
        {
            hide_image(tag);
        }
    }
}

/// Whether `text` has a title of `item` in it. Any may of an extra: its own is
/// not that of the film it is of.
fn tells_title(text: &str, item: &BaseItemEntity) -> bool {
    if belongs_to(item).is_some() {
        return true;
    }
    let text = text.to_lowercase();
    let titles = [&item.name, &item.original_title].into_iter().flatten();
    titles
        .filter(|title| !title.trim().is_empty())
        .any(|title| text.contains(&title.to_lowercase()))
}

/// Everything one plugin does to item pages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageRules {
    /// The links it puts there; of those with one name, an item gets the first
    /// it has the id for.
    pub item_links: Vec<ItemLink>,
    /// What it hides from each user, by the user's id.
    pub hidden: HashMap<Uuid, Arc<HiddenItems>>,
}

/// Whether a plugin still runs: `false` once it failed for good.
pub type IsRunning = Arc<dyn Fn() -> bool + Send + Sync>;

/// The page rules of every plugin, kept in memory. Saving them, and checking
/// what a plugin hands over, is the plugin host's.
#[async_trait]
pub trait PageRuleStore: Send + Sync {
    /// Adds `plugin` with the `rules` saved for it. Once per plugin, at start.
    fn add_plugin(&self, plugin: Uuid, rules: PageRules, is_running: IsRunning);

    /// Replaces the links of `plugin`, which was [added](Self::add_plugin).
    fn set_item_links(&self, plugin: Uuid, links: Vec<ItemLink>);

    /// Replaces what `plugin`, which was [added](Self::add_plugin), hides from
    /// `user`.
    fn set_hidden_items(&self, plugin: Uuid, user: Uuid, items: HiddenItems);

    /// What of `item` any plugin hides from anyone, whether they watched it or
    /// not. A plugin that is off counts too: somebody may have opened the
    /// item for editing while it was on, with the hidden text left out.
    /// `owner` is as for [`hidden_details`].
    fn hidden_from_anyone(
        &self,
        item: &BaseItemEntity,
        owner: Option<&BaseItemEntity>,
    ) -> HiddenDetails;

    /// The rules of the plugins that are installed and enabled, in
    /// the order the plugins were added.
    ///
    /// # Errors
    /// The plugins' enabled flags could not be read.
    async fn in_effect(&self) -> Result<Vec<Arc<PageRules>>, ServiceError>;
}

/// Compile-time guarantee that the trait stays usable as `Arc<dyn PageRuleStore>`.
fn _assert_object_safe(_: &dyn PageRuleStore) {}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: HiddenDetails = HiddenDetails {
        title: false,
        description: false,
        cast: false,
        chapters: false,
        images: false,
    };
    const TITLE: HiddenDetails = HiddenDetails {
        title: true,
        ..NONE
    };
    const DESCRIPTION: HiddenDetails = HiddenDetails {
        description: true,
        ..NONE
    };

    fn row(id: u128, kind: BaseItemKind) -> BaseItemEntity {
        BaseItemEntity {
            // As it is stored.
            id: Uuid::from_u128(id).to_string().to_uppercase(),
            type_: kind.stored_type_name().expect("a stored kind").to_owned(),
            index_number: Some(5),
            ..BaseItemEntity::default()
        }
    }

    #[test]
    fn a_rule_covers_an_item_its_versions_and_what_is_below_it() {
        let above = |id: u128| Some(Uuid::from_u128(id).to_string().to_uppercase());
        let movie = row(1, BaseItemKind::Movie);
        let version = BaseItemEntity {
            primary_version_id: above(1),
            ..row(2, BaseItemKind::Movie)
        };
        let series = row(3, BaseItemKind::Series);
        let season = BaseItemEntity {
            series_id: above(3),
            ..row(4, BaseItemKind::Season)
        };
        let episode = BaseItemEntity {
            series_id: above(3),
            season_id: above(4),
            ..row(5, BaseItemKind::Episode)
        };
        let set = row(6, BaseItemKind::BoxSet);
        let covered = |rule: u128| {
            let rules = HiddenItems::from([(Uuid::from_u128(rule), TITLE)]);
            [&movie, &version, &series, &season, &episode, &set]
                .map(|item| hidden_details(&rules, item, None) == TITLE)
        };
        assert_eq!(covered(1), [true, true, false, false, false, false]);
        assert_eq!(covered(2), [false, true, false, false, false, false]);
        assert_eq!(covered(3), [false, false, false, true, true, false]);
        assert_eq!(covered(4), [false, false, false, false, true, false]);
        assert_eq!(covered(5), [false, false, false, false, true, false]);
        assert_eq!(covered(6), [false; 6]);

        // What the rules above an episode hide adds up, and an extra is in the
        // season or the series it is of.
        let chapters = HiddenDetails {
            chapters: true,
            ..NONE
        };
        let rules = HiddenItems::from([
            (Uuid::from_u128(3), DESCRIPTION),
            (Uuid::from_u128(4), chapters),
            (Uuid::from_u128(5), TITLE),
        ]);
        let hidden = |item, owner| hidden_details(&rules, item, owner);
        let extra = row(7, BaseItemKind::Video);
        for (item, of_it, of_its_extra) in [
            (&series, NONE, DESCRIPTION),
            (&season, DESCRIPTION, DESCRIPTION | chapters),
            (
                &episode,
                TITLE | DESCRIPTION | chapters,
                TITLE | DESCRIPTION | chapters,
            ),
        ] {
            assert_eq!(hidden(item, None), of_it);
            assert_eq!(hidden(&extra, Some(item)), of_its_extra);
        }
        assert_eq!(hidden(&extra, None), NONE);
    }

    #[test]
    fn a_hidden_title_is_the_kind_and_the_number() {
        let unnumbered = BaseItemEntity {
            index_number: None,
            ..row(1, BaseItemKind::Episode)
        };
        let specials = BaseItemEntity {
            index_number: Some(0),
            ..row(1, BaseItemKind::Season)
        };
        let titles = [
            row(1, BaseItemKind::Trailer),
            row(1, BaseItemKind::Video),
            row(1, BaseItemKind::Movie),
            row(1, BaseItemKind::Season),
            row(1, BaseItemKind::Episode),
            unnumbered,
            specials,
        ];
        assert_eq!(
            titles.each_ref().map(hidden_title),
            [
                "Trailer",
                "Video",
                "Movie",
                "Season 5",
                "Episode 5",
                "Episode",
                "Specials"
            ]
        );
    }

    #[test]
    fn an_extra_goes_by_the_film_it_is_of_and_a_version_by_itself() {
        let owned = |kind| BaseItemEntity {
            owner_id: Some(Uuid::from_u128(1).to_string().to_uppercase()),
            ..row(2, kind)
        };
        let film = Some(Uuid::from_u128(1));
        assert_eq!(belongs_to(&owned(BaseItemKind::Trailer)), film);
        assert_eq!(belongs_to(&owned(BaseItemKind::Video)), film);
        assert_eq!(belongs_to(&owned(BaseItemKind::Movie)), None);
        assert_eq!(belongs_to(&row(2, BaseItemKind::Video)), None);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_files_names_are_hidden_and_what_it_plays_by_is_not() {
        let item = BaseItemEntity {
            name: Some("Sour Secret".to_owned()),
            original_title: Some("Hemlig".to_owned()),
            ..row(5, BaseItemKind::Episode)
        };
        let stream = |stream_type, title: Option<&str>| MediaStream {
            stream_type,
            codec: Some("h264".to_owned()),
            title: title.map(str::to_owned),
            display_title: title.map(str::to_owned),
            path: Some("/shows/Sour Secret.srt".to_owned()),
            ..MediaStream::default()
        };
        let chapter = ChapterInfo {
            name: Some("The Butler Did It".to_owned()),
            image_path: Some("/shows/Sour Secret-chapter.jpg".to_owned()),
            image_tag: Some("c1".to_owned()),
            ..ChapterInfo::default()
        };
        let attachment = |name: &str| ferrofin_model::entities_media::MediaAttachment {
            file_name: Some(name.to_owned()),
            ..Default::default()
        };
        let source = |protocol, width: Option<i32>| MediaSourceInfo {
            id: Some("5".to_owned()),
            name: Some("S01E05 Sour Secret".to_owned()),
            path: Some("/shows/Sour Secret.mkv".to_owned()),
            protocol,
            container: Some("mkv".to_owned()),
            media_streams: vec![
                MediaStream {
                    width,
                    height: width.map(|width| width * 9 / 16),
                    ..stream(MediaStreamType::Video, Some("S01E05"))
                },
                stream(MediaStreamType::Audio, Some("About SOUR SECRET")),
                stream(MediaStreamType::Audio, Some("hemlig (commentary)")),
                stream(MediaStreamType::Audio, Some("Commentary")),
                stream(MediaStreamType::Subtitle, None),
            ],
            media_attachments: vec![attachment("Sour Secret.jpg"), attachment("Arial.ttf")],
            chapters: vec![chapter.clone(), chapter.clone()],
            ..MediaSourceInfo::default()
        };
        let stored = [
            source(MediaProtocol::File, Some(1920)),
            source(MediaProtocol::Http, None),
        ];
        let hide = |hidden| {
            let mut sources = stored.clone();
            hide_in_sources(&mut sources, &item, hidden);
            sources
        };
        // Neither of these is in a file's names.
        let (description, cast) = (DESCRIPTION, HiddenDetails { cast: true, ..NONE });
        assert_eq!(hide(description | cast), stored);

        let chapters = HiddenDetails {
            chapters: true,
            ..NONE
        };
        let [file, _] = hide(chapters);
        let names = |source: &MediaSourceInfo| -> Vec<Option<String>> {
            let chapters = source.chapters.iter();
            chapters.map(|chapter| chapter.name.clone()).collect()
        };
        assert_eq!(
            names(&file),
            ["Chapter 1", "Chapter 2"].map(|name| Some(name.to_owned()))
        );
        assert_eq!(file.chapters[0].image_path, chapter.image_path);
        assert_eq!(file.chapters[0].image_tag, chapter.image_tag);
        assert_eq!(file.name, stored[0].name);

        // Of a file only the pictures of its chapters are hidden: marked, and
        // not taken away.
        let images = HiddenDetails {
            images: true,
            ..NONE
        };
        let [file, _] = hide(images);
        let tag = file.chapters[0].image_tag.as_deref().unwrap();
        assert!(is_hidden_image(tag) && tag.starts_with("c1"), "{tag}");
        assert!(!is_hidden_image("c1") && !is_hidden_image(""));
        let shown = MediaSourceInfo {
            chapters: stored[0].chapters.clone(),
            ..file
        };
        assert_eq!(shown, stored[0]);

        let [file, remote] = hide(TITLE);
        assert_eq!(file.name.as_deref(), Some("Version 1 (1080p)"));
        assert_eq!(file.path.as_deref(), Some(""));
        assert_eq!(remote.name.as_deref(), Some("Version 2"));
        assert_eq!(remote.path, stored[1].path, "a client plays this address");
        assert_eq!(names(&file), names(&stored[0]));
        assert_eq!(file.chapters[0].image_path, None);
        let titles: Vec<_> = file
            .media_streams
            .iter()
            .map(|s| s.title.as_deref())
            .collect();
        assert_eq!(titles, [None, None, None, Some("Commentary"), None]);
        let shown = file
            .media_streams
            .iter()
            .map(|s| s.display_title.as_deref());
        assert_eq!(
            shown.collect::<Vec<_>>(),
            [
                Some("1080p H264 SDR"),
                Some("H264"),
                Some("H264"),
                Some("Commentary"),
                None
            ]
        );
        let files: Vec<_> = file
            .media_attachments
            .iter()
            .map(|a| a.file_name.as_deref())
            .collect();
        assert_eq!(files, [None, Some("Arial.ttf")]);
        // A trailer's tracks may be called like the film, whose title is not here.
        let trailer = BaseItemEntity {
            owner_id: Some(Uuid::from_u128(1).to_string()),
            ..row(1, BaseItemKind::Trailer)
        };
        let mut streams = stored[0].media_streams.clone();
        hide_in_streams(&mut streams, &trailer);
        assert!(streams.iter().all(|stream| stream.title.is_none()));
        assert!(
            file.media_streams
                .iter()
                .all(|stream| stream.path.is_none())
        );
        let played_by = |source: &MediaSourceInfo| {
            let streams = source
                .media_streams
                .iter()
                .map(|s| (s.index, s.codec.clone()));
            (
                source.id.clone(),
                source.container.clone(),
                streams.collect::<Vec<_>>(),
            )
        };
        assert_eq!(played_by(&file), played_by(&stored[0]));
    }
}
