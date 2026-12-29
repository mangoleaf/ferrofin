// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The data one item offers the rules: upstream's `Operand` (and the
//! `CategorizedPeople` and `AncestorValues` it is filled from).
//!
//! The factory ([`super::factory`]) fills an operand with only the groups a
//! list's rules need; every other field keeps the default below, which is
//! the value upstream's `GetMediaType` resets it to.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// The playback status of an item never played, and of every item a list's
/// rules do not read user data for.
pub const UNPLAYED: &str = "Unplayed";
/// The playback status of a partly watched item.
pub const IN_PROGRESS: &str = "InProgress";
/// The playback status of a watched item.
pub const PLAYED: &str = "Played";

/// The people credited on an item, by role: upstream's
/// `RefreshQueueService.CategorizedPeople`.
///
/// Each list keeps the credit order and holds a name once; `actor_roles` is
/// de-duplicated without regard to case and `all_people` holds every
/// credited name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(missing_docs)] // one list per Jellyfin `PersonKind`, named after it
pub struct CategorizedPeople {
    /// Every credited name, whatever the role.
    pub all_people: Vec<String>,
    pub actors: Vec<String>,
    /// The character names of the actors and guest stars ("Jake Sully").
    pub actor_roles: Vec<String>,
    pub directors: Vec<String>,
    pub composers: Vec<String>,
    pub writers: Vec<String>,
    pub guest_stars: Vec<String>,
    pub producers: Vec<String>,
    pub conductors: Vec<String>,
    pub lyricists: Vec<String>,
    pub arrangers: Vec<String>,
    pub sound_engineers: Vec<String>,
    pub mixers: Vec<String>,
    pub remixers: Vec<String>,
    pub creators: Vec<String>,
    /// The `Artist` person role (not the music `Artists` field).
    pub person_artists: Vec<String>,
    /// The `AlbumArtist` person role (not the music `AlbumArtists` field).
    pub person_album_artists: Vec<String>,
    pub authors: Vec<String>,
    pub illustrators: Vec<String>,
    pub pencilers: Vec<String>,
    pub inkers: Vec<String>,
    pub colorists: Vec<String>,
    pub letterers: Vec<String>,
    pub cover_artists: Vec<String>,
    pub editors: Vec<String>,
    pub translators: Vec<String>,
}

/// The tags, studios and genres one node of the item tree inherits from its
/// ancestors (season, series, album, artist, folder, library): upstream's
/// `AncestorValues`.
///
/// Immutable and shared: the walk's memo hands one instance to every item
/// below the same container, so the lists are `Arc<[String]>`. None is ever
/// absent: an empty list and a missing one differ for `MatchRegex`, which
/// tests the pattern against the empty string when the list is empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AncestorValues {
    /// The inherited tags.
    pub tags: Arc<[String]>,
    /// The inherited studios.
    pub studios: Arc<[String]>,
    /// The inherited genres.
    pub genres: Arc<[String]>,
    /// The share of [`Self::genres`] that comes from music albums, for the
    /// "only album genres" option.
    pub album_genres: Arc<[String]>,
}

/// What one ancestor contributes to [`AncestorValues::union`].
#[derive(Debug, Clone, Copy)]
pub struct NodeValues<'a> {
    /// The node's own tags.
    pub tags: &'a [String],
    /// The node's own studios.
    pub studios: &'a [String],
    /// The node's own genres.
    pub genres: &'a [String],
    /// Whether the node is a music album.
    pub is_music_album: bool,
}

impl AncestorValues {
    /// The shared "nothing inherited" instance.
    #[must_use]
    pub fn empty() -> Arc<Self> {
        static EMPTY: OnceLock<Arc<AncestorValues>> = OnceLock::new();
        Arc::clone(EMPTY.get_or_init(|| {
            Arc::new(Self {
                tags: Arc::from([]),
                studios: Arc::from([]),
                genres: Arc::from([]),
                album_genres: Arc::from([]),
            })
        }))
    }

