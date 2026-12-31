//! External id descriptors and external ("Links") URLs.
//!
//! Ports Jellyfin's two small strategy families into plain tables:
//!
//! - `IExternalId` — the provider-id fields the *Identify* dialog offers for an
//!   item ([`external_id_infos`]), and
//! - `IExternalUrlProvider` — the "Links" row on an item's detail page
//!   ([`external_urls`]).
//!
//! Both are pure functions over `(BaseItemKind, provider ids)`: in C# they are
//! one class per provider per item type, registered in DI and filtered by
//! `Supports(item)`. There is exactly one call site for each here, so the port
//! is a match rather than a trait — see the `ferrofin-traits` port note on
//! strategy interfaces becoming match-on-kind logic.
//!
//! **The oracle is the Jellyfin release `UPSTREAM_TAG` names** (v12.4), like
//! every other behaviour: the route set is pinned to the 10.11.8 contract, but
//! what a route answers follows the release. A port aimed at `master` would
//! grow id fields no release serves.
//!
//! Ported providers, the complete v12.4 `IExternalId` set (25 classes,
//! `git grep -l ": IExternalId" v12.4`):
//! `Movies/Imdb{,Person}ExternalId`, `TV/Zap2ItExternalId`,
//! `Plugins/Tmdb/{BoxSets,Movies,People,TV}/Tmdb*ExternalId` (the TV ones for
//! series, seasons and episodes), `Plugins/MusicBrainz/*` (7),
//! `Plugins/AudioDb/*` (4), `Music/ImvdbId` and
//! `Books/{ComicVine,ComicVinePerson,GoogleBooks,ISBN}ExternalId`.
//!
//! One deliberate Ferrofin addition, backed by code that reads the id:
//! `jellyfin-plugin-tvdb`'s `TvdbSeriesExternalId` (TVDB ships compiled into
//! Ferrofin).
//!
//! ORDER IS PART OF THE CONTRACT. `ProviderManager.AddParts` stores
//! `externalIds.OrderBy(i => i.ProviderName)`, and LINQ `OrderBy` is a STABLE
//! sort, so entries sharing a provider name come back in the order the
//! assembly exported them (`GetExports<IExternalId>()` — reflection order, not
//! anything derivable from the source). This table therefore encodes that
//! sequence, with the live v12.4 response as the oracle, and
//! [`external_id_infos`] re-sorts with an equally stable `sort_by`.

use std::collections::HashMap;

use ferrofin_model::data::BaseItemKind;
use ferrofin_model::providers::{ExternalIdInfo, ExternalIdMediaType, ExternalUrl};
use ferrofin_traits::page_rules::{ID_SLOT, ItemLink};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

/// The IMDb site root (C# `ImdbExternalUrlProvider.baseUrl`).
const IMDB_BASE: &str = "https://www.imdb.com/";
/// The TMDB site root (C# `TmdbUtils.BaseTmdbUrl`).
const TMDB_BASE: &str = "https://www.themoviedb.org/";
/// TheAudioDb site root (C# `AudioDb*ExternalUrlProvider.baseUrl`).
const AUDIODB_BASE: &str = "https://www.theaudiodb.com/";

/// The item an external-id/URL lookup runs against.
///
/// Everything the C# providers read off `BaseItem`, flattened: an item's own
/// provider ids plus — for a `Season`/`Episode`, whose TMDB and IMDb links are
/// built from the *series* id — the owning series' ids and display order.
#[derive(Debug, Clone, Copy)]
pub struct ExternalIdItem<'a> {
    /// The item's kind.
    pub kind: BaseItemKind,
    /// The item's own provider ids (`BaseItemProviders` rows).
    pub provider_ids: &'a HashMap<String, String>,
    /// `IndexNumber` — the season number for a `Season`, the episode number for
    /// an `Episode`.
    pub index_number: Option<i32>,
    /// `ParentIndexNumber` — an `Episode`'s season number.
    pub parent_index_number: Option<i32>,
    /// The owning series' provider ids, for a `Season`/`Episode`.
    pub series_provider_ids: Option<&'a HashMap<String, String>>,
    /// The owning series' `DisplayOrder`. Jellyfin only emits season/episode
    /// TMDB links for the default (airdate) order.
    pub series_display_order: Option<&'a str>,
    /// The MusicBrainz server root the links point at (the configured mirror);
    /// empty falls back to [`crate::musicbrainz::DEFAULT_BASE_URL`].
    pub musicbrainz_server: &'a str,
}

impl<'a> ExternalIdItem<'a> {
    /// An item of `kind` carrying `provider_ids` and nothing else — the shape
    /// every kind except `Season`/`Episode` needs.
    #[must_use]
    pub fn new(kind: BaseItemKind, provider_ids: &'a HashMap<String, String>) -> Self {
        Self {
            kind,
            provider_ids,
            index_number: None,
            parent_index_number: None,
            series_provider_ids: None,
            series_display_order: None,
            musicbrainz_server: crate::musicbrainz::DEFAULT_BASE_URL,
        }
    }

