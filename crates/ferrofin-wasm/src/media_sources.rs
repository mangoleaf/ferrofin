//! A plugin as a source of subtitles, lyrics and similar titles: the optional
//! `subtitles`, `lyrics` and `similar` worlds behind the providers the
//! managers ask.
//!
//! A user who is no administrator may be the one searching, and a similar
//! answer is kept for every viewer, so the guest is called for nobody
//! ([`Caller::Nobody`](crate::access::Caller::Nobody)): it reaches no item and
//! no user, and answers from what the request says.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::lyrics::{LyricMetadata, LyricSearchRequest};
use ferrofin_model::providers::RemoteSubtitleInfo;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{
    RemoteSimilarItemsProvider, SimilarItemReference, SimilarItemsPage, SimilarItemsQuery,
};
use ferrofin_traits::providers::DynamicMetadataProvider;
use ferrofin_traits::stubs::{LYRIC_FORMATS, LyricProvider, LyricResponse, RemoteLyricInfo};
use ferrofin_traits::subtitles::{
    SUBTITLE_FORMATS, SubtitleMediaType, SubtitleProvider, SubtitleResponse, SubtitleSearchRequest,
};
use uuid::Uuid;

use crate::WasmMetadataProvider;
use crate::bindings::types;

/// The most results one subtitle or lyric search takes from a plugin, as the
/// contract tells plugins: somebody picks one by eye.
const MAX_RESULTS: usize = 50;

/// The most titles one `similar-lookup` answer names, as the contract tells
/// plugins: a page shows a dozen.
const MAX_SIMILAR: usize = 100;

/// The longest id of a plugin's own, in bytes, as the contract tells plugins.
/// It is part of an address.
const MAX_LOCAL_ID: usize = 512;

/// How long a page waits for a plugin's similar titles, as the contract tells
/// plugins. A later answer is kept for the next view.
const SIMILAR_WAIT: Duration = Duration::from_secs(2);

/// How long a similar answer stands, as the contract tells plugins.
const SIMILAR_KEPT: Duration = Duration::from_hours(7 * 24);

/// How long an answer that names nothing stands, as the contract tells plugins.
const SIMILAR_NONE_KEPT: Duration = Duration::from_hours(24);

/// How long a failed lookup is not repeated for the same item.
const SIMILAR_RETRY: Duration = Duration::from_mins(10);

/// The most similar answers held at once.
const MAX_SIMILAR_HELD: usize = 1000;

/// A plugin's own id as clients see it. The web client writes ids into its page
/// as they are, and into addresses, so no character of the plugin's may count
/// there.
fn sent_id(own: &str) -> String {
    URL_SAFE_NO_PAD.encode(own)
}

/// The plugin's own id behind [`sent_id`]; none for one that is no such id.
fn own_id(sent: &str) -> Result<String, ServiceError> {
    URL_SAFE_NO_PAD
        .decode(sent)
        .ok()
        .and_then(|own| String::from_utf8(own).ok())
        .filter(|own| usable_id(own))
        .ok_or_else(|| ServiceError::invalid_input("no such id at this provider"))
}

/// Whether a plugin's own id can be handed out.
fn usable_id(own: &str) -> bool {
    (1..=MAX_LOCAL_ID).contains(&own.len())
}

/// The name of the media file at `path`; none for an address, which may hold a
/// secret.
fn file_name(path: Option<&str>) -> Option<String> {
    let path = Path::new(path?);
    path.is_absolute()
        .then(|| path.file_name())
        .flatten()
        .map(|name| name.to_string_lossy().into_owned())
}

/// `ids` in one order, so the same question is always asked the same way.
fn sorted(ids: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut ids: Vec<_> = ids.clone().into_iter().collect();
    ids.sort();
    ids
}

/// The size and the `OpenSubtitles` hash of the file at `path`, without which a
/// source still finds by title.
async fn fingerprint(path: Option<&str>) -> (Option<u64>, Option<String>) {
    let Some(path) = path.filter(|path| Path::new(path).is_absolute()) else {
        return (None, None);
    };
    // A disc folder has no size and no hash.
    let file = match tokio::fs::metadata(path).await {
        Ok(file) if file.is_file() => file,
        _ => return (None, None),
    };
    let hash = ferrofin_providers::opensubtitles::movie_hash(path)
        .await
        .unwrap_or_else(|error| {
            tracing::debug!(%error, path, "media file not hashed for a subtitle search");
            None
        });
    (Some(file.len()), hash)
}

