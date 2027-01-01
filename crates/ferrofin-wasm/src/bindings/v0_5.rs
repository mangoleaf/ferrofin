//! The 0.5.0 adapter: plugins built for `ferrofin:plugin@0.5.0`, served by
//! the current contract.
//!
//! It converts types and nothing else. Every host function a 0.5.0 plugin
//! calls lands in the current [`host::Host`](super::host::Host)
//! implementation, so a check, a limit or a state belongs there and never
//! here: a plugin must not gain anything by being built for an older version.
//!
//! The next contract gets an adapter of its own that converts 0.6 to it; this
//! one goes on converting 0.5 to 0.6, and is deleted when 0.5.0 is dropped.

use super::{HostState, host as now_host, types as now};

/// The bindgen output for the released 0.5.0 contract (see
/// [`super::generated`] on the lint carve-outs).
#[allow(missing_docs, clippy::pedantic, clippy::all)]
mod generated {
    wasmtime::component::bindgen!({
        path: "wit/0.5.0",
        world: "plugin",
    });
}

pub use generated::ferrofin::plugin::{host, types};
pub use generated::{Plugin, PluginPre};

/// A value of one contract as the other one spells it.
pub trait Convert {
    /// The same value's type in the other contract.
    type To;
    /// Converts it.
    fn convert(self) -> Self::To;
}

impl<T: Convert> Convert for Vec<T> {
    type To = Vec<T::To>;
    fn convert(self) -> Self::To {
        self.into_iter().map(Convert::convert).collect()
    }
}

impl<T: Convert> Convert for Option<T> {
    type To = Option<T::To>;
    fn convert(self) -> Self::To {
        self.map(Convert::convert)
    }
}

impl<T: Convert> Convert for Result<T, String> {
    type To = Result<T::To, String>;
    fn convert(self) -> Self::To {
        self.map(Convert::convert)
    }
}

/// Values both contracts spell alike.
macro_rules! unchanged {
    ($($same:ty),+) => {$(
        impl Convert for $same {
            type To = Self;
            fn convert(self) -> Self {
                self
            }
        }
    )+};
}
unchanged!((), String);

/// Converts a record field by field. Naming every field makes a field added
/// to either contract a compile error here. Fields after the `;` have a type
/// of their own to convert; the other contract does not have those after
/// the `-`.
macro_rules! records {
    ($($from:ident => $to:ident $record:ident { $($field:ident),+ $(; $nested:ident)? }
        $(- { $($left_out:ident),+ })?)+) => {$(
        impl Convert for $from::$record {
            type To = $to::$record;
            fn convert(self) -> Self::To {
                let Self { $($field,)+ $($nested,)? $($($left_out: _,)+)? } = self;
                $to::$record { $($field,)+ $($nested: $nested.convert())? }
            }
        }
    )+};
}

/// Converts an enum case by case.
macro_rules! enums {
    ($($from:ident => $to:ident $name:ident { $($case:ident),+ })+) => {$(
        impl Convert for $from::$name {
            type To = $to::$name;
            fn convert(self) -> Self::To {
                match self { $(Self::$case => $to::$name::$case,)+ }
            }
        }
    )+};
}

// What a guest hands the host.
enums! {
    types => now LogLevel { Trace, Debug, Info, Warn, Error }
    types => now FrameFormat { Gray8, Jpeg }
}
records! {
    types => now HttpRequest { method, url, headers, body }
    types => now AudioSpec { sample_rate, channels }
    types => now AudioWindow { item_id, start_ticks, duration_ticks; spec }
    types => now FrameRequest { item_id, timestamps_ticks, max_dimension; format }
    types => now MediaSegment { segment_type, start_ticks, end_ticks }
    types => now PluginDescriptor { id, name, version, description }
    types => now ConfigPage { name, content, enable_in_main_menu }
    types => now WebTransform { path_pattern, search, replace }
    types => now PluginResponse { status, headers, body }
    types => now ImageCandidate { kind, url, width, height, language }
}

impl Convert for types::UserDataUpdate {
    type To = now::UserDataUpdate;
    fn convert(self) -> now::UserDataUpdate {
        let Self {
            played,
            favorite,
            playback_position_ticks,
        } = self;
        now::UserDataUpdate {
            played,
            favorite,
            playback_position_ticks,
            last_played_date: None,
            play_count: None,
            likes: None,
        }
    }
}

impl Convert for types::TaskDescriptor {
    type To = now::TaskDescriptor;
    fn convert(self) -> now::TaskDescriptor {
        let Self {
            id,
            name,
            description,
            category,
        } = self;
        now::TaskDescriptor {
            id,
            name,
            description,
            category,
            default_triggers: Vec::new(),
        }
    }
}

impl Convert for types::ProviderDescriptor {
    type To = now::ProviderDescriptor;
    fn convert(self) -> now::ProviderDescriptor {
        let Self {
            name,
            supported_kinds,
        } = self;
        now::ProviderDescriptor {
            name,
            supported_kinds,
            // What it was asked for, whatever it offered.
            image_types: ["Primary", "Backdrop"].map(str::to_owned).to_vec(),
        }
    }
}

impl Convert for types::MetadataResult {
    type To = now::MetadataResult;
    fn convert(self) -> now::MetadataResult {
        let Self {
            overview,
            production_year,
            community_rating,
            genres,
            provider_ids,
            tagline,
            studios,
            tags,
            official_rating,
            end_date,
        } = self;
        now::MetadataResult {
            overview,
            production_year,
            community_rating,
            genres,
            provider_ids,
            tagline,
            studios,
            tags,
            official_rating,
            end_date,
            name: None,
            original_title: None,
            sort_name: None,
            premiere_date: None,
            critic_rating: None,
            people: Vec::new(),
        }
    }
}

