//! fanart.tv remote **image** provider — a port of the Jellyfin `Fanart` plugin
//! (`jellyfin-plugin-fanart`, GUID `170a157f-ac6c-437a-abdd-ca9c25cebd39`), at
//! its release 15, the one Jellyfin 12.4's plugin catalogue installs.
//!
//! Supplies high-quality artwork (posters, logos, clear-art, disc, banners,
//! backgrounds, thumbs) for movies, box sets, music videos, series and seasons.
//! fanart.tv is keyed off ids other providers already resolved:
//! - **movies, box sets and music videos** — TMDb id (preferred; a box set's is
//!   its collection id) or IMDb id;
//! - **series and seasons** — the series' TVDb id.
//!
//! It ships on with the plugin's built-in API key; a user `personal_key`
//! (appended as `&client_key=`) raises rate limits and unlocks fresher art.
//!
//! Image ordering mirrors the plugin's `GetImages` sort exactly: widest first
//! (HD variants win), then by language (preferred > `en` > none > other), then
//! by community likes. The `music` leg (artist by MusicBrainz artist id, album
//! by album-artist id, then its release or release-group id) is served the
//! same way.

use crate::rate_limit::CountedBody as _;
use crate::rate_limit::{LimitedRequest as _, RateLimiter};
use ferrofin_model::entities::ImageType;
use serde::Deserialize;

use crate::tmdb::TmdbImage;
use ferrofin_util::string_extensions::replace_ignore_ascii_case;

/// The fanart.tv v3.2 web-service base; `{type}` is `movies`/`tv`/`music`.
const API_BASE: &str = "https://webservice.fanart.tv/v3.2";
/// The plugin's built-in API key (`Plugin.ApiKey`), so artwork works with no
/// configuration.
const API_KEY: &str = "184e1a2b1fe3b94935365411f919f638";

/// A fanart.tv image record — shared across movie/series arrays. `season` is
/// present only on series images (used to drop season-specific artwork).
#[derive(Debug, Clone, Deserialize)]
struct FanartImage {
    url: Option<String>,
    #[serde(alias = "lang")]
    language: Option<String>,
    likes: Option<String>,
    season: Option<String>,
    /// When the image was added (`yyyy-MM-dd HH:mm:ss`); the season thumb's
    /// reported size is only trusted after [`WORKING_THUMB_DIMENSIONS`].
    added: Option<String>,
}

/// The movie response (`/movies/{id}`).
#[derive(Debug, Default, Deserialize)]
struct MovieRoot {
    #[serde(default)]
    hdmovieclearart: Vec<FanartImage>,
    #[serde(default)]
    hdmovielogo: Vec<FanartImage>,
    #[serde(default)]
    moviedisc: Vec<FanartImage>,
    #[serde(default)]
    movieposter: Vec<FanartImage>,
    #[serde(default)]
    movielogo: Vec<FanartImage>,
    #[serde(default)]
    movieart: Vec<FanartImage>,
    #[serde(default)]
    moviethumb: Vec<FanartImage>,
    #[serde(default)]
    moviebanner: Vec<FanartImage>,
    #[serde(default)]
    moviebackground: Vec<FanartImage>,
}

/// The series response (`/tv/{id}`).
#[derive(Debug, Default, Deserialize)]
struct SeriesRoot {
    #[serde(default)]
    seasonposter: Vec<FanartImage>,
    #[serde(default)]
    seasonbanner: Vec<FanartImage>,
    #[serde(default)]
    hdtvlogo: Vec<FanartImage>,
    #[serde(default)]
    hdclearart: Vec<FanartImage>,
    #[serde(default)]
    clearlogo: Vec<FanartImage>,
    #[serde(default)]
    clearart: Vec<FanartImage>,
    #[serde(default)]
    showbackground: Vec<FanartImage>,
    #[serde(default)]
    seasonthumb: Vec<FanartImage>,
    #[serde(default)]
    tvthumb: Vec<FanartImage>,
    #[serde(default)]
    tvbanner: Vec<FanartImage>,
    #[serde(default)]
    tvposter: Vec<FanartImage>,
}

/// The music (artist) response (`/music/{mbid}`).
#[derive(Debug, Default, Deserialize)]
struct MusicRoot {
    #[serde(default)]
    artistthumb: Vec<FanartImage>,
    #[serde(default)]
    artistbackground: Vec<FanartImage>,
    #[serde(default)]
    hdmusiclogo: Vec<FanartImage>,
    #[serde(default)]
    musiclogo: Vec<FanartImage>,
    #[serde(default)]
    hdmusicarts: Vec<FanartImage>,
    #[serde(default)]
    musicarts: Vec<FanartImage>,
    #[serde(default)]
    musicbanner: Vec<FanartImage>,
    #[serde(default)]
    albums: Vec<FanartAlbum>,
}

