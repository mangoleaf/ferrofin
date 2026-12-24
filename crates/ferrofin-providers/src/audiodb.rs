//! TheAudioDb metadata provider — a port of Jellyfin's core `AudioDb` provider
//! (`MediaBrowser.Providers/Plugins/AudioDb`, GUID
//! `a629c0da-fac5-4c7e-931a-7174223f14c8`).
//!
//! Supplies artist biography/genre + album metadata and artwork, looked up
//! by MusicBrainz id (an artist also by TheAudioDB's own id), and the artist
//! half of "Identify". Uses the plugin's built-in free API key.
//!
//! - artist: `GET /artist-mb.php?i={musicbrainz_artist_id}`, else
//!   `GET /artist.php?i={audiodb_artist_id}`
//! - artist search: `GET /search.php?s={name}`
//! - album:  `GET /album-mb.php?i={musicbrainz_release_group_id}`
//!
//! The answers to lookups by id are kept on disk for two days, as upstream
//! keeps them ([`AudioDbClient::with_cache_dir`]). "Identify" by name or by
//! TheAudioDB's own id is asked every time, as upstream's `FetchArtists`.

use crate::rate_limit::RateLimiter;
use ferrofin_model::entities::ImageType;
use ferrofin_util::directory_path::DirectoryPath;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::tmdb::TmdbImage;

/// TheAudioDb API base including the plugin's built-in free key (`195003`).
const API_BASE: &str = "https://www.theaudiodb.com/api/v1/json/195003";

/// How long an answer kept on disk is reused: C# `EnsureArtistInfo`,
/// `EnsureArtistInfoByAudioDbId` and `AudioDbAlbumProvider.EnsureInfo` keep a
/// file while `(UtcNow - LastWriteTimeUtc).TotalDays <= 2`. A constant, not a
/// setting, by owner decision.
const RESPONSE_CACHE_TTL: Duration = Duration::from_hours(48);

/// Mapped artist metadata + artwork — what `AudioDbArtistProvider.
/// ProcessResult` and `ToRemoteSearchResult` read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioDbArtist {
    /// The artist's name (`strArtist`), as TheAudioDB has it.
    pub name: Option<String>,
    /// The thumb's URL (`strArtistThumb`) as TheAudioDB has it, blank
    /// included: an Identify result's image.
    pub thumb: Option<String>,
    /// The home page (`strWebsite`), if any: the artist's `HomePageUrl`.
    pub website: Option<String>,
    /// Every non-blank biography TheAudioDB has, keyed by its field suffix:
    /// `""` for the unsuffixed English `strBiography`, `"EN"`, `"DE"`, ….
    /// [`Self::biography`] picks one for a language.
    pub biographies: BTreeMap<String, String>,
    /// Genre, if any.
    pub genre: Option<String>,
    /// Sub-genre (`strSubGenre`), if any: the artist's second genre.
    pub sub_genre: Option<String>,
    /// The year the artist formed (`intFormedYear`), if it parses.
    pub formed_year: Option<i32>,
    /// Country (`strCountry`), if any: its production location.
    pub country: Option<String>,
    /// TheAudioDB's own artist id (`idArtist`).
    pub audiodb_id: Option<String>,
    /// The artist's MusicBrainz id as TheAudioDB has it (`strMusicBrainzID`).
    pub musicbrainz_id: Option<String>,
    /// Artwork (thumb→Primary, logo→Logo, banner→Banner, fanart→Backdrop).
    pub images: Vec<TmdbImage>,
}

/// Mapped album metadata + artwork.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioDbAlbum {
    /// The album title AudioDB has (`strAlbum`), present **only** when the
    /// plugin's `ReplaceAlbumName` setting is on, so a `None` here means
    /// "leave the scanned name alone", not "AudioDB had no title". The scan
    /// renames the album with it.
    ///
    /// ACCEPTED DIVERGENCE (Ferrofin makes the documented option work;
    /// upstream's is a no-op): `AudioDbAlbumProvider.cs:93-96` sets
    /// `item.Album`, which no `MergeData` copies onto the album, so the
    /// setting has changed nothing upstream since 26c778eb16 — while its
    /// twin `ReplaceArtistName` sets the artist's `Name`.
    pub name: Option<String>,
    /// Every non-blank description TheAudioDB has, keyed by its field suffix
    /// as [`AudioDbArtist::biographies`]. [`Self::description`] picks one.
    pub descriptions: BTreeMap<String, String>,
    /// Release year, if any.
    pub year: Option<i32>,
    /// Genre, if any.
    pub genre: Option<String>,
    /// The album's artist (`strArtist`): its album artist.
    pub artist: Option<String>,
    /// TheAudioDB's own artist id (`idArtist`).
    pub audiodb_artist_id: Option<String>,
    /// TheAudioDB's own album id (`idAlbum`).
    pub audiodb_album_id: Option<String>,
    /// The album artist's MusicBrainz id as TheAudioDB has it
    /// (`strMusicBrainzArtistID`).
    pub musicbrainz_artist_id: Option<String>,
    /// The album's MusicBrainz release-group id as TheAudioDB has it
    /// (`strMusicBrainzID`).
    pub musicbrainz_release_group_id: Option<String>,
    /// Artwork (thumb→Primary, CD art→Disc).
    pub images: Vec<TmdbImage>,
}

// ---- wire DTOs -------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ArtistResult {
    artists: Option<Vec<ArtistWire>>,
}

