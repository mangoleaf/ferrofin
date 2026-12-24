//! Leaf utilities for Ferrofin — the Rust port of Jellyfin's `Jellyfin.Extensions`.
//!
//! Most modules mirror a C# file from the `Jellyfin.Extensions` namespace,
//! translated to idiomatic Rust while preserving observable behavior (the
//! upstream xUnit tests are ported verbatim as the oracle). [`process_priority`]
//! is the OS process priority Jellyfin sets through .NET's
//! `Process.PriorityClass`, [`program_path`] finds a program on `$PATH`,
//! [`http_client`] holds the .NET `HttpClient`
//! defaults Jellyfin's outbound requests inherit, [`source_url`] is what a log
//! line may say about a source's URL, [`panic`](mod@panic)
//! reads a caught panic's message where upstream's `catch` reads
//! `Exception.Message`, and [`stable_sort`] is LINQ `OrderBy`'s tolerance of a
//! comparer that is not a total order. [`finite`] is `BaseItem.FiniteOrNull`,
//! shared by every crate that assigns a rating or gain, and
//! [`numeric_collation`] is the name order Jellyfin 12 sorts with.
//! [`invariant_float`] is .NET's `double`/`float` parse in the invariant
//! culture, which ASP.NET's query binder, the DLNA profile conditions, the
//! requested transcode level, the Live TV channel numbers and the image
//! foreground layer use. [`composite_format`] is `string.Format` in the
//! invariant culture, which fills Jellyfin's localized templates.
//! [`local_date_time`] is .NET's `ToUniversalTime` for a date that names no zone.
//! [`dotnet_json`] writes a JSON string as `System.Text.Json` escapes it, and
//! [`dotnet_path`] is `Path.GetDirectoryName` under the Unix or the Windows
//! rules. With the `tokio` feature, `keyed_locks` is the async keyed lock the C# takes from
//! `AsyncKeyedLock`, and `change_watch` tells a run whether its key changed
//! while it ran. [`address_key`](mod@address_key) is what a limit per client
//! address counts by.

pub mod address_key;
#[cfg(feature = "tokio")]
pub mod change_watch;
pub mod code_page;
pub mod composite_format;
pub mod current_culture;
pub mod directory_path;
pub mod dotnet_json;
pub mod dotnet_path;
pub mod error;
pub mod escape_charset;
pub mod file_helper;
pub mod finite;
pub mod guid_extensions;
pub mod http_client;
pub mod invariant_float;
#[cfg(feature = "tokio")]
pub mod keyed_locks;
pub mod local_date_time;
pub mod numeric_collation;
pub mod panic;
pub mod path_extensions;
pub mod path_helper;
pub mod process_priority;
pub mod program_path;
pub mod read_only_list_extension;
pub mod shuffle_extensions;
pub mod sort_name;
pub mod source_url;
pub mod split_string_extensions;
pub mod stable_sort;
pub mod stream_extensions;
pub mod string_extensions;
pub mod ticks;
mod transliteration;