/// One album entry inside a music response, keyed by its release-group id.
#[derive(Debug, Default, Deserialize)]
struct FanartAlbum {
    #[serde(default)]
    release_group_id: Option<String>,
    #[serde(default)]
    albumcover: Vec<FanartImage>,
    #[serde(default)]
    cdart: Vec<FanartImage>,
}

/// A fanart.tv client. Cheap to clone (wraps a [`reqwest::Client`]).
#[derive(Debug, Clone)]
pub struct FanartClient {
    http: reqwest::Client,
    limiter: RateLimiter,
    /// Optional user personal key (`client_key`), raising limits/freshness.
    personal_key: Option<String>,
    /// The preferred artwork language for this request's ordering.
    language: String,
    /// The web-service base (const in production; overridable in tests).
    base_url: String,
}

impl Default for FanartClient {
    fn default() -> Self {
        Self::new(None)
    }
}

impl FanartClient {
    /// A client with an optional personal `client_key` (empty → none); the
    /// preferred artwork language defaults to English.
    #[must_use]
    pub fn new(personal_key: Option<String>) -> Self {
        Self {
            http: crate::http_client::client(),
            limiter: RateLimiter::new("fanart"),
            personal_key: personal_key.filter(|k| !k.is_empty()),
            language: "en".to_owned(),
            base_url: API_BASE.to_owned(),
        }
    }

    /// Points the client at `base_url` (a mock server in tests, and the
    /// composition root's provider test seam).
    #[must_use]
    pub fn with_base_url(mut self, base_url: &str) -> Self {
        base_url.clone_into(&mut self.base_url);
        self
    }

    /// Selects the item's preferred artwork language. Clones share the HTTP
    /// client and rate limiter, so each library can rank the same response
    /// without changing another library's preference.
    #[must_use]
    pub fn with_language(mut self, language: &str) -> Self {
        language.clone_into(&mut self.language);
        self
    }

    /// Builds the `{type}/{id}` request URL with the api key (+ optional
    /// client_key).
    fn url(&self, media_type: &str, id: &str) -> String {
        let mut url = format!("{}/{media_type}/{id}?api_key={API_KEY}", self.base_url);
        if let Some(key) = &self.personal_key {
            url.push_str("&client_key=");
            url.push_str(key);
        }
        url
    }

    /// GETs and parses a fanart response, or `None` on any failure (best-effort).
    async fn fetch<T: for<'de> Deserialize<'de>>(&self, media_type: &str, id: &str) -> Option<T> {
        let resp = self
            .http
            .get(self.url(media_type, id))
            .send_limited(&self.limiter)
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.counted_json().await.ok()
    }

    /// Movie artwork by TMDb (or IMDb) id, ranked. Port of `MovieProvider`.
    pub async fn movie_images(&self, id: &str) -> Vec<TmdbImage> {
        let Some(root): Option<MovieRoot> = self.fetch("movies", id).await else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // (array, type, width, height) — verbatim from `AddImages`.
        for (images, image_type, size) in [
            (&root.hdmovieclearart, ImageType::Art, (1000, 562)),
            (&root.hdmovielogo, ImageType::Logo, (800, 310)),
            (&root.moviedisc, ImageType::Disc, (1000, 1000)),
            (&root.movieposter, ImageType::Primary, (1000, 1426)),
            (&root.movielogo, ImageType::Logo, (400, 155)),
            (&root.movieart, ImageType::Art, (500, 281)),
            (&root.moviethumb, ImageType::Thumb, (1000, 562)),
            (&root.moviebanner, ImageType::Banner, (1000, 185)),
            (&root.moviebackground, ImageType::Backdrop, (1920, 1080)),
        ] {
            populate(&mut out, images, image_type, size, Leg::Movie);
        }
        self.sort(&mut out);
        out
    }

    /// Series artwork by TVDb id, ranked, with season-specific images dropped.
    /// Port of `SeriesProvider` (`allowSeasonAll` only for backgrounds).
    pub async fn series_images(&self, tvdb_id: &str) -> Vec<TmdbImage> {
        let Some(root): Option<SeriesRoot> = self.fetch("tv", tvdb_id).await else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let leg = Leg::Series {
            allow_season_all: false,
        };
        let backgrounds = Leg::Series {
            allow_season_all: true,
        };
        for (images, image_type, size, leg) in [
            (&root.hdtvlogo, ImageType::Logo, (800, 310), leg),
            (&root.hdclearart, ImageType::Art, (1000, 562), leg),
            (&root.clearlogo, ImageType::Logo, (400, 155), leg),
            (&root.clearart, ImageType::Art, (500, 281), leg),
            (
                &root.showbackground,
                ImageType::Backdrop,
                (1920, 1080),
                backgrounds,
            ),
            (&root.seasonthumb, ImageType::Thumb, (500, 281), leg),
            (&root.tvthumb, ImageType::Thumb, (1000, 562), leg),
            (&root.tvbanner, ImageType::Banner, (1000, 185), leg),
            (&root.tvposter, ImageType::Primary, (1000, 1426), leg),
        ] {
            populate(&mut out, images, image_type, size, leg);
        }
        self.sort(&mut out);
        out
    }