#[derive(Debug, Deserialize)]
struct ArtistWire {
    #[serde(rename = "strArtist")]
    name: Option<String>,
    #[serde(rename = "strWebsite")]
    website: Option<String>,
    #[serde(rename = "strGenre")]
    genre: Option<String>,
    #[serde(rename = "strSubGenre")]
    sub_genre: Option<String>,
    #[serde(rename = "intFormedYear")]
    formed_year: Option<String>,
    #[serde(rename = "strCountry")]
    country: Option<String>,
    #[serde(rename = "idArtist")]
    id: Option<String>,
    #[serde(rename = "strMusicBrainzID")]
    musicbrainz_id: Option<String>,
    #[serde(rename = "strArtistThumb")]
    thumb: Option<String>,
    #[serde(rename = "strArtistLogo")]
    logo: Option<String>,
    #[serde(rename = "strArtistBanner")]
    banner: Option<String>,
    #[serde(rename = "strArtistFanart")]
    fanart: Option<String>,
    #[serde(rename = "strArtistFanart2")]
    fanart2: Option<String>,
    #[serde(rename = "strArtistFanart3")]
    fanart3: Option<String>,
    /// Every other field, among them the `strBiography{…}` texts.
    #[serde(flatten)]
    rest: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize)]
struct AlbumResult {
    album: Option<Vec<AlbumWire>>,
}

#[derive(Debug, Deserialize)]
struct AlbumWire {
    #[serde(rename = "strAlbum")]
    name: Option<String>,
    #[serde(rename = "intYearReleased")]
    year: Option<String>,
    #[serde(rename = "strGenre")]
    genre: Option<String>,
    #[serde(rename = "strArtist")]
    artist: Option<String>,
    #[serde(rename = "idArtist")]
    artist_id: Option<String>,
    #[serde(rename = "idAlbum")]
    album_id: Option<String>,
    #[serde(rename = "strMusicBrainzArtistID")]
    musicbrainz_artist_id: Option<String>,
    #[serde(rename = "strMusicBrainzID")]
    musicbrainz_id: Option<String>,
    #[serde(rename = "strAlbumThumb")]
    thumb: Option<String>,
    #[serde(rename = "strAlbumCDart")]
    cd_art: Option<String>,
    /// Every other field, among them the `strDescription{…}` texts.
    #[serde(flatten)]
    rest: BTreeMap<String, Value>,
}

/// A TheAudioDb client. Cheap to clone (wraps a [`reqwest::Client`]).
#[derive(Debug)]
pub struct AudioDbClient {
    http: reqwest::Client,
    limiter: RateLimiter,
    base_url: String,
    /// The server's cache directory, when the composition root wired one
    /// ([`Self::with_cache_dir`]); without it every lookup is a request.
    cache_dir: Option<DirectoryPath>,
    /// The AudioDB plugin's dashboard settings (`ReplaceAlbumName`).
    plugin: crate::plugin_config::ConfigSource,
}

impl Default for AudioDbClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDbClient {
    /// A client using the built-in free key.
    #[must_use]
    pub fn new() -> Self {
        Self {
            http: crate::http_client::client(),
            limiter: RateLimiter::new("audiodb"),
            base_url: API_BASE.to_owned(),
            cache_dir: None,
            plugin: crate::plugin_config::ConfigSource::new(),
        }
    }

    /// Binds the plugin manager, making the AudioDB settings page's
    /// `ReplaceAlbumName` live. Called once by the composition root.
    pub fn attach_plugin_manager(
        &self,
        plugins: std::sync::Arc<dyn ferrofin_traits::plugins::PluginManager>,
    ) {
        self.plugin.attach(plugins);
    }

    /// Points the client at `base_url` (a mock server in tests).
    #[must_use]
    pub fn with_base_url(base_url: &str) -> Self {
        Self {
            http: crate::http_client::client(),
            limiter: RateLimiter::new("audiodb"),
            base_url: base_url.to_owned(),
            cache_dir: None,
            plugin: crate::plugin_config::ConfigSource::new(),
        }
    }

    /// Keeps the answers to lookups by id under `dir`, the server's cache
    /// directory, where Jellyfin keeps them: `audiodb-artist/{id}/artist.json`
    /// and `audiodb-album/{id}/album.json`.
    #[must_use]
    pub fn with_cache_dir(mut self, dir: impl Into<DirectoryPath>) -> Self {
        self.cache_dir = Some(dir.into());
        self
    }

    /// The answer to `path`, asked every time.
    async fn fetch<T: DeserializeOwned>(&self, path: &str, key: &str, value: &str) -> Option<T> {
        self.limiter
            .get_json(self.request(path, key, value), Duration::ZERO)
            .await
    }

    /// The answer to `path` for `id`, from its file while that was written
    /// within [`RESPONSE_CACHE_TTL`], else asked and kept there. `kind`
    /// (`artist` or `album`) names the file.
    async fn fetch_cached<T: DeserializeOwned>(
        &self,
        path: &str,
        kind: &str,
        id: &str,
    ) -> Option<T> {
        let file = self.cache_file(kind, id);
        let cache = file.as_deref().map(|file| (file, RESPONSE_CACHE_TTL));
        self.limiter
            .get_json_cached(self.request(path, "i", id), Duration::ZERO, cache)
            .await
    }

    fn request(&self, path: &str, key: &str, value: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{}{path}", self.base_url))
            .query(&[(key, value)])
    }