impl Convert for types::ItemQuery {
    type To = now::ItemQuery;
    fn convert(self) -> now::ItemQuery {
        let Self {
            kinds,
            parent_id,
            search_term,
            limit,
            user_id,
            is_played,
            is_favorite,
            is_resumable,
            genres,
            sort_by,
            sort_descending,
            ids,
        } = self;
        now::ItemQuery {
            scope: user_id.map_or(now::ItemScope::Server, now::ItemScope::User),
            kinds,
            parent_id,
            recursive: false,
            search_term,
            name: None,
            provider_ids: Vec::new(),
            studios: Vec::new(),
            tags: Vec::new(),
            person: None,
            limit,
            start_index: 0,
            count_total: false,
            is_played,
            is_favorite,
            is_resumable,
            genres,
            sort_by,
            sort_descending,
            ids,
        }
    }
}

// What the host hands a guest.
enums! {
    now => types FrameFormat { Gray8, Jpeg }
}
records! {
    now => types HttpResponse { status, headers, body }
    now => types ItemSummary {
        id, name, kind, path, parent_id, run_time_ticks, genres, premiere_date, date_created,
        community_rating, production_year, is_folder, played, is_favorite, playback_position_ticks
    } - {
        play_count, last_played_date, likes, artists, album_artists, album, index_number,
        index_number_end, parent_index_number, tags, provider_ids, media_type, overview, tagline,
        official_rating, critic_rating, original_title, sort_name, studios, series_id, series_name,
        season_id, season_name, episode_title, is_missing
    }
    now => types MediaTechnicalInfo { duration_ticks, has_audio, has_video, container }
    now => types AudioSpec { sample_rate, channels }
    now => types AudioChunk { start_ticks, samples; spec }
    now => types VideoFrame { ticks, width, height, data; format }
    now => types PluginRequest {
        method, path, query, headers, body, user_id, is_admin, is_authenticated
    }
}

impl types::Host for HostState {}

impl host::Host for HostState {
    fn log(&mut self, level: types::LogLevel, message: String) {
        now_host::Host::log(self, level.convert(), message);
    }

    fn get_config(&mut self) -> String {
        now_host::Host::get_config(self)
    }

    fn http_fetch(&mut self, request: types::HttpRequest) -> Result<types::HttpResponse, String> {
        now_host::Host::http_fetch(self, request.convert()).convert()
    }

    fn query_items(&mut self, query: types::ItemQuery) -> Result<Vec<types::ItemSummary>, String> {
        now_host::Host::query_items(self, query.convert())
            .map(|page| page.items)
            .convert()
    }

    fn get_state(&mut self, key: String) -> Option<Vec<u8>> {
        now_host::Host::get_state(self, key)
    }

    fn set_state(&mut self, key: String, value: Option<Vec<u8>>) -> Result<(), String> {
        now_host::Host::set_state(self, key, value)
    }

    fn next_up(&mut self, user_id: String, limit: u32) -> Result<Vec<types::ItemSummary>, String> {
        now_host::Host::next_up(self, user_id, limit).convert()
    }

    fn media_info(&mut self, item_id: String) -> Result<types::MediaTechnicalInfo, String> {
        now_host::Host::media_info(self, item_id).convert()
    }

    fn extract_audio(&mut self, window: types::AudioWindow) -> Result<types::AudioChunk, String> {
        now_host::Host::extract_audio(self, window.convert()).convert()
    }

    fn extract_frames(
        &mut self,
        request: types::FrameRequest,
    ) -> Result<Vec<types::VideoFrame>, String> {
        now_host::Host::extract_frames(self, request.convert()).convert()
    }

    fn set_user_data(
        &mut self,
        user_id: String,
        item_id: String,
        update: types::UserDataUpdate,
    ) -> Result<(), String> {
        now_host::Host::set_user_data(self, user_id, item_id, update.convert())
    }

    fn write_lyrics(
        &mut self,
        item_id: String,
        format: String,
        content: Vec<u8>,
    ) -> Result<(), String> {
        now_host::Host::write_lyrics(self, item_id, format, content)
    }

    fn write_subtitles(
        &mut self,
        item_id: String,
        language: String,
        format: String,
        content: Vec<u8>,
    ) -> Result<(), String> {
        now_host::Host::write_subtitles(self, item_id, language, format, content)
    }

    fn create_collection(&mut self, name: String, item_ids: Vec<String>) -> Result<String, String> {
        now_host::Host::create_collection(self, name, item_ids)
    }

    fn update_collection(
        &mut self,
        collection_id: String,
        add: Vec<String>,
        remove: Vec<String>,
    ) -> Result<(), String> {
        now_host::Host::update_collection(self, collection_id, add, remove)
    }

    fn extract_subtitle_track(
        &mut self,
        item_id: String,
        stream_index: u32,
    ) -> Result<Vec<u8>, String> {
        now_host::Host::extract_subtitle_track(self, item_id, stream_index)
    }

    fn write_media_segments(
        &mut self,
        item_id: String,
        segments: Vec<types::MediaSegment>,
    ) -> Result<(), String> {
        now_host::Host::write_media_segments(self, item_id, segments.convert())
    }
}