    /// One season's artwork out of the series' fanart document, ranked. Port of
    /// the plugin's `SeasonProvider.GetImages`/`AddImages`: season posters,
    /// banners and thumbs and the show backgrounds, each kept only when its
    /// `season` is the number `season` (a background with no numeric season is
    /// therefore never a season's).
    ///
    /// `tvdb_series_id` is the **series'** TVDb id. Upstream reads the season
    /// item's own `Tmdb`/`Tvdb` id instead, which names the season and not a
    /// fanart.tv show, so it finds nothing outside coincidences; this asks the
    /// document the filter was written for.
    pub async fn season_images(&self, tvdb_series_id: &str, season: i32) -> Vec<TmdbImage> {
        let Some(root): Option<SeriesRoot> = self.fetch("tv", tvdb_series_id).await else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // (array, type, width, height) — verbatim from `AddImages`.
        populate_season(
            &mut out,
            &root.seasonposter,
            ImageType::Primary,
            (1000, 1426),
            season,
        );
        populate_season(
            &mut out,
            &root.seasonbanner,
            ImageType::Banner,
            (1000, 185),
            season,
        );
        populate_season(
            &mut out,
            &root.seasonthumb,
            ImageType::Thumb,
            (1000, 562),
            season,
        );
        populate_season(
            &mut out,
            &root.showbackground,
            ImageType::Backdrop,
            (1920, 1080),
            season,
        );
        self.sort(&mut out);
        out
    }

    /// Artist artwork by MusicBrainz artist id, ranked. Port of `ArtistProvider`.
    pub async fn artist_images(&self, mb_artist_id: &str) -> Vec<TmdbImage> {
        let Some(root): Option<MusicRoot> = self.fetch("music", mb_artist_id).await else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (images, image_type, size) in [
            (&root.artistbackground, ImageType::Backdrop, (1920, 1080)),
            (&root.artistthumb, ImageType::Primary, (500, 281)),
            (&root.hdmusiclogo, ImageType::Logo, (800, 310)),
            (&root.musicbanner, ImageType::Banner, (1000, 185)),
            (&root.musiclogo, ImageType::Logo, (400, 155)),
            (&root.hdmusicarts, ImageType::Art, (1000, 562)),
            (&root.musicarts, ImageType::Art, (500, 281)),
        ] {
            populate(&mut out, images, image_type, size, Leg::Music);
        }
        self.sort(&mut out);
        out
    }

    /// Album artwork out of the album-artist's MusicBrainz document (fanart
    /// nests albums under the artist). Port of `AlbumProvider`: the first album
    /// keyed by the album's release id or its release-group id (`string.Equals`,
    /// so two absent ids are equal), its `albumcover`→Primary and `cdart`→Disc.
    pub async fn album_images(
        &self,
        mb_album_artist_id: &str,
        release_id: Option<&str>,
        release_group_id: Option<&str>,
    ) -> Vec<TmdbImage> {
        let Some(root): Option<MusicRoot> = self.fetch("music", mb_album_artist_id).await else {
            return Vec::new();
        };
        let same = |a: Option<&str>, b: Option<&str>| match (a, b) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let Some(album) = root.albums.into_iter().find(|a| {
            let key = a.release_group_id.as_deref();
            same(key, release_id) || same(key, release_group_id)
        }) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        populate(
            &mut out,
            &album.albumcover,
            ImageType::Primary,
            (1000, 1000),
            Leg::Music,
        );
        populate(
            &mut out,
            &album.cdart,
            ImageType::Disc,
            (1000, 1000),
            Leg::Music,
        );
        self.sort(&mut out);
        out
    }

    /// Sorts images widest-first, then by language rank, then by likes — the
    /// plugin's `GetImages` `OrderByDescending(...).ThenByDescending(...)` chain.
    fn sort(&self, images: &mut [TmdbImage]) {
        let is_en = self.language.eq_ignore_ascii_case("en");
        images.sort_by(|a, b| {
            b.width
                .unwrap_or(0)
                .cmp(&a.width.unwrap_or(0))
                .then_with(|| {
                    self.language_rank(b.language.as_deref(), is_en)
                        .cmp(&self.language_rank(a.language.as_deref(), is_en))
                })
                .then_with(|| {
                    b.community_rating
                        .unwrap_or(0.0)
                        .total_cmp(&a.community_rating.unwrap_or(0.0))
                })
        });
    }