    /// The file `id`'s answer is kept in (C# `GetArtistInfoPath` and
    /// `GetAlbumInfoPath`), when a cache directory is wired and the id is only
    /// ASCII alphanumerics and `-`, as MusicBrainz's and TheAudioDB's are, so
    /// a stored id can never name a path outside the directory.
    fn cache_file(&self, kind: &str, id: &str) -> Option<PathBuf> {
        let dir = self.cache_dir.as_ref()?;
        let safe = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        safe.then(|| dir.join(format!("audiodb-{kind}/{id}/{kind}.json")))
    }

    /// Artist metadata + artwork (`AudioDbArtistProvider.GetArtist`): by the
    /// MusicBrainz artist id, else by TheAudioDB's own artist id
    /// (`EnsureArtistInfoByAudioDbId`); the first artist of the answer.
    pub async fn artist(
        &self,
        musicbrainz_id: Option<&str>,
        audiodb_id: Option<&str>,
    ) -> Option<AudioDbArtist> {
        let (path, id) = match given(musicbrainz_id) {
            Some(id) => ("/artist-mb.php", id),
            None => ("/artist.php", given(audiodb_id)?),
        };
        let answer = self.fetch_cached(path, "artist", id).await;
        artists(answer).into_iter().next()
    }

    /// The artists of an "Identify" search
    /// (`AudioDbArtistProvider.GetSearchResults`): every artist under the
    /// artist's own TheAudioDB id, else under its MusicBrainz id, else every
    /// one a search by its name finds. A lookup that finds nothing does not
    /// go on to the next. Only the answer to a MusicBrainz id is kept on disk.
    pub async fn search_artists(
        &self,
        audiodb_id: Option<&str>,
        musicbrainz_id: Option<&str>,
        name: Option<&str>,
    ) -> Vec<AudioDbArtist> {
        artists(if let Some(id) = given(audiodb_id) {
            self.fetch("/artist.php", "i", id).await
        } else if let Some(id) = given(musicbrainz_id) {
            self.fetch_cached("/artist-mb.php", "artist", id).await
        } else if let Some(name) = given(name) {
            self.fetch("/search.php", "s", name).await
        } else {
            None
        })
    }

    /// Album metadata + artwork by MusicBrainz release-group id.
    pub async fn album(&self, mb_release_group_id: &str) -> Option<AudioDbAlbum> {
        let result: AlbumResult = self
            .fetch_cached("/album-mb.php", "album", mb_release_group_id)
            .await?;
        let wire = result.album?.into_iter().next()?;
        let mut images = Vec::new();
        push_image(&mut images, wire.thumb, ImageType::Primary);
        push_image(&mut images, wire.cd_art, ImageType::Disc);
        // `if (Plugin.Instance.Configuration.ReplaceAlbumName &&
        //     !string.IsNullOrWhiteSpace(result.strAlbum)) item.Album = result.strAlbum;`
        // — off by default; handed back as the album's name (see
        // `AudioDbAlbum::name`, an accepted divergence). The blank guard is
        // upstream's, not a convenience: AudioDB returns `""` for albums it
        // has no title for and wiping a scanned album's name with it would be
        // data loss.
        let cfg: crate::plugin_config::AudioDbConfig =
            self.plugin.load(crate::builtin_plugins::AUDIODB.id).await;
        Some(AudioDbAlbum {
            name: if cfg.replace_album_name {
                non_blank(wire.name)
            } else {
                None
            },
            descriptions: localized_texts(&wire.rest, "strDescription"),
            year: wire.year.as_deref().and_then(|y| y.trim().parse().ok()),
            genre: non_blank(wire.genre),
            artist: non_blank(wire.artist),
            audiodb_artist_id: non_blank(wire.artist_id),
            audiodb_album_id: non_blank(wire.album_id),
            musicbrainz_artist_id: non_blank(wire.musicbrainz_artist_id),
            musicbrainz_release_group_id: non_blank(wire.musicbrainz_id),
            images,
        })
    }
}

/// Every artist of an answer, none when the request failed.
fn artists(answer: Option<ArtistResult>) -> Vec<AudioDbArtist> {
    answer
        .and_then(|answer| answer.artists)
        .unwrap_or_default()
        .into_iter()
        .map(AudioDbArtist::from_wire)
        .collect()
}

/// Pushes an artwork URL as a [`TmdbImage`] of `image_type`, skipping blanks.
fn push_image(out: &mut Vec<TmdbImage>, url: Option<String>, image_type: ImageType) {
    if let Some(url) = url.filter(|u| !u.trim().is_empty()) {
        out.push(TmdbImage {
            thumbnail_url: None,
            image_type,
            url,
            width: None,
            height: None,
            community_rating: None,
            vote_count: None,
            language: None,
        });
    }
}

impl AudioDbArtist {
    /// One artist of an answer, as `ProcessResult`, `ToRemoteSearchResult`
    /// and `AudioDbArtistImageProvider.GetImages` read it.
    fn from_wire(wire: ArtistWire) -> Self {
        let mut images = Vec::new();
        let thumb = wire.thumb.clone();
        push_image(&mut images, wire.thumb, ImageType::Primary);
        push_image(&mut images, wire.logo, ImageType::Logo);
        push_image(&mut images, wire.banner, ImageType::Banner);
        push_image(&mut images, wire.fanart, ImageType::Backdrop);
        push_image(&mut images, wire.fanart2, ImageType::Backdrop);
        push_image(&mut images, wire.fanart3, ImageType::Backdrop);
        Self {
            name: wire.name,
            thumb,
            website: non_blank(wire.website),
            biographies: localized_texts(&wire.rest, "strBiography"),
            genre: non_blank(wire.genre),
            sub_genre: non_blank(wire.sub_genre),
            // `int.TryParse(result.intFormedYear, NumberStyles.Integer, …)`.
            formed_year: wire
                .formed_year
                .as_deref()
                .and_then(|y| y.trim().parse().ok()),
            country: non_blank(wire.country),
            audiodb_id: non_blank(wire.id),
            musicbrainz_id: non_blank(wire.musicbrainz_id),
            images,
        }
    }