    /// These values plus the node's own, de-duplicated ordinally (so case
    /// survives for `MatchRegex`, which is case-sensitive). Returns `self`
    /// unchanged when the node contributes nothing, so a chain of value-less
    /// folders allocates nothing.
    #[must_use]
    pub fn union(self: &Arc<Self>, node: NodeValues<'_>) -> Arc<Self> {
        let has_tags = !node.tags.is_empty();
        let has_studios = !node.studios.is_empty();
        let has_genres = !node.genres.is_empty();
        if !has_tags && !has_studios && !has_genres {
            return Arc::clone(self);
        }
        let pick = |existing: &Arc<[String]>, additions: &[String], add: bool| {
            if add {
                combine(existing, additions)
            } else {
                Arc::clone(existing)
            }
        };
        Arc::new(Self {
            tags: pick(&self.tags, node.tags, has_tags),
            studios: pick(&self.studios, node.studios, has_studios),
            genres: pick(&self.genres, node.genres, has_genres),
            album_genres: pick(
                &self.album_genres,
                node.genres,
                has_genres && node.is_music_album,
            ),
        })
    }
}

/// `existing` then `additions`, each value once (ordinal comparison).
fn combine(existing: &[String], additions: &[String]) -> Arc<[String]> {
    let mut seen = std::collections::HashSet::with_capacity(existing.len() + additions.len());
    existing
        .iter()
        .chain(additions)
        .filter(|value| seen.insert(value.as_str()))
        .cloned()
        .collect()
}

/// One item as the rules see it: upstream's `Operand`.
///
/// Dates are Unix seconds (`0` when absent); the per-user maps are keyed by
/// the user id in its 32-digit form (`Guid.ToString("N")`), the form a list's
/// `UserPlaylists` and a rule's `UserId` carry.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)] // each field is the upstream property of the same name
pub struct Operand {
    pub name: String,
    pub community_rating: f32,
    pub critic_rating: f32,
    pub genres: Vec<String>,
    pub folder_path: String,
    pub file_name: String,
    pub production_year: i32,
    /// `None` when the item has no such number (only episodes, seasons and
    /// audio tracks carry them); season 0 is Specials, so 0 cannot stand in
    /// for "none".
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub track_number: Option<i32>,
    pub disc_number: Option<i32>,
    pub studios: Vec<String>,
    pub media_type: String,
    pub item_type: String,
    pub extra_type: String,
    pub album: String,
    pub overview: String,
    pub date_created: f64,
    pub date_last_refreshed: f64,
    pub date_last_saved: f64,
    pub date_modified: f64,
    pub release_date: f64,
    pub tags: Vec<String>,
    /// The ancestors' tags ([`AncestorValues::tags`]).
    pub parent_tags: Arc<[String]>,
    pub parent_studios: Arc<[String]>,
    pub parent_genres: Arc<[String]>,
    /// The music-album ancestors' share of [`Self::parent_genres`].
    pub parent_album_genres: Arc<[String]>,
    pub runtime_minutes: f64,
    pub official_rating: String,
    pub audio_languages: Vec<String>,
    pub default_audio_languages: Vec<String>,
    /// The credited people by role.
    pub people: CategorizedPeople,
    pub imdb_id: String,
    pub tmdb_id: String,
    pub tvdb_id: String,
    pub artists: Vec<String>,
    pub album_artists: Vec<String>,
    /// In kbps.
    pub audio_bitrate: i32,
    /// In Hz.
    pub audio_sample_rate: i32,
    /// In bits.
    pub audio_bit_depth: i32,
    pub audio_codec: String,
    pub audio_profile: String,
    pub audio_channels: i32,
    /// `480p`, `720p`, `1080p`, `1440p`, `4K` or `8K`.
    pub resolution: String,
    /// Jellyfin's stored display ratio (`16:9`, `2.35:1`).
    pub aspect_ratio: String,
    pub framerate: Option<f32>,
    pub video_codec: String,
    pub video_profile: String,
    pub video_range: String,
    pub video_range_type: String,
    pub is_3d: bool,
    /// The names of the collections the item is in.
    pub collections: Vec<String>,
    /// The names of the playlists the item is in.
    pub playlists: Vec<String>,
    /// The URLs of the external lists the item appears in.
    pub external_list: Vec<String>,
    pub series_name: String,
    pub series_status: String,
    pub production_locations: Vec<String>,
    /// The libraries' names joined with `"; "`.
    pub library_name: String,
    pub library_names: Arc<[String]>,
    pub custom_rating: String,
    pub subtitle_languages: Vec<String>,
    pub last_episode_air_date: f64,
    pub playback_status_by_user: HashMap<String, String>,
    pub play_count_by_user: HashMap<String, i32>,
    pub rating_by_user: HashMap<String, f64>,
    pub is_favorite_by_user: HashMap<String, bool>,
    pub parent_is_favorite_by_user: HashMap<String, bool>,
    pub next_unwatched_by_user: HashMap<String, bool>,
    pub last_played_date_by_user: HashMap<String, f64>,
    /// Set when a list has `SimilarTo` rules.
    pub similarity_score: Option<f32>,
}

