//! Metadata providers for Ferrofin — port of `MediaBrowser.Providers`
//! (+ `XbmcMetadata` NFO, `LocalMetadata`).
//!
//! Ports the `ProviderManager` (implements the `ferrofin-traits` trait), the
//! provider framework, `FFProbeVideoInfo`'s dummy chapters, and local NFO
//! metadata. The remote providers (TMDB/TVDB/OMDb/fanart/MusicBrainz/AudioDb/
//! Studio Images/OpenSubtitles/LrcLib) are compiled in unconditionally and
//! gated at runtime by the per-library fetcher checkboxes, using shared keys
//! where required.

pub mod audiodb;
pub mod books;
pub mod builtin_plugins;
pub mod cached_media_segment_provider;
pub mod chapter_names;
pub mod container_types;
pub mod container_xml;
pub mod destination;
pub mod episode;
pub mod error;
pub mod external_ids;
pub mod fanart;
mod guarded_http;
mod http_client;
mod image_download;
pub mod image_metadata;
pub mod image_policy;
pub mod image_save;
pub mod library_options;
pub mod listenbrainz;
pub mod local_images;
pub mod local_xml;
#[cfg(test)]
mod log_capture;
pub mod long_text;
pub mod lrclib;
pub mod mediainfo;
pub mod metadata_merge;
pub mod metrics;
#[cfg(test)]
mod mock_http;
pub mod musicbrainz;
pub mod nfo_save;
pub mod omdb;
pub mod opensubtitles;
pub mod playlist_file;
pub mod plugin_config;
pub mod provider_manager;
pub mod rate_limit;
pub mod refresh_plan;
pub mod remote_fold;
pub mod remote_images;
pub mod season;
pub mod season_episodes;
pub mod similarity;
pub mod studios;
#[cfg(test)]
mod test_localization;
pub mod tmdb;
pub mod tvdb;
pub mod xbmc;

pub use books::{BookMetadata, read_book_cover, read_book_metadata};
pub use error::ProvidersError;
pub use external_ids::{ExternalIdItem, add_plugin_links, external_id_infos, external_urls};
pub use local_xml::{
    LocalContainerXml, LocalLinkedChild, parse_container_xml, playlist_media_type,
    save_collection_xml, save_playlist_xml,
};
pub use playlist_file::{
    decode_playlist, is_playlist_file, playlist_xml_path, read_playlist_file, write_playlist_file,
};

pub use lrclib::{LrcLibConfig, LrcLibProvider};
pub use opensubtitles::{OpenSubtitlesConfig, OpenSubtitlesProvider};

pub use audiodb::{AudioDbAlbum, AudioDbArtist, AudioDbClient};
pub use fanart::FanartClient;
pub use image_download::{
    ArtworkDownload, ArtworkDownloadFailure, DEFAULT_IMAGE_NEGATIVE_CACHE_TTL_SECS,
    IMAGE_NEGATIVE_CACHE_TTL_SECS, download_artwork, download_plugin_artwork, sniff_image_ext,
};
pub use listenbrainz::{ListenBrainzClient, ListenBrainzConfig, SimilarityAlgorithm};
pub use musicbrainz::{
    AlbumDetails, AlbumIds, ArtistDetails, ArtistHit, MusicBrainzClient, PartialDate,
    ReleaseArtistCredit, ReleaseHit,
};
pub use omdb::{OmdbClient, OmdbItem, OmdbKind, OmdbPersonKind, OmdbSearchHit, OmdbSearchKey};
pub use similarity::{ListenBrainzSimilarArtistProvider, TmdbSimilarProvider};
pub use studios::StudiosClient;
pub use tmdb::{
    EpisodeDetails, RemoteImage, SeasonDetails, TmdbClient, TmdbCollection, TmdbCollectionHit,
    TmdbDetails, TmdbImage, TmdbKind, TmdbPerson, TmdbPersonHit, TmdbSearchHit, TmdbTrailer,
};
pub use tvdb::{
    TvdbArtwork, TvdbClient, TvdbEpisodeDetails, TvdbPerson, TvdbPersonDetails, TvdbSearchHit,
    TvdbSeasonDetails, TvdbSeriesDetails, TvdbTranslation,
};

pub use container_types::{
    FileSystemMetadata, LocalImageInfo, MetadataResult, PersonInfo, add_person, set_provider_id,
};
pub use local_images::{
    CollectionFolderLocalImageProvider, DirectoryService, EpisodeLocalImageProvider,
    FsDirectoryService, ImageItem, ImageItemKind, InternalMetadataFolderImageProvider,
    LocalImageProvider,
};
pub use mediainfo::{FFProbeVideoInfo, VideoProbeInput};
pub use provider_manager::{
    AudioDbSearchProvider, LocalProviderManager, MusicBrainzAlbumSearchProvider,
    MusicBrainzArtistSearchProvider, OmdbSearchProvider, RemoteSearchProvider,
    TmdbBoxSetSearchProvider, TmdbPersonSearchProvider, TmdbSearchProvider, TvdbSearchProvider,
};
pub use xbmc::saver::{
    NfoAlbum, NfoTrack, save_album, save_artist, save_episode, save_movie, save_season, save_series,
};