    /// The biography for an item in `language` and its `ResultLanguage`
    /// (`AudioDbArtistProvider.ProcessResult`/`GetBiography`): the text in the
    /// language's subtag when TheAudioDB has it, marked with that subtag, else
    /// the English text marked `"en"`; HTML stripped, `None` when blank.
    #[must_use]
    pub fn biography(&self, language: Option<&str>) -> (Option<String>, String) {
        localized(&self.biographies, language)
    }
}

impl AudioDbAlbum {
    /// The description for an item in `language` and its `ResultLanguage`
    /// (`AudioDbAlbumProvider.ProcessResult`/`GetDescription`): the text in the
    /// language's subtag when TheAudioDB has it, marked with that subtag, else
    /// the English text marked `"en"`; HTML stripped, `None` when blank.
    #[must_use]
    pub fn description(&self, language: Option<&str>) -> (Option<String>, String) {
        localized(&self.descriptions, language)
    }
}

/// The non-blank `{prefix}{suffix}` text fields of a TheAudioDB answer, keyed
/// by suffix (`""` for the unsuffixed English text, `"EN"`, `"DE"`, …).
fn localized_texts(rest: &BTreeMap<String, Value>, prefix: &str) -> BTreeMap<String, String> {
    rest.iter()
        .filter_map(|(key, value)| {
            let suffix = key.strip_prefix(prefix)?;
            let text = value.as_str().filter(|text| !text.trim().is_empty())?;
            Some((suffix.to_owned(), text.to_owned()))
        })
        .collect()
}

/// v12.2 `ProcessResult` with `GetBiography`/`GetDescription`
/// (jellyfin/jellyfin#17619): the text in the requested language's subtag
/// when TheAudioDB has it, with that subtag as the answer's `ResultLanguage`;
/// otherwise the English text (`…EN`, else the unsuffixed field), marked
/// `"en"` so it does not block a provider further down the list that can serve
/// the requested language. HTML is stripped (`StripHtml`). If the localized
/// text strips to nothing, the answer is no overview and there is no English
/// fallback. Upstream stores `""` in that case; `None` here has the same
/// effect, because the merge treats both as empty (`IsNullOrEmpty`).
fn localized(texts: &BTreeMap<String, String>, language: Option<&str>) -> (Option<String>, String) {
    let subtag = language
        .filter(|language| !language.is_empty())
        .map(crate::metadata_merge::language_subtag);
    let suffix = match subtag.as_deref() {
        Some("de") => Some("DE"),
        Some("en") => Some("EN"),
        Some("es") => Some("ES"),
        Some("fr") => Some("FR"),
        Some("he") => Some("IL"),
        Some("hu") => Some("HU"),
        Some("it") => Some("IT"),
        Some("ja") => Some("JP"),
        Some("nl") => Some("NL"),
        Some("no" | "nb" | "nn") => Some("NO"),
        Some("pl") => Some("PL"),
        Some("pt") => Some("PT"),
        Some("ru") => Some("RU"),
        Some("sv") => Some("SE"),
        Some("zh") => Some("CN"),
        _ => None,
    };
    let stripped = |text: &String| {
        Some(ferrofin_common::extensions::strip_html(text)).filter(|text| !text.is_empty())
    };
    if let (Some(suffix), Some(subtag)) = (suffix, subtag)
        && let Some(text) = texts.get(suffix)
    {
        return (stripped(text), subtag);
    }
    (
        texts.get("EN").or_else(|| texts.get("")).and_then(stripped),
        "en".to_owned(),
    )
}

/// `Some(s)` when `s` is non-blank, else `None`.
fn non_blank(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.trim().is_empty())
}