impl Operand {
    /// An operand named `name`, every other field at its default.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        let empty: Arc<[String]> = Arc::from([]);
        Self {
            name: name.into(),
            community_rating: 0.0,
            critic_rating: 0.0,
            genres: Vec::new(),
            folder_path: String::new(),
            file_name: String::new(),
            production_year: 0,
            season_number: None,
            episode_number: None,
            track_number: None,
            disc_number: None,
            studios: Vec::new(),
            media_type: String::new(),
            item_type: String::new(),
            extra_type: String::new(),
            album: String::new(),
            overview: String::new(),
            date_created: 0.0,
            date_last_refreshed: 0.0,
            date_last_saved: 0.0,
            date_modified: 0.0,
            release_date: 0.0,
            tags: Vec::new(),
            parent_tags: Arc::clone(&empty),
            parent_studios: Arc::clone(&empty),
            parent_genres: Arc::clone(&empty),
            parent_album_genres: Arc::clone(&empty),
            runtime_minutes: 0.0,
            official_rating: String::new(),
            audio_languages: Vec::new(),
            default_audio_languages: Vec::new(),
            people: CategorizedPeople::default(),
            imdb_id: String::new(),
            tmdb_id: String::new(),
            tvdb_id: String::new(),
            artists: Vec::new(),
            album_artists: Vec::new(),
            audio_bitrate: 0,
            audio_sample_rate: 0,
            audio_bit_depth: 0,
            audio_codec: String::new(),
            audio_profile: String::new(),
            audio_channels: 0,
            resolution: String::new(),
            aspect_ratio: String::new(),
            framerate: None,
            video_codec: String::new(),
            video_profile: String::new(),
            video_range: String::new(),
            video_range_type: String::new(),
            is_3d: false,
            collections: Vec::new(),
            playlists: Vec::new(),
            external_list: Vec::new(),
            series_name: String::new(),
            series_status: String::new(),
            production_locations: Vec::new(),
            library_name: String::new(),
            library_names: empty,
            custom_rating: String::new(),
            subtitle_languages: Vec::new(),
            last_episode_air_date: 0.0,
            playback_status_by_user: HashMap::new(),
            play_count_by_user: HashMap::new(),
            rating_by_user: HashMap::new(),
            is_favorite_by_user: HashMap::new(),
            parent_is_favorite_by_user: HashMap::new(),
            next_unwatched_by_user: HashMap::new(),
            last_played_date_by_user: HashMap::new(),
            similarity_score: None,
        }
    }

    /// The user's playback status, [`UNPLAYED`] when not extracted.
    #[must_use]
    pub fn playback_status_by_user(&self, user_id: &str) -> &str {
        self.playback_status_by_user
            .get(user_id)
            .map_or(UNPLAYED, String::as_str)
    }

    /// The user's play count, 0 when not extracted.
    #[must_use]
    pub fn play_count_by_user(&self, user_id: &str) -> i32 {
        self.play_count_by_user.get(user_id).copied().unwrap_or(0)
    }

    /// The user's rating, -1 when not extracted.
    #[must_use]
    pub fn rating_by_user(&self, user_id: &str) -> f64 {
        self.rating_by_user.get(user_id).copied().unwrap_or(-1.0)
    }

    /// Whether the user marked the item a favorite.
    #[must_use]
    pub fn is_favorite_by_user(&self, user_id: &str) -> bool {
        self.is_favorite_by_user
            .get(user_id)
            .copied()
            .unwrap_or(false)
    }

    /// Whether any ancestor (season, series, album, folder, library) is a
    /// favorite of the user; false when not extracted.
    #[must_use]
    pub fn parent_is_favorite_by_user(&self, user_id: &str) -> bool {
        self.parent_is_favorite_by_user
            .get(user_id)
            .copied()
            .unwrap_or(false)
    }

    /// Whether the item is the user's next unwatched episode of its series.
    #[must_use]
    pub fn next_unwatched_by_user(&self, user_id: &str) -> bool {
        self.next_unwatched_by_user
            .get(user_id)
            .copied()
            .unwrap_or(false)
    }

    /// When the user last played the item (Unix seconds), -1 when never.
    #[must_use]
    pub fn last_played_date_by_user(&self, user_id: &str) -> f64 {
        self.last_played_date_by_user
            .get(user_id)
            .copied()
            .unwrap_or(-1.0)
    }

    /// A copy of this operand (a video's primary version) carrying
    /// `version`'s own file and stream fields, for checking an alternate
    /// version against the rules. Everything else (metadata, user data,
    /// memberships) stays the primary's.
    #[must_use]
    pub fn with_version_fields(&self, version: &Self) -> Self {
        let mut merged = self.clone();
        merged.file_name.clone_from(&version.file_name);
        merged.folder_path.clone_from(&version.folder_path);
        merged.date_modified = version.date_modified;
        merged.runtime_minutes = version.runtime_minutes;
        merged.resolution.clone_from(&version.resolution);
        merged.aspect_ratio.clone_from(&version.aspect_ratio);
        merged.framerate = version.framerate;
        merged.video_codec.clone_from(&version.video_codec);
        merged.video_profile.clone_from(&version.video_profile);
        merged.video_range.clone_from(&version.video_range);
        merged
            .video_range_type
            .clone_from(&version.video_range_type);
        merged.is_3d = version.is_3d;
        merged.audio_languages.clone_from(&version.audio_languages);
        merged
            .default_audio_languages
            .clone_from(&version.default_audio_languages);
        merged
            .subtitle_languages
            .clone_from(&version.subtitle_languages);
        merged.audio_bitrate = version.audio_bitrate;
        merged.audio_sample_rate = version.audio_sample_rate;
        merged.audio_bit_depth = version.audio_bit_depth;
        merged.audio_codec.clone_from(&version.audio_codec);
        merged.audio_profile.clone_from(&version.audio_profile);
        merged.audio_channels = version.audio_channels;
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `OperandSmokeTests`.
    #[test]
    fn constructor_sets_name() {
        assert_eq!(Operand::new("The Matrix").name, "The Matrix");
    }

    #[test]
    fn genres_round_trip() {
        let mut operand = Operand::new("The Matrix");
        operand.genres = vec!["Action".into(), "Sci-Fi".into()];
        assert_eq!(operand.genres, ["Action", "Sci-Fi"]);
    }

    #[test]
    fn user_getters_default_when_not_extracted() {
        let mut operand = Operand::new("x");
        assert_eq!(operand.playback_status_by_user("u"), UNPLAYED);
        assert_eq!(operand.play_count_by_user("u"), 0);
        assert!((operand.rating_by_user("u") + 1.0).abs() < f64::EPSILON);
        assert!(!operand.is_favorite_by_user("u"));
        assert!(!operand.parent_is_favorite_by_user("u"));
        assert!(!operand.next_unwatched_by_user("u"));
        assert!((operand.last_played_date_by_user("u") + 1.0).abs() < f64::EPSILON);

        operand
            .playback_status_by_user
            .insert("u".into(), PLAYED.into());
        operand.play_count_by_user.insert("u".into(), 3);
        operand.rating_by_user.insert("u".into(), 8.0);
        operand.is_favorite_by_user.insert("u".into(), true);
        operand.parent_is_favorite_by_user.insert("u".into(), true);
        operand.next_unwatched_by_user.insert("u".into(), true);
        operand.last_played_date_by_user.insert("u".into(), 10.0);
        assert_eq!(operand.playback_status_by_user("u"), PLAYED);
        assert_eq!(operand.play_count_by_user("u"), 3);
        assert!((operand.rating_by_user("u") - 8.0).abs() < f64::EPSILON);
        assert!(operand.is_favorite_by_user("u"));
        assert!(operand.parent_is_favorite_by_user("u"));
        assert!(operand.next_unwatched_by_user("u"));
        assert!((operand.last_played_date_by_user("u") - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn version_fields_come_from_the_version_and_the_rest_from_the_primary() {
        let mut primary = Operand::new("Movie");
        primary.genres = vec!["Drama".into()];
        primary.resolution = "1080p".into();
        primary.file_name = "movie.mkv".into();
        primary.is_favorite_by_user.insert("u".into(), true);
        let mut version = Operand::new("Movie - 4K");
        version.resolution = "4K".into();
        version.file_name = "movie - 4k.mkv".into();
        version.folder_path = "/movies".into();
        version.audio_channels = 6;
        version.audio_languages = vec!["eng".into()];
        version.is_3d = true;
        version.framerate = Some(23.976);

        let merged = primary.with_version_fields(&version);
        assert_eq!(merged.name, "Movie");
        assert_eq!(merged.genres, ["Drama"]);
        assert!(merged.is_favorite_by_user("u"));
        assert_eq!(merged.resolution, "4K");
        assert_eq!(merged.file_name, "movie - 4k.mkv");
        assert_eq!(merged.folder_path, "/movies");
        assert_eq!(merged.audio_channels, 6);
        assert_eq!(merged.audio_languages, ["eng"]);
        assert!(merged.is_3d);
        assert_eq!(merged.framerate, Some(23.976));
    }

    #[test]
    fn union_adds_a_nodes_values_once_and_keeps_case() {
        let tags = vec!["Anime".to_owned(), "anime".to_owned(), "Anime".to_owned()];
        let genres = vec!["Jazz".to_owned()];
        let values = AncestorValues::empty().union(NodeValues {
            tags: &tags,
            studios: &[],
            genres: &genres,
            is_music_album: true,
        });
        assert_eq!(&*values.tags, ["Anime", "anime"]);
        assert!(values.studios.is_empty());
        assert_eq!(&*values.genres, ["Jazz"]);
        assert_eq!(&*values.album_genres, ["Jazz"]);

        let more = values.union(NodeValues {
            tags: &[],
            studios: &[],
            genres: &["Blues".to_owned(), "Jazz".to_owned()],
            is_music_album: false,
        });
        assert_eq!(&*more.genres, ["Jazz", "Blues"]);
        assert_eq!(&*more.album_genres, ["Jazz"], "only album genres count");
        assert!(
            Arc::ptr_eq(&more.tags, &values.tags),
            "unchanged lists are shared"
        );
    }

    #[test]
    fn a_node_contributing_nothing_returns_the_same_instance() {
        let empty = AncestorValues::empty();
        let same = empty.union(NodeValues {
            tags: &[],
            studios: &[],
            genres: &[],
            is_music_album: false,
        });
        assert!(Arc::ptr_eq(&empty, &same));
        assert!(Arc::ptr_eq(&empty, &AncestorValues::empty()));
    }
}