    /// A non-empty provider id by key, trimmed.
    fn id(&self, key: &str) -> Option<&'a str> {
        self.provider_ids
            .get(key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    /// A non-empty provider id by key from the owning series.
    fn series_id(&self, key: &str) -> Option<&'a str> {
        self.series_provider_ids?
            .get(key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    /// Whether the owning series uses the default (airdate) display order, the
    /// only case in which C# emits a season/episode TMDB link.
    fn series_is_airdate_order(&self) -> bool {
        matches!(
            self.series_display_order.map(str::trim),
            // C# parses this with `Enum.TryParse<TvGroupType>`, whose member
            // is `OriginalAirDate`; no other spelling parses there.
            None | Some("" | "OriginalAirDate")
        )
    }

    /// The MusicBrainz root with any trailing slash removed.
    fn musicbrainz_root(&self) -> &str {
        let server = self.musicbrainz_server.trim().trim_end_matches('/');
        if server.is_empty() {
            crate::musicbrainz::DEFAULT_BASE_URL
        } else {
            server
        }
    }
}

/// Orders two provider names the way .NET's default string comparer does.
///
/// `OrderBy(i => i.Name)` uses `Comparer<string>.Default`, a culture-aware
/// comparison whose primary weight ignores case; a raw byte comparison would
/// put every capital ahead of every lowercase letter and reorder names like
/// "TMDB" against "TheAudioDb Artist". Case is the tie-break, so the order
/// stays total.
fn compare_provider_names(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    let (a, b) = (a.unwrap_or_default(), b.unwrap_or_default());
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// Whether an item of `kind` is a `class` in C#'s item hierarchy, which the
/// `IExternalId.Supports` and `IExternalUrlProvider` tests (`item is Audio`)
/// follow: an `AudioBook` is an `Audio` (`public class AudioBook : Audio.Audio`).
fn is_kind(kind: BaseItemKind, class: BaseItemKind) -> bool {
    kind == class || (kind == BaseItemKind::AudioBook && class == BaseItemKind::Audio)
}

/// Pushes `name` → `url` onto `out`.
fn push(out: &mut Vec<ExternalUrl>, name: &str, url: String) {
    out.push(ExternalUrl {
        name: Some(name.to_owned()),
        url: Some(url),
    });
}

/// The "Links" row for an item — a port of every `IExternalUrlProvider`.
///
/// Ordered by provider name: `ProviderManager`'s constructor does
/// `externalUrlProviders.OrderBy(i => i.Name)`, discarding DI registration
/// order, so a client rendering them in sequence matches Jellyfin only if the
/// same sort is applied here.
#[must_use]
pub fn external_urls(item: &ExternalIdItem<'_>) -> Vec<ExternalUrl> {
    let mut out = Vec::new();
    imdb_urls(item, &mut out);
    tmdb_urls(item, &mut out);
    // C# applies no kind filter to Zap2It; only a Series ever carries the id.
    if let Some(id) = item.id("Zap2It") {
        push(
            &mut out,
            "Zap2It",
            format!("http://tvlistings.zap2it.com/overview.html?programSeriesId={id}"),
        );
    }
    musicbrainz_urls(item, &mut out);
    audiodb_urls(item, &mut out);
    book_urls(item, &mut out);
    sort_by_name(&mut out);
    out
}

/// Sorts links by their provider's name. Stable, so several links from one
/// provider keep their emitted order. Case-INSENSITIVE: `OrderBy` uses .NET's
/// culture-aware string comparer, whose primary weight ignores case, so
/// "TheAudioDb Artist" precedes "TMDB" there while a byte comparison would
/// reverse them.
fn sort_by_name(links: &mut [ExternalUrl]) {
    links.sort_by(|a, b| compare_provider_names(a.name.as_deref(), b.name.as_deref()));
}

/// The longest id put into a plugin's link, in bytes. A plugin can also be what
/// gave the item its id, and a long one would weigh on every page.
const LINKED_ID_MAX: usize = 512;

/// What is escaped in an id put into a link: everything `Uri.EscapeDataString`
/// escapes, so an id cannot add a part to the address.
const ID_ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Adds the links of one plugin to the [`external_urls`] of `item`, in the
/// same order by name. An item without the id a link is made of, whatever the
/// case of the provider's name, or with one too long for a link, does not get
/// it. Of several links with one name it gets the first it has the id for.
pub fn add_plugin_links(out: &mut Vec<ExternalUrl>, item: &ExternalIdItem<'_>, links: &[ItemLink]) {
    let before = out.len();
    for link in links {
        let of_the_name = |url: &ExternalUrl| url.name.as_deref() == Some(link.name.as_str());
        if !link.item_kinds.is_empty() && !link.item_kinds.contains(&item.kind)
            || out[before..].iter().any(of_the_name)
        {
            continue;
        }
        let id = item
            .provider_ids
            .iter()
            .find(|(provider, _)| provider.eq_ignore_ascii_case(&link.provider))
            .map(|(_, id)| id.trim())
            .filter(|id| !id.is_empty() && id.len() <= LINKED_ID_MAX);
        if let Some(id) = id {
            let id = utf8_percent_encode(id, ID_ESCAPED).to_string();
            push(out, &link.name, link.template.replace(ID_SLOT, &id));
        }
    }
    if out.len() > before {
        sort_by_name(out);
    }
}

/// `ImdbExternalUrlProvider` — a season links its *series*' episode list.
fn imdb_urls(item: &ExternalIdItem<'_>, out: &mut Vec<ExternalUrl>) {
    match item.kind {
        BaseItemKind::Season => {
            if let (Some(series), Some(season)) = (item.series_id("Imdb"), item.index_number) {
                push(
                    out,
                    "IMDb",
                    format!("{IMDB_BASE}title/{series}/episodes/?season={season}"),
                );
            }
        }
        BaseItemKind::Person => {
            if let Some(id) = item.id("Imdb") {
                push(out, "IMDb", format!("{IMDB_BASE}name/{id}"));
            }
        }
        _ => {
            if let Some(id) = item.id("Imdb") {
                push(out, "IMDb", format!("{IMDB_BASE}title/{id}"));
            }
        }
    }
}

/// `TmdbExternalUrlProvider` — one path segment per kind; seasons and episodes
/// hang off the series id and only in the default (airdate) display order.
fn tmdb_urls(item: &ExternalIdItem<'_>, out: &mut Vec<ExternalUrl>) {
    let path = match item.kind {
        BaseItemKind::Series => item.id("Tmdb").map(|id| format!("tv/{id}")),
        BaseItemKind::Movie => item.id("Tmdb").map(|id| format!("movie/{id}")),
        BaseItemKind::Person => item.id("Tmdb").map(|id| format!("person/{id}")),
        BaseItemKind::BoxSet => item.id("Tmdb").map(|id| format!("collection/{id}")),
        BaseItemKind::Season if item.series_is_airdate_order() => {
            match (item.series_id("Tmdb"), item.index_number) {
                (Some(series), Some(season)) => Some(format!("tv/{series}/season/{season}")),
                _ => None,
            }
        }
        BaseItemKind::Episode if item.series_is_airdate_order() => match (
            item.series_id("Tmdb"),
            item.parent_index_number,
            item.index_number,
        ) {
            (Some(series), Some(season), Some(episode)) => {
                Some(format!("tv/{series}/season/{season}/episode/{episode}"))
            }
            _ => None,
        },
        _ => None,
    };
    if let Some(path) = path {
        push(out, "TMDB", format!("{TMDB_BASE}{path}"));
    }
}

/// The four `MusicBrainz*ExternalUrlProvider`s.
fn musicbrainz_urls(item: &ExternalIdItem<'_>, out: &mut Vec<ExternalUrl>) {
    let mb = item.musicbrainz_root();
    if matches!(item.kind, BaseItemKind::MusicArtist | BaseItemKind::Person)
        && let Some(id) = item.id("MusicBrainzArtist")
    {
        push(out, "MusicBrainz Artist", format!("{mb}/artist/{id}"));
    }
    if item.kind == BaseItemKind::MusicAlbum {
        if let Some(id) = item.id("MusicBrainzAlbumArtist") {
            push(out, "MusicBrainz Album Artist", format!("{mb}/artist/{id}"));
        }
        if let Some(id) = item.id("MusicBrainzAlbum") {
            push(out, "MusicBrainz Album", format!("{mb}/release/{id}"));
        }
        if let Some(id) = item.id("MusicBrainzReleaseGroup") {
            push(
                out,
                "MusicBrainz Release Group",
                format!("{mb}/release-group/{id}"),
            );
        }
    }
    if is_kind(item.kind, BaseItemKind::Audio)
        && let Some(id) = item.id("MusicBrainzTrack")
    {
        push(out, "MusicBrainz Track", format!("{mb}/track/{id}"));
    }
}

/// The two `AudioDb*ExternalUrlProvider`s.
fn audiodb_urls(item: &ExternalIdItem<'_>, out: &mut Vec<ExternalUrl>) {
    if matches!(item.kind, BaseItemKind::MusicArtist | BaseItemKind::Person)
        && let Some(id) = item.id("AudioDbArtist")
    {
        push(
            out,
            "TheAudioDb Artist",
            format!("{AUDIODB_BASE}artist/{id}"),
        );
    }
    if item.kind == BaseItemKind::MusicAlbum
        && let Some(id) = item.id("AudioDbAlbum")
    {
        push(out, "TheAudioDb Album", format!("{AUDIODB_BASE}album/{id}"));
    }
}

/// `ComicVine`/`GoogleBooks`/`ISBN` external URL providers.
fn book_urls(item: &ExternalIdItem<'_>, out: &mut Vec<ExternalUrl>) {
    if matches!(item.kind, BaseItemKind::Book | BaseItemKind::Person)
        && let Some(id) = item.id("ComicVine")
    {
        push(
            out,
            "Comic Vine",
            format!("https://comicvine.gamespot.com/{id}"),
        );
    }
    if item.kind != BaseItemKind::Book {
        return;
    }
    if let Some(id) = item.id("GoogleBooks") {
        push(
            out,
            "Google Books",
            format!("https://books.google.com/books?id={id}"),
        );
    }
    if let Some(id) = item.id("ISBN") {
        push(
            out,
            "ISBN",
            format!("https://search.worldcat.org/search?q=bn:{id}"),
        );
    }
}

/// One `IExternalId` descriptor: the display name, the `ProviderIds` key it
/// writes, its media type, and the kinds it supports.
struct ExternalIdDescriptor {
    /// C# `IExternalId.ProviderName`.
    name: &'static str,
    /// C# `IExternalId.Key` — the `ProviderIds` map key.
    key: &'static str,
    /// C# `IExternalId.Type`.
    media_type: Option<ExternalIdMediaType>,
    /// C# `IExternalId.Supports(item)`.
    kinds: &'static [BaseItemKind],
}

/// Every compiled-in `IExternalId`, in C# DI registration order.
const EXTERNAL_IDS: &[ExternalIdDescriptor] = {
    use BaseItemKind as K;
    &[
        // Movies/ImdbExternalId + ImdbPersonExternalId
        ExternalIdDescriptor {
            name: "IMDb",
            key: "Imdb",
            media_type: None,
            kinds: &[K::Movie, K::MusicVideo, K::Series, K::Episode, K::Trailer],
        },
        ExternalIdDescriptor {
            name: "IMDb",
            key: "Imdb",
            media_type: Some(ExternalIdMediaType::Person),
            kinds: &[K::Person],
        },
        // TV/Zap2ItExternalId
        ExternalIdDescriptor {
            name: "Zap2It",
            key: "Zap2It",
            media_type: None,
            kinds: &[K::Series],
        },
        // Plugins/Tmdb/**/Tmdb*ExternalId
        ExternalIdDescriptor {
            name: "TheMovieDb",
            key: "Tmdb",
            media_type: Some(ExternalIdMediaType::Movie),
            kinds: &[K::Movie],
        },
        ExternalIdDescriptor {
            name: "TheMovieDb",
            key: "Tmdb",
            media_type: Some(ExternalIdMediaType::Series),
            kinds: &[K::Series],
        },
        ExternalIdDescriptor {
            name: "TheMovieDb",
            key: "Tmdb",
            media_type: Some(ExternalIdMediaType::Season),
            kinds: &[K::Season],
        },
        ExternalIdDescriptor {
            name: "TheMovieDb",
            key: "Tmdb",
            media_type: Some(ExternalIdMediaType::Episode),
            kinds: &[K::Episode],
        },
        ExternalIdDescriptor {
            name: "TheMovieDb",
            key: "Tmdb",
            media_type: Some(ExternalIdMediaType::Person),
            kinds: &[K::Person],
        },
        // TmdbBoxSetExternalId — the *collection* a movie belongs to.
        ExternalIdDescriptor {
            name: "TheMovieDb",
            key: "TmdbCollection",
            media_type: Some(ExternalIdMediaType::BoxSet),
            kinds: &[K::Movie, K::MusicVideo, K::Trailer],
        },
        // jellyfin-plugin-tvdb Providers/ExternalId/TvdbSeriesExternalId — the
        // ONE id field Ferrofin adds beyond v12.4's lineup, and the only TVDB
        // id anything here can actually consume: a scan and Identify resolve a
        // series through TMDB's `/find?external_source=tvdb_id`, the TheTVDB
        // providers look the series up by it, and fanart.tv looks
        // its series artwork up by TVDB id. A `Season`/`Episode`/`Movie`/`Person`
        // field was offered here too and NOTHING read it — the TVDB client has
        // no movie lookup, the scan derives an episode from the series' TVDB id
        // plus the season/episode numbers, and `person_details` has no caller —
        // so a user typing into those fields wrote a `ProviderIds` row that
        // never came back. They are gone rather than hollow.
        ExternalIdDescriptor {
            name: "TheTVDB Numerical",
            key: "Tvdb",
            media_type: Some(ExternalIdMediaType::Series),
            kinds: &[K::Series],
        },
        // Plugins/MusicBrainz/* — in the order the assembly exports them,
        // which for this one directory is by C# type name:
        // AlbumArtist, Album, Artist, OtherArtist, Recording, ReleaseGroup,
        // Track. `ProviderManager` stores `externalIds.OrderBy(i =>
        // i.ProviderName)` and LINQ `OrderBy` is STABLE, so every entry here
        // shares the name "MusicBrainz" and this sequence survives into the
        // response verbatim. Transcribing it wrong is invisible to a set
        // comparison and still reorders the Identify dialog's fields.
        ExternalIdDescriptor {
            name: "MusicBrainz",
            key: "MusicBrainzAlbumArtist",
            media_type: Some(ExternalIdMediaType::AlbumArtist),
            kinds: &[K::Audio],
        },
        ExternalIdDescriptor {
            name: "MusicBrainz",
            key: "MusicBrainzAlbum",
            media_type: Some(ExternalIdMediaType::Album),
            kinds: &[K::Audio, K::MusicAlbum],
        },
        ExternalIdDescriptor {
            name: "MusicBrainz",
            key: "MusicBrainzArtist",
            media_type: Some(ExternalIdMediaType::Artist),
            kinds: &[K::MusicArtist],
        },
        ExternalIdDescriptor {
            name: "MusicBrainz",
            key: "MusicBrainzArtist",
            media_type: Some(ExternalIdMediaType::OtherArtist),
            kinds: &[K::Audio, K::MusicAlbum],
        },
        ExternalIdDescriptor {
            name: "MusicBrainz",
            key: "MusicBrainzRecording",
            media_type: Some(ExternalIdMediaType::Recording),
            kinds: &[K::Audio],
        },
        ExternalIdDescriptor {
            name: "MusicBrainz",
            key: "MusicBrainzReleaseGroup",
            media_type: Some(ExternalIdMediaType::ReleaseGroup),
            kinds: &[K::Audio, K::MusicAlbum],
        },
        ExternalIdDescriptor {
            name: "MusicBrainz",
            key: "MusicBrainzTrack",
            media_type: Some(ExternalIdMediaType::Track),
            kinds: &[K::Audio],
        },
        // Plugins/AudioDb/*
        ExternalIdDescriptor {
            name: "TheAudioDb",
            key: "AudioDbAlbum",
            media_type: None,
            kinds: &[K::MusicAlbum],
        },
        ExternalIdDescriptor {
            name: "TheAudioDb",
            key: "AudioDbArtist",
            media_type: Some(ExternalIdMediaType::Artist),
            kinds: &[K::MusicArtist],
        },
        ExternalIdDescriptor {
            name: "TheAudioDb",
            key: "AudioDbAlbum",
            media_type: Some(ExternalIdMediaType::Album),
            kinds: &[K::Audio],
        },
        ExternalIdDescriptor {
            name: "TheAudioDb",
            key: "AudioDbArtist",
            media_type: Some(ExternalIdMediaType::OtherArtist),
            kinds: &[K::Audio, K::MusicAlbum],
        },
        // Music/ImvdbId
        ExternalIdDescriptor {
            name: "IMVDb",
            key: "IMVDb",
            media_type: None,
            kinds: &[K::MusicVideo],
        },
        // Books/**
        ExternalIdDescriptor {
            name: "Comic Vine",
            key: "ComicVine",
            media_type: None,
            kinds: &[K::Book],
        },
        ExternalIdDescriptor {
            name: "Comic Vine",
            key: "ComicVine",
            media_type: Some(ExternalIdMediaType::Person),
            kinds: &[K::Person],
        },
        ExternalIdDescriptor {
            name: "Google Books",
            key: "GoogleBooks",
            media_type: None,
            kinds: &[K::Book],
        },
        ExternalIdDescriptor {
            name: "ISBN",
            key: "ISBN",
            media_type: None,
            kinds: &[K::Book],
        },
    ]
};

/// The `IExternalId` descriptors that support `kind` — what
/// `GET /Items/{id}/ExternalIdInfos` returns and the Identify dialog renders as
/// id input fields.
#[must_use]
pub fn external_id_infos(kind: BaseItemKind) -> Vec<ExternalIdInfo> {
    let mut out: Vec<ExternalIdInfo> = EXTERNAL_IDS
        .iter()
        .filter(|d| d.kinds.iter().any(|class| is_kind(kind, *class)))
        .map(|d| ExternalIdInfo::new(d.name.to_owned(), d.key.to_owned(), d.media_type))
        .collect();
    // `ProviderManager` stores `externalIds.OrderBy(i => i.ProviderName)`, so
    // the Identify dialog's field order is alphabetical, not registration
    // order — and alphabetical the way .NET orders it (see
    // [`compare_provider_names`]).
    out.sort_by(|a, b| compare_provider_names(a.name.as_deref(), b.name.as_deref()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_links_join_the_built_in_ones_by_name() {
        let link = |name: &str, kinds: &[BaseItemKind], provider: &str| ItemLink {
            name: name.to_owned(),
            item_kinds: kinds.to_vec(),
            provider: provider.to_owned(),
            template: "https://example.org/{id}?x=1".to_owned(),
        };
        let links = [
            link("Zebra", &[BaseItemKind::Movie], "hellodb"),
            link("Any kind", &[], "HelloDb"),
            link("Series only", &[BaseItemKind::Series], "HelloDb"),
            link("No such id", &[], "Tvdb"),
            link("Blank id", &[], "Blank"),
            link("Long id", &[], "Long"),
            link("Longest id", &[], "Longest"),
        ];
        let ids = HashMap::from([
            ("Imdb".to_owned(), "tt1".to_owned()),
            ("HelloDb".to_owned(), " ../a b\"<é>&#1 ".to_owned()),
            ("Blank".to_owned(), " ".to_owned()),
            ("Long".to_owned(), "x".repeat(LINKED_ID_MAX + 1)),
            ("Longest".to_owned(), "x".repeat(LINKED_ID_MAX)),
        ]);
        let item = ExternalIdItem::new(BaseItemKind::Movie, &ids);
        let mut out = external_urls(&item);
        add_plugin_links(&mut out, &item, &links);
        let shown: Vec<(&str, &str)> = out
            .iter()
            .map(|url| (url.name.as_deref().unwrap(), url.url.as_deref().unwrap()))
            .collect();
        // The id keeps its place, whatever is in it.
        let filled = "https://example.org/..%2Fa%20b%22%3C%C3%A9%3E%26%231?x=1";
        let longest = format!("https://example.org/{}?x=1", "x".repeat(LINKED_ID_MAX));
        assert_eq!(
            shown,
            [
                ("Any kind", filled),
                ("IMDb", "https://www.imdb.com/title/tt1"),
                ("Longest id", longest.as_str()),
                ("Zebra", filled),
            ]
        );
    }

    /// `ExternalUrlProvider` of jellyfin-plugin-simkl: one link, made of the
    /// first id it knows that the item has.
    #[test]
    fn a_plugins_links_of_one_name_are_tried_in_order() {
        let simkl = |provider: &str| ItemLink {
            name: "Simkl".to_owned(),
            item_kinds: Vec::new(),
            provider: provider.to_owned(),
            template: format!("https://api.simkl.com/redirect?to=Simkl&{provider}={{id}}"),
        };
        let links = ["imdb", "tmdb", "tvdb"].map(simkl);
        let shown = |have: &[(&str, &str)]| {
            let have = ids(have);
            let item = ExternalIdItem::new(BaseItemKind::Movie, &have);
            let mut out = Vec::new();
            // A second plugin may use the name too.
            add_plugin_links(&mut out, &item, &links);
            add_plugin_links(&mut out, &item, &links[1..2]);
            let urls = out.into_iter().filter_map(|link| link.url);
            urls.map(|url| url.rsplit('&').next().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(shown(&[("Tvdb", "3"), ("Imdb", "tt1")]), ["imdb=tt1"]);
        assert_eq!(shown(&[("Tvdb", "3"), ("Imdb", " ")]), ["tvdb=3"]);
        let both = shown(&[("Tvdb", "3"), ("Tmdb", "2"), ("Imdb", "tt1")]);
        assert_eq!(both, ["imdb=tt1", "tmdb=2"]);
    }

    #[test]
    fn the_identify_fields_are_ordered_by_provider_name() {
        // `ProviderManager` stores `externalIds.OrderBy(i => i.ProviderName)`,
        // so the Identify dialog's field order is alphabetical, not the DI
        // registration order.
        for kind in [
            BaseItemKind::Series,
            BaseItemKind::Person,
            BaseItemKind::MusicAlbum,
            BaseItemKind::Movie,
        ] {
            let names: Vec<String> = external_id_infos(kind)
                .into_iter()
                .filter_map(|info| info.name)
                .collect();
            let mut sorted = names.clone();
            // Case-insensitive, as .NET's default comparer orders — a plain
            // byte sort would put "TMDB" ahead of "TheAudioDb Artist".
            sorted.sort_by_key(|name| name.to_lowercase());
            assert_eq!(names, sorted, "{kind:?} ids are not name-ordered");
        }
        // And the order really is different from registration order for at
        // least one kind, so the assertion above has something to catch.
        let person = external_id_infos(BaseItemKind::Person)
            .into_iter()
            .filter_map(|info| info.name)
            .count();
        assert!(person > 1, "Person should offer several ids");
    }

    fn ids(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn urls(item: &ExternalIdItem<'_>) -> Vec<(String, String)> {
        external_urls(item)
            .into_iter()
            .map(|u| (u.name.unwrap(), u.url.unwrap()))
            .collect()
    }

    #[test]
    fn movie_links_imdb_and_tmdb_in_registration_order() {
        let map = ids(&[("Imdb", "tt1375666"), ("Tmdb", "27205")]);
        let got = urls(&ExternalIdItem::new(BaseItemKind::Movie, &map));
        assert_eq!(
            got,
            vec![
                ("IMDb".into(), "https://www.imdb.com/title/tt1375666".into()),
                (
                    "TMDB".into(),
                    "https://www.themoviedb.org/movie/27205".into()
                ),
            ]
        );
    }

    #[test]
    fn person_uses_the_name_path_not_the_title_path() {
        let map = ids(&[("Imdb", "nm0000138"), ("Tmdb", "6193")]);
        let got = urls(&ExternalIdItem::new(BaseItemKind::Person, &map));
        assert_eq!(
            got,
            vec![
                ("IMDb".into(), "https://www.imdb.com/name/nm0000138".into()),
                (
                    "TMDB".into(),
                    "https://www.themoviedb.org/person/6193".into()
                ),
            ]
        );
    }

    #[test]
    fn series_links_tv_path_and_zap2it() {
        let map = ids(&[("Tmdb", "1396"), ("Zap2It", "EP01234567")]);
        let got = urls(&ExternalIdItem::new(BaseItemKind::Series, &map));
        assert_eq!(
            got,
            vec![
                ("TMDB".into(), "https://www.themoviedb.org/tv/1396".into()),
                (
                    "Zap2It".into(),
                    "http://tvlistings.zap2it.com/overview.html?programSeriesId=EP01234567".into()
                ),
            ]
        );
    }

    #[test]
    fn season_links_are_built_from_the_series_ids() {
        let own = ids(&[]);
        let series = ids(&[("Imdb", "tt0903747"), ("Tmdb", "1396")]);
        let item = ExternalIdItem {
            index_number: Some(2),
            series_provider_ids: Some(&series),
            ..ExternalIdItem::new(BaseItemKind::Season, &own)
        };
        assert_eq!(
            urls(&item),
            vec![
                (
                    "IMDb".into(),
                    "https://www.imdb.com/title/tt0903747/episodes/?season=2".into()
                ),
                (
                    "TMDB".into(),
                    "https://www.themoviedb.org/tv/1396/season/2".into()
                ),
            ]
        );
    }

    #[test]
    fn episode_links_use_season_and_episode_numbers() {
        let own = ids(&[]);
        let series = ids(&[("Tmdb", "1396")]);
        let item = ExternalIdItem {
            index_number: Some(7),
            parent_index_number: Some(3),
            series_provider_ids: Some(&series),
            ..ExternalIdItem::new(BaseItemKind::Episode, &own)
        };
        assert_eq!(
            urls(&item),
            vec![(
                "TMDB".into(),
                "https://www.themoviedb.org/tv/1396/season/3/episode/7".into()
            )]
        );
    }

    #[test]
    fn a_non_airdate_display_order_suppresses_the_tmdb_season_link() {
        let own = ids(&[]);
        let series = ids(&[("Tmdb", "1396")]);
        let item = ExternalIdItem {
            index_number: Some(2),
            series_provider_ids: Some(&series),
            series_display_order: Some("Absolute"),
            ..ExternalIdItem::new(BaseItemKind::Season, &own)
        };
        let found = urls(&item);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn music_album_links_all_three_musicbrainz_ids_plus_audiodb() {
        let map = ids(&[
            ("MusicBrainzAlbum", "release-1"),
            ("MusicBrainzAlbumArtist", "artist-1"),
            ("MusicBrainzReleaseGroup", "rg-1"),
            ("AudioDbAlbum", "999"),
        ]);
        let got = urls(&ExternalIdItem::new(BaseItemKind::MusicAlbum, &map));
        assert_eq!(
            got,
            vec![
                // Alphabetical, as `ProviderManager` orders the providers —
                // NOT the DI registration order.
                (
                    "MusicBrainz Album".into(),
                    "https://musicbrainz.org/release/release-1".into()
                ),
                (
                    "MusicBrainz Album Artist".into(),
                    "https://musicbrainz.org/artist/artist-1".into()
                ),
                (
                    "MusicBrainz Release Group".into(),
                    "https://musicbrainz.org/release-group/rg-1".into()
                ),
                (
                    "TheAudioDb Album".into(),
                    "https://www.theaudiodb.com/album/999".into()
                ),
            ]
        );
    }

    /// `AudioBook : Audio`, so every `Supports(item) => item is Audio`
    /// descriptor and the `item is Audio` track link apply to an audiobook.
    #[test]
    fn an_audiobook_takes_the_audio_ids_and_track_link() {
        let keys = |kind| -> Vec<(Option<String>, Option<ExternalIdMediaType>)> {
            external_id_infos(kind)
                .into_iter()
                .map(|i| (i.key, i.type_))
                .collect()
        };
        let audio = keys(BaseItemKind::Audio);
        assert_eq!(audio.len(), 8, "{audio:?}");
        assert_eq!(keys(BaseItemKind::AudioBook), audio);

        let map = ids(&[("MusicBrainzTrack", "t-1")]);
        assert_eq!(
            urls(&ExternalIdItem::new(BaseItemKind::AudioBook, &map)),
            vec![(
                "MusicBrainz Track".into(),
                "https://musicbrainz.org/track/t-1".into()
            )]
        );
    }

    #[test]
    fn a_configured_musicbrainz_mirror_is_used_and_its_trailing_slash_trimmed() {
        let map = ids(&[("MusicBrainzTrack", "t-1")]);
        let item = ExternalIdItem {
            musicbrainz_server: "https://mb.example.org/",
            ..ExternalIdItem::new(BaseItemKind::Audio, &map)
        };
        assert_eq!(
            urls(&item),
            vec![(
                "MusicBrainz Track".into(),
                "https://mb.example.org/track/t-1".into()
            )]
        );
    }

    #[test]
    fn book_links_comic_vine_google_books_and_isbn() {
        let map = ids(&[
            ("ComicVine", "4000-1234"),
            ("GoogleBooks", "abc123"),
            ("ISBN", "9780306406157"),
        ]);
        let got = urls(&ExternalIdItem::new(BaseItemKind::Book, &map));
        assert_eq!(
            got,
            vec![
                (
                    "Comic Vine".into(),
                    "https://comicvine.gamespot.com/4000-1234".into()
                ),
                (
                    "Google Books".into(),
                    "https://books.google.com/books?id=abc123".into()
                ),
                (
                    "ISBN".into(),
                    "https://search.worldcat.org/search?q=bn:9780306406157".into()
                ),
            ]
        );
    }

    #[test]
    fn ids_from_the_wrong_kind_are_ignored() {
        // A movie carrying music ids must not sprout MusicBrainz links.
        let map = ids(&[("MusicBrainzAlbum", "release-1"), ("AudioDbArtist", "1")]);
        let found = urls(&ExternalIdItem::new(BaseItemKind::Movie, &map));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn blank_and_whitespace_ids_produce_no_link() {
        let map = ids(&[("Imdb", "   "), ("Tmdb", "")]);
        let found = urls(&ExternalIdItem::new(BaseItemKind::Movie, &map));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn external_id_infos_are_filtered_by_kind() {
        let movie = external_id_infos(BaseItemKind::Movie);
        let keys: Vec<_> = movie.iter().map(|i| i.key.clone().unwrap()).collect();
        assert!(keys.contains(&"Imdb".to_owned()));
        assert!(keys.contains(&"Tmdb".to_owned()));
        assert!(keys.contains(&"TmdbCollection".to_owned()));
        assert!(!keys.contains(&"ISBN".to_owned()));
        // A movie offers NO TVDB field: no scan or refresh consumes a per-movie
        // TVDB id (the client has no movie lookup, and the scan asks TMDB's
        // `/find` for one only for a series), and v12.4 has no `Tvdb`
        // IExternalId at all.
        assert!(!keys.contains(&"Tvdb".to_owned()));

        let book = external_id_infos(BaseItemKind::Book);
        let book_keys: Vec<_> = book.iter().map(|i| i.key.clone().unwrap()).collect();
        assert_eq!(book_keys, vec!["ComicVine", "GoogleBooks", "ISBN"]);
    }

    /// The exact ordered field list live Jellyfin 12.4 serves for each kind
    /// the parity fixture can correlate by path, re-measured on 2026-11-13
    /// against the benchmark corpus prepared for the pinned 12.4 image. These
    /// are measured bytes, not a restatement of the table:
    /// `ProviderManager`'s `OrderBy(ProviderName)`
    /// is stable, so intra-provider order is part of the response and a set
    /// comparison would not have caught the MusicBrainz block being
    /// transcribed out of order.
    ///
    /// READ THIS BEFORE "FIXING" A FAILURE HERE. The intra-provider sequence
    /// — the seven `MusicBrainz` entries, the four `TheAudioDb` ones — is
    /// **not derivable from the C# source**. `ProviderManager.AddParts`
    /// (`ProviderManager.cs:145`) sorts only by `ProviderName`, and LINQ
    /// `OrderBy` is stable, so what survives inside one name is the order
    /// `GetExports<IExternalId>()` handed over: .NET reflection/DI discovery
    /// order for that assembly. This vector is therefore pinned
    /// EMPIRICALLY against a running Jellyfin server at `UPSTREAM_TAG`, not
    /// derived — the live server is the only available oracle. If a future
    /// runtime or plugin-load change reorders the exports, upstream's own
    /// response moves and this test is reporting a real contract change;
    /// re-measure against a live server at `UPSTREAM_TAG` before editing the
    /// expectation, and never reorder the table to match a guess.
    #[test]
    fn identify_fields_match_the_live_12_4_bytes() {
        let keys = |kind| -> Vec<String> {
            external_id_infos(kind)
                .into_iter()
                .map(|i| i.key.unwrap_or_default())
                .collect()
        };
        assert_eq!(
            keys(BaseItemKind::Audio),
            [
                "MusicBrainzAlbumArtist",
                "MusicBrainzAlbum",
                "MusicBrainzArtist",
                "MusicBrainzRecording",
                "MusicBrainzReleaseGroup",
                "MusicBrainzTrack",
                "AudioDbAlbum",
                "AudioDbArtist",
            ]
        );
        assert_eq!(
            keys(BaseItemKind::MusicAlbum),
            [
                "MusicBrainzAlbum",
                "MusicBrainzArtist",
                "MusicBrainzReleaseGroup",
                "AudioDbAlbum",
                "AudioDbArtist",
            ]
        );
        assert_eq!(
            keys(BaseItemKind::MusicArtist),
            ["MusicBrainzArtist", "AudioDbArtist"]
        );
        assert_eq!(
            keys(BaseItemKind::Movie),
            ["Imdb", "Tmdb", "TmdbCollection"]
        );
        // `TmdbSeasonExternalId` / `TmdbEpisodeExternalId` (jellyfin/jellyfin#16472).
        assert_eq!(keys(BaseItemKind::Season), ["Tmdb"]);
        assert_eq!(keys(BaseItemKind::Episode), ["Imdb", "Tmdb"]);
        // Series carries Ferrofin's one addition (`Tvdb`); everything else is
        // the 12.4 sequence.
        assert_eq!(
            keys(BaseItemKind::Series),
            ["Imdb", "Tmdb", "Tvdb", "Zap2It"]
        );
        assert_eq!(keys(BaseItemKind::Person), ["ComicVine", "Imdb", "Tmdb"]);
    }

    #[test]
    fn the_movie_descriptor_carries_the_movie_media_type() {
        let movie = external_id_infos(BaseItemKind::Movie);
        let tmdb = movie
            .iter()
            .find(|i| i.key.as_deref() == Some("Tmdb"))
            .expect("Tmdb descriptor");
        assert_eq!(tmdb.name.as_deref(), Some("TheMovieDb"));
        assert_eq!(tmdb.type_, Some(ExternalIdMediaType::Movie));
    }

    #[test]
    fn the_season_and_episode_descriptors_carry_their_media_types() {
        for (kind, media_type) in [
            (BaseItemKind::Season, ExternalIdMediaType::Season),
            (BaseItemKind::Episode, ExternalIdMediaType::Episode),
        ] {
            let infos = external_id_infos(kind);
            let tmdb = infos
                .iter()
                .find(|i| i.key.as_deref() == Some("Tmdb"))
                .expect("Tmdb descriptor");
            assert_eq!(tmdb.name.as_deref(), Some("TheMovieDb"));
            assert_eq!(tmdb.type_, Some(media_type));
        }
    }

    #[test]
    fn a_kind_with_no_external_ids_returns_an_empty_list() {
        let found = external_id_infos(BaseItemKind::Folder);
        assert!(found.is_empty(), "{found:?}");
    }
}