/// `s` when it is given and non-blank (`string.IsNullOrWhiteSpace`).
fn given(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artist_parses_bio_genre_and_images() {
        let r: ArtistResult = serde_json::from_str(
            r#"{"artists":[{
              "strArtist":"Miles Davis",
              "strBiographyEN":"A jazz trumpeter.",
              "strGenre":"Jazz",
              "strArtistThumb":"/thumb.jpg",
              "strArtistLogo":"",
              "strArtistFanart":"/fan1.jpg",
              "strArtistFanart2":"/fan2.jpg"
            }]}"#,
        )
        .expect("artist");
        let wire = r.artists.unwrap().into_iter().next().unwrap();
        let mut images = Vec::new();
        push_image(&mut images, wire.thumb, ImageType::Primary);
        push_image(&mut images, wire.logo, ImageType::Logo); // blank → skipped
        push_image(&mut images, wire.fanart, ImageType::Backdrop);
        push_image(&mut images, wire.fanart2, ImageType::Backdrop);
        assert_eq!(images.len(), 3);
        assert_eq!(images[0].image_type, ImageType::Primary);
        assert_eq!(images[1].image_type, ImageType::Backdrop);
        assert_eq!(
            localized_texts(&wire.rest, "strBiography")
                .get("EN")
                .map(String::as_str),
            Some("A jazz trumpeter.")
        );
        assert_eq!(non_blank(wire.genre).as_deref(), Some("Jazz"));
    }

    #[test]
    fn album_parses_year_and_cd_art() {
        let r: AlbumResult = serde_json::from_str(
            r#"{"album":[{
              "strAlbum":"Kind of Blue",
              "intYearReleased":"1959",
              "strGenre":"Jazz",
              "strDescriptionEN":"Seminal.",
              "strAlbumThumb":"/cover.jpg",
              "strAlbumCDart":"/cd.png"
            }]}"#,
        )
        .expect("album");
        let wire = r.album.unwrap().into_iter().next().unwrap();
        assert_eq!(
            wire.year.as_deref().and_then(|y| y.parse::<i32>().ok()),
            Some(1959)
        );
        let mut images = Vec::new();
        push_image(&mut images, wire.thumb, ImageType::Primary);
        push_image(&mut images, wire.cd_art, ImageType::Disc);
        assert_eq!(images.len(), 2);
        assert_eq!(images[1].image_type, ImageType::Disc);
    }

    #[test]
    fn empty_result_is_none() {
        let r: ArtistResult = serde_json::from_str(r#"{"artists":null}"#).expect("null");
        assert!(r.artists.is_none());
    }

    #[tokio::test]
    async fn artist_and_album_over_mock_server() {
        use crate::mock_http::MockServer;
        let server = MockServer::start(vec![
            (
                "/artist-mb.php",
                r#"{"artists":[{"strArtist":"Miles Davis","strBiographyEN":"Trumpeter.",
                    "strGenre":"Jazz","strSubGenre":"Bebop","intFormedYear":"1944",
                    "strCountry":"Alton, Illinois","idArtist":"111239",
                    "strMusicBrainzID":"561d854a-6a28-4aa7-8c99-323e6ce46c2a",
                    "strArtistThumb":"/t.jpg","strArtistFanart":"/f.jpg"}]}"#
                    .to_owned(),
            ),
            (
                "/album-mb.php",
                r#"{"album":[{"strAlbum":"Kind of Blue","intYearReleased":"1959","strGenre":"Jazz",
                    "strArtist":"Miles Davis","idArtist":"111239","idAlbum":"2109614",
                    "strMusicBrainzArtistID":"561d854a-6a28-4aa7-8c99-323e6ce46c2a",
                    "strMusicBrainzID":"8e8a594f-2175-3d0d-9f10-5ab6e5d3ec59",
                    "strDescriptionEN":"Seminal.","strAlbumThumb":"/c.jpg","strAlbumCDart":"/cd.jpg"}]}"#
                    .to_owned(),
            ),
        ])
        .await;
        let c = AudioDbClient::with_base_url(&server.base_url);

        let a = c.artist(Some("mb-artist"), None).await.expect("artist");
        assert_eq!(a.biography(None).0.as_deref(), Some("Trumpeter."));
        assert_eq!(a.genre.as_deref(), Some("Jazz"));
        assert_eq!(a.sub_genre.as_deref(), Some("Bebop"));
        assert_eq!(a.formed_year, Some(1944));
        assert_eq!(a.country.as_deref(), Some("Alton, Illinois"));
        assert_eq!(a.audiodb_id.as_deref(), Some("111239"));
        assert_eq!(
            a.musicbrainz_id.as_deref(),
            Some("561d854a-6a28-4aa7-8c99-323e6ce46c2a")
        );
        assert_eq!(a.images.len(), 2);

        let al = c.album("mb-rg").await.expect("album");
        assert_eq!(al.year, Some(1959));
        assert_eq!(al.description(None).0.as_deref(), Some("Seminal."));
        assert_eq!(al.artist.as_deref(), Some("Miles Davis"));
        assert_eq!(al.audiodb_artist_id.as_deref(), Some("111239"));
        assert_eq!(al.audiodb_album_id.as_deref(), Some("2109614"));
        assert_eq!(
            al.musicbrainz_artist_id.as_deref(),
            Some("561d854a-6a28-4aa7-8c99-323e6ce46c2a")
        );
        assert_eq!(
            al.musicbrainz_release_group_id.as_deref(),
            Some("8e8a594f-2175-3d0d-9f10-5ab6e5d3ec59")
        );
        assert_eq!(al.images.len(), 2);

        // A different server returning empty → None.
        let empty = MockServer::always(r#"{"artists":null}"#).await;
        assert!(
            AudioDbClient::with_base_url(&empty.base_url)
                .artist(Some("x"), None)
                .await
                .is_none()
        );
    }

    /// `GetArtist`: the MusicBrainz id first, else TheAudioDB's own id
    /// (`artist.php`), else nothing asked; the name, home page and raw thumb
    /// ride along. `GetSearchResults`: TheAudioDB's id, else the MusicBrainz
    /// id, else the name, each answered whole and none falling through.
    #[tokio::test]
    async fn an_artist_is_found_by_either_id_or_searched_by_name() {
        use crate::mock_http::MockServer;
        let server = MockServer::start(vec![
            (
                "/artist.php",
                r#"{"artists":[{"idArtist":"113159","strArtist":"Miles Davis",
                    "strWebsite":"www.milesdavis.com/fr","strArtistThumb":""}]}"#
                    .to_owned(),
            ),
            ("/artist-mb.php", r#"{"artists":null}"#.to_owned()),
            (
                "/search.php",
                r#"{"artists":[{"strArtist":"Miles Davis"},{"strArtist":"Miles Davis Quintet"}]}"#
                    .to_owned(),
            ),
        ])
        .await;
        let c = AudioDbClient::with_base_url(&server.base_url);

        let artist = c.artist(None, Some("113159")).await.expect("by its id");
        assert_eq!(artist.name.as_deref(), Some("Miles Davis"));
        assert_eq!(artist.website.as_deref(), Some("www.milesdavis.com/fr"));
        assert_eq!(artist.thumb.as_deref(), Some(""));
        assert_eq!(artist.images, Vec::<TmdbImage>::new());
        assert!(c.artist(Some("mb"), Some("113159")).await.is_none());
        assert!(c.artist(Some(" "), None).await.is_none());

        let names = |artists: Vec<AudioDbArtist>| {
            artists
                .into_iter()
                .filter_map(|a| a.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(c.search_artists(None, None, Some("Miles Davis")).await),
            ["Miles Davis", "Miles Davis Quintet"]
        );
        assert_eq!(
            names(
                c.search_artists(Some("113159"), Some("mb"), Some("x"))
                    .await
            ),
            ["Miles Davis"]
        );
        assert_eq!(
            c.search_artists(None, Some("mb"), Some("x")).await,
            Vec::new()
        );
        assert_eq!(
            c.search_artists(Some(""), None, Some(" ")).await,
            Vec::new()
        );
        assert_eq!(
            server.query_values("/artist.php", "i"),
            ["113159", "113159"]
        );
        assert_eq!(server.query_values("/artist-mb.php", "i"), ["mb", "mb"]);
        assert_eq!(server.query_values("/search.php", "s"), ["Miles Davis"]);
    }

    /// `EnsureArtistInfo`, `EnsureArtistInfoByAudioDbId` and `EnsureInfo`
    /// (v12.4): an answer to a lookup by id, "not found" included, is kept in
    /// Jellyfin's layout and reused while it was written within two days, by
    /// the metadata, the images and the search by MusicBrainz id alike. A
    /// search by name or by TheAudioDB's own id is asked every time.
    #[tokio::test]
    async fn answers_by_id_are_kept_on_disk_for_two_days() {
        use crate::mock_http::MockServer;
        use std::time::{Duration, SystemTime};
        let cache = tempfile::tempdir().expect("cache");
        let server = MockServer::start(vec![
            ("/artist-mb.php?i=unknown", r#"{"artists":null}"#.to_owned()),
            (
                "/artist",
                r#"{"artists":[{"strArtist":"Miles Davis"}]}"#.to_owned(),
            ),
            (
                "/search.php",
                r#"{"artists":[{"strArtist":"Miles Davis"}]}"#.to_owned(),
            ),
            (
                "/album-mb.php",
                r#"{"album":[{"strGenre":"Jazz"}]}"#.to_owned(),
            ),
        ])
        .await;
        let c = AudioDbClient::with_base_url(&server.base_url)
            .with_cache_dir(cache.path().to_path_buf());

        for _ in 0..2 {
            assert!(c.artist(Some("mb-1"), None).await.is_some());
            assert_eq!(c.search_artists(None, Some("mb-1"), None).await.len(), 1);
            assert!(c.artist(None, Some("113159")).await.is_some());
            assert!(c.artist(Some("unknown"), None).await.is_none());
            assert!(c.album("rg-1").await.is_some());
        }
        assert_eq!(
            server.query_values("/artist-mb.php", "i"),
            ["mb-1", "unknown"]
        );
        assert_eq!(server.query_values("/artist.php", "i"), ["113159"]);
        assert_eq!(server.query_values("/album-mb.php", "i"), ["rg-1"]);
        let artist_file = cache.path().join("audiodb-artist/mb-1/artist.json");
        assert_eq!(
            std::fs::read_to_string(&artist_file).expect("artist"),
            r#"{"artists":[{"strArtist":"Miles Davis"}]}"#
        );
        assert!(
            cache
                .path()
                .join("audiodb-artist/113159/artist.json")
                .is_file()
        );
        let album_file = cache.path().join("audiodb-album/rg-1/album.json");
        assert!(album_file.is_file());

        // `FetchArtists`: never from disk, though 113159 is there.
        for _ in 0..2 {
            assert_eq!(c.search_artists(Some("113159"), None, None).await.len(), 1);
            assert_eq!(c.search_artists(None, None, Some("Miles")).await.len(), 1);
        }
        assert_eq!(server.query_values("/artist.php", "i").len(), 3);
        assert_eq!(server.query_values("/search.php", "s").len(), 2);

        // Kept up to two days (`TotalDays <= 2`), asked again after.
        let written = |file: &std::path::Path, hours: u64| {
            std::fs::File::options()
                .write(true)
                .open(file)
                .expect("open")
                .set_modified(SystemTime::now() - Duration::from_hours(hours))
                .expect("age");
        };
        written(&artist_file, 47);
        written(&album_file, 47);
        assert!(c.artist(Some("mb-1"), None).await.is_some());
        assert!(c.album("rg-1").await.is_some());
        assert_eq!(server.query_values("/artist-mb.php", "i").len(), 2);
        assert_eq!(server.query_values("/album-mb.php", "i").len(), 1);
        written(&artist_file, 49);
        written(&album_file, 49);
        for _ in 0..2 {
            assert!(c.artist(Some("mb-1"), None).await.is_some());
            assert!(c.album("rg-1").await.is_some());
        }
        assert_eq!(server.query_values("/artist-mb.php", "i").len(), 3);
        assert_eq!(server.query_values("/album-mb.php", "i").len(), 2);

        // TheAudioDB down: what is kept still answers.
        drop(server);
        assert!(c.artist(Some("mb-1"), None).await.is_some());
        assert!(c.album("rg-1").await.is_some());
    }

    /// A file cut short by a crash is asked for again and written anew; one
    /// written "in the future" (the clock was set back) is still reused, as
    /// C#'s negative age is.
    #[tokio::test]
    async fn a_file_that_does_not_parse_is_asked_for_again() {
        use crate::mock_http::MockServer;
        const ANSWER: &str = r#"{"artists":[{"strArtist":"Miles Davis"}]}"#;
        let cache = tempfile::tempdir().expect("cache");
        let file = cache.path().join("audiodb-artist/mb-1/artist.json");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        std::fs::write(&file, &ANSWER[..12]).expect("cut short");
        let server = MockServer::always(ANSWER).await;
        let c = AudioDbClient::with_base_url(&server.base_url)
            .with_cache_dir(cache.path().to_path_buf());

        assert!(c.artist(Some("mb-1"), None).await.is_some());
        assert_eq!(std::fs::read_to_string(&file).expect("artist"), ANSWER);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(std::time::SystemTime::now() + Duration::from_hours(72))
            .expect("future");
        assert!(c.artist(Some("mb-1"), None).await.is_some());
        assert_eq!(server.query_values("/artist-mb.php", "i"), ["mb-1"]);
    }

    /// An answer that is no artist or album answer, or no success, is a failed
    /// request and is not kept (`AudioDbAlbumProvider.DownloadInfo` keeps
    /// either).
    #[tokio::test]
    async fn a_failed_answer_is_not_kept() {
        use crate::mock_http::MockServer;
        let cache = tempfile::tempdir().expect("cache");
        let page = MockServer::always("<html>").await;
        let refused = MockServer::start_raw(vec![
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec(),
        ])
        .await;
        for server in [&page, &refused] {
            let c = AudioDbClient::with_base_url(&server.base_url)
                .with_cache_dir(cache.path().to_path_buf());
            let (found, failures) = crate::rate_limit::count_request_failures(async {
                (
                    c.artist(Some("mb-1"), None).await,
                    c.album("rg-1").await.is_some(),
                )
            })
            .await;
            assert_eq!((found, failures), ((None, false), 2));
        }
        assert_eq!(std::fs::read_dir(cache.path()).expect("cache").count(), 0);
    }

    /// An id is free text a client or an NFO supplies: one that could name a
    /// path outside the cache directory is asked every time and kept nowhere.
    #[tokio::test]
    async fn an_id_that_is_a_path_is_never_kept() {
        use crate::mock_http::MockServer;
        let root = tempfile::tempdir().expect("root");
        let server = MockServer::always(r#"{"artists":[{}],"album":[{}]}"#).await;
        let c = AudioDbClient::with_base_url(&server.base_url)
            .with_cache_dir(root.path().join("cache"));
        let absolute = root.path().join("absolute").display().to_string();
        let hostile = [
            "../../escaped",
            "..",
            ".",
            "a/b",
            "a\\b",
            "C:x",
            "a\0b",
            &absolute,
        ];
        for id in hostile {
            for _ in 0..2 {
                assert!(c.artist(Some(id), None).await.is_some(), "{id:?}");
                assert!(c.artist(None, Some(id)).await.is_some(), "{id:?}");
                assert!(c.album(id).await.is_some(), "{id:?}");
            }
        }
        for path in ["/artist-mb.php", "/artist.php", "/album-mb.php"] {
            assert_eq!(server.query_values(path, "i").len(), 2 * hostile.len());
        }
        assert_eq!(std::fs::read_dir(root.path()).expect("root").count(), 0);
        assert_eq!(c.cache_file("album", ""), None);
    }

    /// TheAudioDB now returns its English text unsuffixed (`strBiography`,
    /// `strDescription`); the `…EN` keys are gone (jellyfin/jellyfin#16606,
    /// #17081). A live answer in that shape still yields the overview.
    #[tokio::test]
    async fn the_unsuffixed_english_text_is_the_overview() {
        use crate::mock_http::MockServer;
        let server = MockServer::start(vec![
            (
                "/artist-mb.php",
                r#"{"artists":[{"strArtist":"A","strBiography":"English bio.",
                    "strBiographyDE":null}]}"#
                    .to_owned(),
            ),
            (
                "/album-mb.php",
                r#"{"album":[{"strAlbum":"B","strDescription":"English text."}]}"#.to_owned(),
            ),
        ])
        .await;
        let c = AudioDbClient::with_base_url(&server.base_url);
        let artist = c.artist(Some("mb-artist"), None).await.expect("artist");
        assert_eq!(
            artist.biography(Some("en-US")),
            (Some("English bio.".to_owned()), "en".to_owned())
        );
        let album = c.album("mb-rg").await.expect("album");
        assert_eq!(
            album.description(None),
            (Some("English text.".to_owned()), "en".to_owned())
        );
    }

    /// A text per field TheAudioDB fills, the suffix as its text; `EN` and the
    /// unsuffixed English differ so the precedence between them shows.
    fn every_language() -> BTreeMap<String, String> {
        [
            "EN", "DE", "ES", "FR", "IL", "HU", "IT", "JP", "NL", "NO", "PL", "PT", "RU", "SE",
            "CN",
        ]
        .into_iter()
        .map(|suffix| (suffix.to_owned(), suffix.to_owned()))
        .chain([(String::new(), "<p>Unsuffixed</p>".to_owned())])
        .collect()
    }

    /// `GetBiography`'s language table (v12.2 `AudioDbArtistProvider.cs:256-275`,
    /// `GetDescription` alike): the subtag picks the field and is the answer's
    /// language; any other language gets the English text (`…EN` first),
    /// marked `en`.
    #[rstest::rstest]
    #[case(Some("de"), "DE", "de")]
    #[case(Some("en"), "EN", "en")]
    #[case(Some("es"), "ES", "es")]
    #[case(Some("fr"), "FR", "fr")]
    #[case(Some("he"), "IL", "he")]
    #[case(Some("hu"), "HU", "hu")]
    #[case(Some("it"), "IT", "it")]
    #[case(Some("ja"), "JP", "ja")]
    #[case(Some("nl"), "NL", "nl")]
    #[case(Some("no"), "NO", "no")]
    #[case(Some("nb"), "NO", "nb")]
    #[case(Some("nn"), "NO", "nn")]
    #[case(Some("pl"), "PL", "pl")]
    #[case(Some("pt"), "PT", "pt")]
    #[case(Some("ru"), "RU", "ru")]
    #[case(Some("sv"), "SE", "sv")]
    #[case(Some("zh"), "CN", "zh")]
    #[case(Some("de-DE"), "DE", "de")]
    #[case(Some("ZH-cn"), "CN", "zh")]
    #[case(Some("ko"), "EN", "en")]
    #[case(None, "EN", "en")]
    #[case(Some(""), "EN", "en")]
    fn the_text_follows_the_items_language(
        #[case] language: Option<&str>,
        #[case] text: &str,
        #[case] result_language: &str,
    ) {
        assert_eq!(
            localized(&every_language(), language),
            (Some(text.to_owned()), result_language.to_owned())
        );
    }

    /// The English fallback without `…EN` is the unsuffixed text, HTML
    /// stripped; a language TheAudioDB has no text in, `en` included, falls
    /// back to it. A localized text that strips to nothing is no overview,
    /// with no fallback, as upstream's `ProcessResult` (it stores `""`).
    #[test]
    fn without_en_the_unsuffixed_text_is_the_english_one() {
        let mut texts = every_language();
        texts.remove("EN");
        texts.remove("FR");
        texts.insert("DE".to_owned(), "<br/>".to_owned());
        let english = (Some("Unsuffixed".to_owned()), "en".to_owned());
        assert_eq!(localized(&texts, Some("en")), english);
        assert_eq!(localized(&texts, Some("fr-CA")), english);
        assert_eq!(localized(&texts, None), english);
        assert_eq!(localized(&texts, Some("de")), (None, "de".to_owned()));
    }

    #[tokio::test]
    #[ignore = "hits the live TheAudioDb API; run with --ignored"]
    async fn live_miles_davis_artist() {
        // Miles Davis's MusicBrainz artist id.
        let a = AudioDbClient::new()
            .artist(Some("561d854a-6a28-4aa7-8c99-323e6ce46c2a"), None)
            .await;
        let a = a.expect("artist");
        assert!(a.biography(None).0.is_some());
        assert!(!a.images.is_empty(), "{:?}", a.images);
    }
}