    /// The language preference rank (higher sorts first): preferred = 3, `en` = 2
    /// (when the preferred language isn't itself English), no-language = 3 if the
    /// preferred language is English else 2, everything else 0. Verbatim port of
    /// the C# `ThenByDescending` selector.
    fn language_rank(&self, lang: Option<&str>, is_en: bool) -> i32 {
        let lang = lang.unwrap_or("");
        if self.language.eq_ignore_ascii_case(lang) {
            return 3;
        }
        if !is_en && lang.eq_ignore_ascii_case("en") {
            return 2;
        }
        if lang.is_empty() {
            return if is_en { 3 } else { 2 };
        }
        0
    }
}

/// The date after which fanart.tv's reported thumb dimensions are reliable
/// (`Constants.WorkingThumbImageDimensions`).
const WORKING_THUMB_DIMENSIONS: (i32, u32, u32) = (2016, 1, 8);

/// Whether `added` (fanart's `yyyy-MM-dd HH:mm:ss`, or a bare date) is on or
/// after [`WORKING_THUMB_DIMENSIONS`].
fn added_after_working_thumbs(added: Option<&str>) -> bool {
    let Some(added) = added.map(str::trim).filter(|added| !added.is_empty()) else {
        return false;
    };
    let date = chrono::NaiveDateTime::parse_from_str(added, "%Y-%m-%d %H:%M:%S")
        .map(|stamp| stamp.date())
        .or_else(|_| chrono::NaiveDate::parse_from_str(added, "%Y-%m-%d"));
    let (year, month, day) = WORKING_THUMB_DIMENSIONS;
    date.is_ok_and(|date| {
        chrono::NaiveDate::from_ymd_opt(year, month, day).is_some_and(|floor| date >= floor)
    })
}

/// Which of the plugin's providers reads an array: their `PopulateImages`
/// differ in the season filter and the thumb date rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leg {
    /// `MovieProvider`: every image with a URL.
    Movie,
    /// `SeriesProvider`: an image with a `season` is dropped unless it is the
    /// `all` set of an array that allows it (`isSeasonValid`), and a thumb added
    /// before [`WORKING_THUMB_DIMENSIONS`] is 500×281.
    Series { allow_season_all: bool },
    /// `ArtistProvider` and `AlbumProvider`: every image with a URL.
    Music,
}

/// `SeasonProvider.PopulateImages`: the images of one fanart array whose
/// `season` parses to `season`, as [`TmdbImage`]s built by [`candidate`],
/// with a thumb added before the dimensions became reliable at 500×281.
fn populate_season(
    out: &mut Vec<TmdbImage>,
    images: &[FanartImage],
    image_type: ImageType,
    size: (i32, i32),
    season: i32,
) {
    for img in images {
        let Some(url) = img.url.as_deref().filter(|url| !url.is_empty()) else {
            continue;
        };
        let Some(image_season) = img
            .season
            .as_deref()
            .filter(|season| !season.is_empty())
            .and_then(|season| season.trim().parse::<i32>().ok())
        else {
            continue;
        };
        if image_season != season {
            continue;
        }
        out.push(candidate(
            img,
            url,
            image_type,
            thumb_size(img, image_type, size),
        ));
    }
}

/// Appends one fanart array as [`TmdbImage`]s built by [`candidate`]: empty
/// URLs skipped, and on the series leg the season filter and the thumb date
/// rule ([`Leg::Series`]).
fn populate(
    out: &mut Vec<TmdbImage>,
    images: &[FanartImage],
    image_type: ImageType,
    size: (i32, i32),
    leg: Leg,
) {
    for img in images {
        let Some(url) = img.url.as_deref().filter(|u| !u.is_empty()) else {
            continue;
        };
        let size = match leg {
            Leg::Series { allow_season_all } => {
                let season_valid = match img.season.as_deref() {
                    None | Some("") => true,
                    Some(s) => allow_season_all && s.eq_ignore_ascii_case("all"),
                };
                if !season_valid {
                    continue;
                }
                thumb_size(img, image_type, size)
            }
            Leg::Movie | Leg::Music => size,
        };
        out.push(candidate(img, url, image_type, size));
    }
}

/// A thumb added before [`WORKING_THUMB_DIMENSIONS`] (or with no readable
/// date) is 500×281; anything else keeps the array's `size`.
fn thumb_size(img: &FanartImage, image_type: ImageType, size: (i32, i32)) -> (i32, i32) {
    if image_type == ImageType::Thumb && !added_after_working_thumbs(img.added.as_deref()) {
        (500, 281)
    } else {
        size
    }
}