/// The guest's subtitles as the search lists them, `provider`'s in `language`,
/// without those that cannot be used, each of which `dropped` is told of: the
/// field, then why.
fn subtitle_results(
    found: Vec<types::SubtitleResult>,
    provider: &str,
    language: &str,
    dropped: impl Fn(&'static str, &str),
) -> Vec<RemoteSubtitleInfo> {
    if found.len() > MAX_RESULTS {
        dropped("results", "more than 50 results");
    }
    found
        .into_iter()
        .take(MAX_RESULTS)
        .filter_map(|result| {
            if !usable_id(&result.id) {
                dropped("id", "empty or longer than 512 bytes");
                return None;
            }
            // The web client writes the format into its page as it is.
            let format = result.format.to_ascii_lowercase();
            if !SUBTITLE_FORMATS.contains(&format.as_str()) {
                dropped("format", "not a subtitle format");
                return None;
            }
            Some(RemoteSubtitleInfo {
                three_letter_iso_language_name: Some(language.to_owned()),
                id: Some(sent_id(&result.id)),
                provider_name: Some(provider.to_owned()),
                name: Some(result.name),
                format: Some(format),
                author: result.author,
                comment: result.comment,
                community_rating: result.community_rating.filter(|rating| rating.is_finite()),
                frame_rate: result.frame_rate.filter(|rate| rate.is_finite()),
                download_count: result.download_count.and_then(|n| i32::try_from(n).ok()),
                is_hash_match: Some(result.is_hash_match),
                forced: Some(result.is_forced),
                hearing_impaired: Some(result.is_hearing_impaired),
                ai_translated: Some(result.is_ai_translated),
                machine_translated: Some(result.is_machine_translated),
                ..RemoteSubtitleInfo::default()
            })
        })
        .collect()
}

#[async_trait]
impl SubtitleProvider for WasmMetadataProvider {
    fn name(&self) -> &str {
        DynamicMetadataProvider::name(self)
    }

    async fn is_enabled(&self) -> bool {
        self.takes_part().await
    }

    async fn search(
        &self,
        request: &SubtitleSearchRequest,
    ) -> Result<Vec<RemoteSubtitleInfo>, ServiceError> {
        let Some(config) = self.gate().await? else {
            return Ok(Vec::new());
        };
        let path = request.media_path.as_deref();
        let (file_size, file_hash) = fingerprint(path).await;
        let asked = types::SubtitleRequest {
            language: request.language.clone(),
            two_letter_language: request
                .two_letter_iso_language_name
                .clone()
                .filter(|code| !code.is_empty()),
            kind: match request.content_type {
                SubtitleMediaType::Movie => "Movie",
                SubtitleMediaType::Episode => "Episode",
            }
            .to_owned(),
            name: request.name.clone().unwrap_or_default(),
            series_name: request.series_name.clone(),
            production_year: request.production_year,
            index_number: request.index_number,
            index_number_end: request.index_number_end,
            parent_index_number: request.parent_index_number,
            provider_ids: sorted(&request.provider_ids),
            run_time_ticks: request.runtime_ticks,
            file_name: file_name(path),
            file_size,
            file_hash,
            is_perfect_match: request.is_perfect_match == Some(true),
        };
        let found = self
            .plugin
            .runtime
            .ask(asked, config, crate::contract::Guest::call_subtitle_search)
            .await
            .map_err(ServiceError::backend)?;
        Ok(subtitle_results(
            found,
            SubtitleProvider::name(self),
            &request.language,
            |field, why| {
                self.drop_value(Some(&tracing::field::display(request.item_id)), field, why);
            },
        ))
    }

    async fn get_subtitles(&self, id: &str) -> Result<SubtitleResponse, ServiceError> {
        let id = own_id(id)?;
        let config = self
            .gate()
            .await?
            .ok_or_else(|| ServiceError::invalid_input("the plugin is disabled"))?;
        let file = self
            .plugin
            .runtime
            .ask(id, config, crate::contract::Guest::call_subtitle_download)
            .await
            .map_err(ServiceError::backend)?;
        // What it is served as, and saved as, is the format's.
        let format = file.format.to_ascii_lowercase();
        if !SUBTITLE_FORMATS.contains(&format.as_str()) {
            return Err(ServiceError::backend(
                "the plugin's subtitle is in no subtitle format",
            ));
        }
        if file.content.len() > self.content_cap {
            return Err(ServiceError::backend(format!(
                "the plugin's subtitle exceeds the {}-byte cap",
                self.content_cap
            )));
        }
        Ok(SubtitleResponse {
            language: file.language,
            format,
            is_forced: file.is_forced,
            is_hearing_impaired: file.is_hearing_impaired,
            content: file.content,
        })
    }
}

/// The format of a plugin's lyrics, if it is one: the file is named after it.
fn lyric_format(format: &str) -> Option<String> {
    let format = format.to_ascii_lowercase();
    LYRIC_FORMATS.contains(&format.as_str()).then_some(format)
}

/// The guest's lyrics as the search lists them, `provider`'s, without those that
/// cannot be used (see [`subtitle_results`]). They hold at most `cap` bytes of
/// text between them.
fn lyric_results(
    found: Vec<types::LyricResult>,
    provider: &str,
    cap: usize,
    dropped: impl Fn(&'static str, &str),
) -> Vec<RemoteLyricInfo> {
    if found.len() > MAX_RESULTS {
        dropped("results", "more than 50 results");
    }
    let mut room = cap;
    found
        .into_iter()
        .take(MAX_RESULTS)
        .filter_map(|result| {
            if !usable_id(&result.id) {
                dropped("id", "empty or longer than 512 bytes");
                return None;
            }
            let Some(format) = lyric_format(&result.lyrics.format) else {
                dropped("format", "not a lyrics format");
                return None;
            };
            let Some(left) = room.checked_sub(result.lyrics.text.len()) else {
                dropped("lyrics", "more text than one lyrics file may have");
                return None;
            };
            room = left;
            Some(RemoteLyricInfo {
                id: sent_id(&result.id),
                provider_name: provider.to_owned(),
                metadata: LyricMetadata {
                    artist: result.artist,
                    album: result.album,
                    title: result.title,
                    length: result.run_time_ticks,
                    is_synced: Some(result.is_synced),
                    ..LyricMetadata::default()
                },
                lyrics: LyricResponse {
                    format,
                    text: result.lyrics.text,
                },
            })
        })
        .collect()
}

#[async_trait]
impl LyricProvider for WasmMetadataProvider {
    fn name(&self) -> &str {
        DynamicMetadataProvider::name(self)
    }

    async fn is_enabled(&self) -> bool {
        self.takes_part().await
    }

    async fn search(
        &self,
        request: &LyricSearchRequest,
    ) -> Result<Vec<RemoteLyricInfo>, ServiceError> {
        let Some(config) = self.gate().await? else {
            return Ok(Vec::new());
        };
        let asked = types::LyricRequest {
            name: request.song_name.clone().unwrap_or_default(),
            artists: request.artist_names.clone().unwrap_or_default(),
            album: request.album_name.clone(),
            album_artists: request.album_artists_names.clone().unwrap_or_default(),
            run_time_ticks: request.duration,
            provider_ids: sorted(&request.provider_ids),
            file_name: file_name(request.media_path.as_deref()),
        };
        let found = self
            .plugin
            .runtime
            .ask(asked, config, crate::contract::Guest::call_lyric_search)
            .await
            .map_err(ServiceError::backend)?;
        Ok(lyric_results(
            found,
            LyricProvider::name(self),
            self.content_cap,
            |field, why| self.drop_value(None, field, why),
        ))
    }

    async fn get_lyrics(&self, id: &str) -> Result<Option<LyricResponse>, ServiceError> {
        // An id of no lyrics is a miss here, as at the built-in source.
        let (Ok(id), Some(config)) = (own_id(id), self.gate().await?) else {
            return Ok(None);
        };
        let file = self
            .plugin
            .runtime
            .ask(id, config, crate::contract::Guest::call_lyric_download)
            .await
            .map_err(ServiceError::backend)?;
        let Some(file) = file else {
            return Ok(None);
        };
        let format = lyric_format(&file.format)
            .ok_or_else(|| ServiceError::backend("the plugin's lyrics are in no lyrics format"))?;
        if file.text.len() > self.content_cap {
            return Err(ServiceError::backend(format!(
                "the plugin's lyrics exceed the {}-byte cap",
                self.content_cap
            )));
        }
        Ok(Some(LyricResponse {
            format,
            text: file.text,
        }))
    }
}

/// The guest's similar titles as the manager looks them up.
fn similar_references(found: Vec<types::SimilarResult>) -> Vec<SimilarItemReference> {
    found
        .into_iter()
        .take(MAX_SIMILAR)
        // They are held, and stored: a plugin does not decide how much.
        .filter(|title| usable_id(&title.provider) && usable_id(&title.id))
        .map(|title| SimilarItemReference {
            provider_name: title.provider,
            provider_id: title.id,
            score: title
                .score
                .filter(|score| score.is_finite())
                .map(|score| score.clamp(0.0, 1.0)),
        })
        .collect()
}

/// The similar answers held for their next view, by item, each with the time it
/// is dropped.
type Held = Mutex<HashMap<Uuid, (Instant, Vec<SimilarItemReference>)>>;

/// The `similar` world of one plugin.
///
/// A page asks for it, so it never waits long: for [`SIMILAR_WAIT`], and not at
/// all while the plugin is busy with another item's answer.
pub(crate) struct SimilarSource {
    pub(crate) source: Arc<WasmMetadataProvider>,
    /// Held while the plugin works on an answer.
    asking: Arc<tokio::sync::Semaphore>,
    held: Arc<Held>,
}

impl SimilarSource {
    pub(crate) fn new(source: WasmMetadataProvider) -> Self {
        Self {
            source: Arc::new(source),
            asking: Arc::new(tokio::sync::Semaphore::new(1)),
            held: Arc::default(),
        }
    }

    /// The answer held for `item`.
    fn held(&self, item: Uuid) -> Option<Vec<SimilarItemReference>> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.get(&item)
            .filter(|(until, _)| *until > Instant::now())
            .map(|(_, found)| found.clone())
    }
}

/// Holds `found` for `item` during `time`.
fn hold(held: &Held, item: Uuid, time: Duration, found: Vec<SimilarItemReference>) {
    let now = Instant::now();
    let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
    if held.len() >= MAX_SIMILAR_HELD {
        held.retain(|_, (until, _)| *until > now);
    }
    if held.len() >= MAX_SIMILAR_HELD {
        held.clear();
    }
    held.insert(item, (now + time, found));
}

#[async_trait]
impl RemoteSimilarItemsProvider for SimilarSource {
    fn name(&self) -> &str {
        DynamicMetadataProvider::name(self.source.as_ref())
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        self.source.serves(item_kind)
    }

    async fn is_enabled(&self) -> bool {
        self.source.takes_part().await
    }

    async fn cache_duration(&self) -> Option<Duration> {
        Some(SIMILAR_KEPT)
    }

    async fn similar_items_page(
        &self,
        seed: &BaseItemEntity,
        seed_provider_ids: &HashMap<String, String>,
        _query: &SimilarItemsQuery,
        _page: i32,
    ) -> SimilarItemsPage {
        let page = |references| SimilarItemsPage {
            references,
            total_pages: 1,
        };
        let Ok(item) = Uuid::parse_str(&seed.id) else {
            return page(Vec::new());
        };
        if let Some(found) = self.held(item) {
            return page(found);
        }
        // The plugin itself wants to know what is similar: it is busy asking.
        if self.source.plugin.runtime.is_this_thread() {
            return page(Vec::new());
        }
        let Ok(turn) = Arc::clone(&self.asking).try_acquire_owned() else {
            return page(Vec::new());
        };
        let Ok(Some(config)) = self.source.gate().await else {
            return page(Vec::new());
        };
        let asked = types::SimilarRequest {
            kind: seed.type_.rsplit('.').next().unwrap_or_default().to_owned(),
            name: seed.name.clone().unwrap_or_default(),
            production_year: seed
                .production_year
                .and_then(|year| i32::try_from(year).ok()),
            provider_ids: sorted(seed_provider_ids),
        };
        let (source, held) = (Arc::clone(&self.source), Arc::clone(&self.held));
        // Its own task: a page that stops waiting leaves it to finish.
        let answer = tokio::spawn(async move {
            let _turn = turn;
            let answer = source
                .plugin
                .runtime
                .ask(asked, config, crate::contract::Guest::call_similar_lookup)
                .await;
            let (time, found) = match answer {
                Ok(found) => match similar_references(found) {
                    none if none.is_empty() => (SIMILAR_NONE_KEPT, none),
                    found => (SIMILAR_KEPT, found),
                },
                Err(error) => {
                    let plugin = source.plugin.descriptor.id;
                    tracing::warn!(%plugin, item_id = %item, error, "similar titles lookup failed");
                    (SIMILAR_RETRY, Vec::new())
                }
            };
            hold(&held, item, time, found.clone());
            found
        });
        match tokio::time::timeout(SIMILAR_WAIT, answer).await {
            Ok(Ok(found)) => page(found),
            _ => page(Vec::new()),
        }
    }
}