#[cfg(test)]
mod quota_tests {
    use super::*;
    use crate::mock_http::MockServer;
    use crate::rate_limit::LimitedRequest as _;

    #[tokio::test]
    async fn api_quota_blocks_its_own_client_without_blocking_another_provider() {
        let server = MockServer::with_headers(
            vec![("/", "{}".to_owned())],
            "X-RateLimit-Remaining: 0\r\nX-RateLimit-Reset-In: 120\r\n",
        )
        .await;
        let client = AudioDbClient::with_base_url(&server.base_url);
        let first: Option<serde_json::Value> = client.fetch("/artist-mb.php", "i", "id").await;
        assert!(first.is_some());
        let second: Option<serde_json::Value> = client.fetch("/artist-mb.php", "i", "id").await;
        assert!(second.is_none());
        // An independently constructed provider can use the same test origin.
        let other = RateLimiter::new("fanart");
        assert!(
            reqwest::Client::new()
                .get(&server.base_url)
                .send_limited(&other)
                .await
                .is_ok()
        );
    }

    /// gl-76: a provider request names the server and offers compression, as
    /// upstream's `NamedClient.Default` does, and a compressed answer is
    /// decoded.
    #[tokio::test]
    async fn a_lookup_names_the_server_and_takes_a_compressed_answer() {
        // `{"ok":true}`, gzipped.
        const GZIPPED: [u8; 31] = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xab, 0x56, 0xca, 0xcf,
            0x56, 0xb2, 0x2a, 0x29, 0x2a, 0x4d, 0xad, 0x05, 0x00, 0x90, 0x5f, 0xd4, 0xa7, 0x0b,
            0x00, 0x00, 0x00,
        ];
        let server = MockServer::start_raw(vec![MockServer::raw_ok(
            "Content-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: 31\r\n",
            &GZIPPED,
        )])
        .await;
        let client = AudioDbClient::with_base_url(&server.base_url);

        let answer: Option<serde_json::Value> = client.fetch("/artist-mb.php", "i", "id").await;

        assert_eq!(answer, Some(serde_json::json!({"ok": true})));
        let head = &server.heads()[0];
        let agent = format!("user-agent: {}\r\n", ferrofin_health::USER_AGENT);
        assert!(head.contains(&agent.to_ascii_lowercase()), "{head}");
        let encodings = head
            .lines()
            .find_map(|line| line.strip_prefix("accept-encoding: "))
            .unwrap_or_default();
        for encoding in ["gzip", "deflate", "br"] {
            assert!(encodings.contains(encoding), "{head}");
        }
    }
}