/// One plugin v15 `RemoteImageInfo`: the array's fixed size, the URL as given
/// and its `/bigpreview/` twin as the thumbnail, the `00` language as none, and
/// `likes` read as `int.TryParse` reads it. The provider manager adds the
/// provider name and `RatingType.Likes`.
fn candidate(
    img: &FanartImage,
    url: &str,
    image_type: ImageType,
    (width, height): (i32, i32),
) -> TmdbImage {
    TmdbImage {
        thumbnail_url: Some(replace_ignore_ascii_case(url, "/fanart/", "/bigpreview/")),
        image_type,
        url: url.to_owned(),
        width: Some(width),
        height: Some(height),
        community_rating: img
            .likes
            .as_deref()
            .and_then(|likes| likes.trim().parse::<i32>().ok())
            .map(f64::from),
        vote_count: None,
        language: img
            .language
            .clone()
            .filter(|language| !language.eq_ignore_ascii_case("00")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(lang: &str, likes: &str) -> FanartImage {
        FanartImage {
            url: Some(format!("/{lang}-{likes}.jpg")),
            language: Some(lang.to_owned()),
            likes: Some(likes.to_owned()),
            season: None,
            added: None,
        }
    }

    fn season_img(season: &str, added: &str, language: &str, likes: &str) -> FanartImage {
        FanartImage {
            url: Some(format!(
                "http://assets.fanart.tv/{season}-{language}-{likes}.jpg"
            )),
            language: Some(language.to_owned()),
            likes: Some(likes.to_owned()),
            season: Some(season.to_owned()),
            added: Some(added.to_owned()),
        }
    }

    /// `SeasonProvider.PopulateImages`: only the requested season's images, at
    /// the array's size, the URL as given (v15 dropped the `https` rewrite) with
    /// its `/bigpreview/` thumbnail, with `00` as no language.
    #[test]
    fn season_images_keep_only_the_requested_season_at_the_plugins_sizes() {
        let images = vec![
            season_img("2", "2019-01-01 00:00:00", "en", "7"),
            season_img("3", "2019-01-01 00:00:00", "en", "9"),
            season_img("all", "2019-01-01 00:00:00", "en", "9"),
            season_img("", "2019-01-01 00:00:00", "en", "9"),
            season_img("02", "2019-01-01 00:00:00", "00", "1"),
            FanartImage {
                url: Some(String::new()),
                ..season_img("2", "", "en", "1")
            },
        ];
        let mut out = Vec::new();
        populate_season(&mut out, &images, ImageType::Primary, (1000, 1426), 2);
        assert_eq!(out.len(), 2, "season 2 and its zero-padded twin");
        assert_eq!(out[0].url, "http://assets.fanart.tv/2-en-7.jpg");
        assert_eq!((out[0].width, out[0].height), (Some(1000), Some(1426)));
        assert_eq!(out[0].community_rating, Some(7.0));
        assert_eq!(out[1].language, None, "\"00\" is no language");
    }

    /// A thumb added before 2016-01-08 (or with no usable date) is 500×281;
    /// later ones keep the array's 1000×562.
    #[test]
    fn season_thumbs_trust_their_size_only_after_the_working_date() {
        let images = vec![
            season_img("1", "2015-12-31 23:59:59", "en", "1"),
            season_img("1", "2016-01-08 00:00:00", "en", "1"),
            season_img("1", "2016-01-08", "en", "1"),
            season_img("1", "not a date", "en", "1"),
            season_img("1", "", "en", "1"),
        ];
        let mut out = Vec::new();
        populate_season(&mut out, &images, ImageType::Thumb, (1000, 562), 1);
        let sizes: Vec<_> = out.iter().map(|i| (i.width, i.height)).collect();
        assert_eq!(
            sizes,
            [
                (Some(500), Some(281)),
                (Some(1000), Some(562)),
                (Some(1000), Some(562)),
                (Some(500), Some(281)),
                (Some(500), Some(281)),
            ]
        );
        // Only thumbs are subject to the rule.
        let mut backgrounds = Vec::new();
        populate_season(
            &mut backgrounds,
            &images[..1],
            ImageType::Backdrop,
            (1920, 1080),
            1,
        );
        assert_eq!(backgrounds[0].width, Some(1920));
    }

    #[test]
    fn populate_maps_language_and_likes_and_skips_blank_urls() {
        let images = vec![
            img("en", "10"),
            img("00", "3"),
            FanartImage {
                url: Some(String::new()),
                ..img("de", "1")
            },
        ];
        let mut out = Vec::new();
        populate(
            &mut out,
            &images,
            ImageType::Primary,
            (1000, 1426),
            Leg::Movie,
        );
        assert_eq!(out.len(), 2, "blank url dropped");
        assert_eq!(out[0].image_type, ImageType::Primary);
        assert_eq!((out[0].width, out[0].height), (Some(1000), Some(1426)));
        assert_eq!(out[0].language.as_deref(), Some("en"));
        assert_eq!(out[0].community_rating, Some(10.0));
        // "00" → no language.
        assert_eq!(out[1].language, None);
    }

    #[test]
    fn populate_drops_season_specific_unless_allowed() {
        let seasoned = FanartImage {
            season: Some("2".to_owned()),
            ..img("en", "5")
        };
        let all = FanartImage {
            season: Some("all".to_owned()),
            ..img("en", "5")
        };
        let series = |allow_season_all| Leg::Series { allow_season_all };
        // Season "2" is always dropped from a series.
        let mut out = Vec::new();
        let size = (500, 281);
        populate(
            &mut out,
            std::slice::from_ref(&seasoned),
            ImageType::Thumb,
            size,
            series(true),
        );
        assert!(out.is_empty(), "{out:?}");
        // Season "all" kept only when allow_season_all.
        let size = (1920, 1080);
        let mut out = Vec::new();
        populate(
            &mut out,
            std::slice::from_ref(&all),
            ImageType::Backdrop,
            size,
            series(false),
        );
        assert!(out.is_empty(), "{out:?}");
        let mut out = Vec::new();
        populate(
            &mut out,
            std::slice::from_ref(&all),
            ImageType::Backdrop,
            size,
            series(true),
        );
        assert_eq!(out.len(), 1);
        // The movie and music legs have no season filter.
        for leg in [Leg::Movie, Leg::Music] {
            let mut out = Vec::new();
            populate(
                &mut out,
                std::slice::from_ref(&seasoned),
                ImageType::Thumb,
                size,
                leg,
            );
            assert_eq!(out.len(), 1, "{leg:?}");
        }
    }

    #[test]
    fn sort_prefers_width_then_language_then_likes() {
        let client = FanartClient::new(None); // language = en
        let mut images = vec![
            TmdbImage {
                thumbnail_url: None,
                image_type: ImageType::Primary,
                url: "narrow-en".into(),
                width: Some(500),
                height: None,
                community_rating: Some(50.0),
                vote_count: None,
                language: Some("en".into()),
            },
            TmdbImage {
                thumbnail_url: None,
                image_type: ImageType::Primary,
                url: "wide-de".into(),
                width: Some(1000),
                height: None,
                community_rating: Some(1.0),
                vote_count: None,
                language: Some("de".into()),
            },
            TmdbImage {
                thumbnail_url: None,
                image_type: ImageType::Primary,
                url: "wide-en-low".into(),
                width: Some(1000),
                height: None,
                community_rating: Some(2.0),
                vote_count: None,
                language: Some("en".into()),
            },
            TmdbImage {
                thumbnail_url: None,
                image_type: ImageType::Primary,
                url: "wide-en-high".into(),
                width: Some(1000),
                height: None,
                community_rating: Some(9.0),
                vote_count: None,
                language: Some("en".into()),
            },
        ];
        client.sort(&mut images);
        let order: Vec<&str> = images.iter().map(|i| i.url.as_str()).collect();
        // Widest first; among 1000-wide, English (rank 3) beats German (0), and
        // higher likes wins the English tie; the 500-wide sorts last.
        assert_eq!(
            order,
            vec!["wide-en-high", "wide-en-low", "wide-de", "narrow-en"]
        );
        let german = client.clone().with_language("de");
        german.sort(&mut images);
        assert_eq!(images[0].url, "wide-de", "language wins over likes");
        assert_eq!(images[3].url, "narrow-en", "width wins over language");
        client.sort(&mut images);
        assert_eq!(images[0].url, "wide-en-high", "request clones are isolated");
    }

    #[test]
    fn language_rank_matches_the_plugin() {
        let en = FanartClient::new(None); // preferred = en
        assert_eq!(en.language_rank(Some("en"), true), 3); // preferred match
        assert_eq!(en.language_rank(None, true), 3); // no-lang, en-preferred
        assert_eq!(en.language_rank(Some("de"), true), 0);
        let mut de = FanartClient::new(None);
        de.language = "de".to_owned();
        assert_eq!(de.language_rank(Some("de"), false), 3); // preferred
        assert_eq!(de.language_rank(Some("en"), false), 2); // en second
        assert_eq!(de.language_rank(None, false), 2); // no-lang second
    }

    #[test]
    fn url_includes_client_key_only_when_set() {
        let c = FanartClient::new(None);
        assert_eq!(
            c.url("movies", "603"),
            format!("{API_BASE}/movies/603?api_key={API_KEY}")
        );
        let c = FanartClient::new(Some("mykey".to_owned()));
        assert!(c.url("tv", "121361").ends_with("&client_key=mykey"));
    }

    #[tokio::test]
    async fn image_legs_over_mock_server() {
        use crate::mock_http::MockServer;
        let server = MockServer::start(vec![
            (
                "/movies/",
                r#"{"movieposter":[{"id":"1","url":"/p.jpg","lang":"en","likes":"9"}],
                    "hdmovielogo":[{"id":"2","url":"/l.jpg","lang":"en","likes":"3"}]}"#
                    .to_owned(),
            ),
            (
                "/tv/",
                r#"{"tvposter":[{"id":"1","url":"/tp.jpg","lang":"en","likes":"5"}],
                    "seasonposter":[{"id":"3","url":"http://x/sp2.jpg","lang":"en","season":"2","likes":"4"},
                                    {"id":"4","url":"/sp3.jpg","lang":"en","season":"3","likes":"9"}],
                    "seasonbanner":[{"id":"5","url":"/sb2.jpg","lang":"en","season":"2","likes":"2"}],
                    "showbackground":[{"id":"6","url":"/bg-all.jpg","lang":"en","season":"all","likes":"1"},
                                      {"id":"7","url":"/bg2.jpg","lang":"en","season":"2","likes":"3"}],
                    "seasonthumb":[{"id":"2","url":"/st.jpg","lang":"en","season":"2","likes":"1",
                                    "added":"2018-05-05 10:00:00"}]}"#
                    .to_owned(),
            ),
            (
                "/music/",
                r#"{"artistthumb":[{"id":"1","url":"/at.jpg","lang":"en","likes":"7"}],
                    "hdmusiclogo":[{"id":"2","url":"/ml.jpg","lang":"en","likes":"2"}],
                    "albums":[{"release_group_id":"rg-1","albumcover":[{"id":"3","url":"/ac.jpg","likes":"4"}],
                               "cdart":[{"id":"4","url":"/cd.jpg","likes":"1"}]}]}"#
                    .to_owned(),
            ),
        ])
        .await;
        let c = FanartClient::new(None).with_base_url(&server.base_url);

        let movie = c.movie_images("603").await;
        assert!(movie.iter().any(|i| i.image_type == ImageType::Primary));
        assert!(movie.iter().any(|i| i.image_type == ImageType::Logo));

        // Series drops the season-specific thumb; keeps the poster.
        let series = c.series_images("121361").await;
        assert!(series.iter().any(|i| i.image_type == ImageType::Primary));
        assert!(!series.iter().any(|i| i.image_type == ImageType::Thumb));

        // Season 2's own artwork only, widest first: poster 1000, banner 1000,
        // thumb 1000 (added after the working date), backdrop 1920.
        let season = c.season_images("121361", 2).await;
        let kinds: Vec<_> = season.iter().map(|i| i.image_type).collect();
        assert_eq!(
            kinds,
            [
                ImageType::Backdrop,
                ImageType::Primary,
                ImageType::Banner,
                ImageType::Thumb
            ],
            "{season:?}"
        );
        assert_eq!(season[1].url, "http://x/sp2.jpg");
        let season_images = c.season_images("121361", 9).await;
        assert!(season_images.is_empty(), "{season_images:?}");

        let artist = c.artist_images("mbid").await;
        assert!(artist.iter().any(|i| i.image_type == ImageType::Primary));
        assert!(artist.iter().any(|i| i.image_type == ImageType::Logo));

        // Album filtered by release-group id → cover + disc.
        let album = c.album_images("mbid", None, Some("rg-1")).await;
        assert!(album.iter().any(|i| i.image_type == ImageType::Primary));
        assert!(album.iter().any(|i| i.image_type == ImageType::Disc));
        // A non-matching release group → nothing.
        let album_images = c.album_images("mbid", None, Some("nope")).await;
        assert!(album_images.is_empty(), "{album_images:?}");
    }

    /// Each plugin v15 `PopulateImages` table: the array's width and height, the
    /// URL as given with its `/bigpreview/` twin as the thumbnail, likes read as
    /// an integer, the season filter and the thumb date rule on the series leg
    /// only, and the artist arrays in the plugin's order.
    #[tokio::test]
    async fn candidates_are_built_as_plugin_v15_builds_them() {
        use crate::mock_http::MockServer;
        let server = MockServer::start(vec![
            (
                "/movies/",
                r#"{"movieposter":[{"url":"http://assets.fanart.tv/fanart/p.jpg","lang":"en","likes":" 7 ","season":"2"}],
                    "hdmovielogo":[{"url":"https://assets.fanart.tv/FANART/l.png","lang":"","likes":"5.5"}]}"#
                    .to_owned(),
            ),
            (
                "/tv/",
                r#"{"tvthumb":[{"url":"/old.jpg","added":"2015-06-01 00:00:00"},
                               {"url":"/new.jpg","added":"2017-06-01 00:00:00"}],
                    "seasonthumb":[{"url":"/st.jpg","added":"2017-06-01 00:00:00"}],
                    "tvposter":[{"url":"/p.jpg"},{"url":"/p2.jpg","season":"2"}],
                    "hdtvlogo":[{"url":"/l.png"}]}"#
                    .to_owned(),
            ),
            (
                "/music/",
                r#"{"hdmusicarts":[{"url":"/art.png","lang":"en","likes":"1"}],
                    "musicbanner":[{"url":"/banner.jpg","lang":"en","likes":"1"}],
                    "artistthumb":[{"url":"/thumb.jpg"}]}"#
                    .to_owned(),
            ),
        ])
        .await;
        let c = FanartClient::new(None).with_base_url(&server.base_url);
        let shape = |images: &[TmdbImage]| -> Vec<(String, Option<i32>, Option<i32>)> {
            images
                .iter()
                .map(|i| (i.url.clone(), i.width, i.height))
                .collect()
        };

        let movie = c.movie_images("603").await;
        assert_eq!(
            shape(&movie),
            [
                (
                    "http://assets.fanart.tv/fanart/p.jpg".to_owned(),
                    Some(1000),
                    Some(1426)
                ),
                (
                    "https://assets.fanart.tv/FANART/l.png".to_owned(),
                    Some(800),
                    Some(310)
                ),
            ],
            "the movie leg keeps a season-tagged image and the URL as given"
        );
        assert_eq!(
            movie[0].thumbnail_url.as_deref(),
            Some("http://assets.fanart.tv/bigpreview/p.jpg")
        );
        assert_eq!(
            movie[1].thumbnail_url.as_deref(),
            Some("https://assets.fanart.tv/bigpreview/l.png")
        );
        assert_eq!(movie[0].community_rating, Some(7.0), "int.TryParse trims");
        assert_eq!(movie[1].community_rating, None, "5.5 is no integer");
        assert_eq!(movie[1].language.as_deref(), Some(""), "only 00 is none");

        let series = c.series_images("121361").await;
        assert_eq!(
            shape(&series),
            [
                ("/new.jpg".to_owned(), Some(1000), Some(562)),
                ("/p.jpg".to_owned(), Some(1000), Some(1426)),
                ("/l.png".to_owned(), Some(800), Some(310)),
                ("/st.jpg".to_owned(), Some(500), Some(281)),
                ("/old.jpg".to_owned(), Some(500), Some(281)),
            ],
            "a thumb added before 2016-01-08 is 500x281, the season poster dropped"
        );

        let artist = c.artist_images("mbid").await;
        assert_eq!(
            shape(&artist),
            [
                ("/banner.jpg".to_owned(), Some(1000), Some(185)),
                ("/art.png".to_owned(), Some(1000), Some(562)),
                ("/thumb.jpg".to_owned(), Some(500), Some(281)),
            ],
            "MusicBanners before HdmusicArts, and an artist thumb is 500x281"
        );
    }

    /// `AlbumProvider.AddImages`: the first album whose key is the release id or
    /// the release-group id (`string.Equals`, so a missing id matches an album
    /// with no key), its cover and CD art at 1000x1000.
    #[tokio::test]
    async fn an_album_is_matched_by_its_release_or_release_group_id() {
        let server = crate::mock_http::MockServer::always(
            r#"{"albums":[{"release_group_id":"release-1","albumcover":[{"url":"/cover.jpg"}]},
                          {"cdart":[{"url":"/keyless.png"}]}]}"#,
        )
        .await;
        let c = FanartClient::new(None).with_base_url(&server.base_url);
        let shape = |images: Vec<TmdbImage>| -> Vec<(String, Option<i32>, Option<i32>)> {
            images
                .into_iter()
                .map(|i| (i.url, i.width, i.height))
                .collect()
        };
        let album = c
            .album_images("mbid", Some("RELEASE-1"), Some("other"))
            .await;
        assert_eq!(
            shape(album),
            [("/cover.jpg".to_owned(), Some(1000), Some(1000))],
            "an album matches by its release id too"
        );
        let unmatched = c.album_images("mbid", Some("other"), Some("other")).await;
        assert!(unmatched.is_empty(), "{unmatched:?}");
        let keyless = c.album_images("mbid", None, Some("other")).await;
        assert_eq!(
            shape(keyless),
            [("/keyless.png".to_owned(), Some(1000), Some(1000))],
            "string.Equals(null, null): a missing release id matches an album with no key"
        );
    }

    #[tokio::test]
    #[ignore = "hits the live fanart.tv API; run with --ignored"]
    async fn live_movie_images_smoke() {
        // Fight Club (TMDb 550) reliably has fanart artwork.
        let images = FanartClient::new(None).movie_images("550").await;
        assert!(!images.is_empty(), "expected fanart artwork for tmdb 550");
        assert!(
            images.iter().any(|i| i.image_type == ImageType::Primary),
            "expected at least a poster"
        );
    }

    #[test]
    fn movie_root_parses_real_shape() {
        let root: MovieRoot = serde_json::from_str(
            r#"{
              "name": "Fight Club", "tmdb_id": "550", "imdb_id": "tt0137523",
              "movieposter": [ {"id":"1","url":"/p.jpg","lang":"en","likes":"12"} ],
              "moviebackground": [ {"id":"2","url":"/b.jpg","lang":"00","likes":"5"} ]
            }"#,
        )
        .expect("movie root");
        assert_eq!(root.movieposter.len(), 1);
        assert_eq!(root.moviebackground.len(), 1);
        assert!(root.moviethumb.is_empty());
    }
}
