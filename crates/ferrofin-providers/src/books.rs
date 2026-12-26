//! Book and comic local metadata — port of `MediaBrowser.Providers/Books`.
//!
//! Local readers run in the configured library/server order — the first
//! with metadata wins. ComicProvider has three internal readers; EPUB and OPF
//! are independent local readers. The table shows the default order:
//!
//! | Order | Source | C# | What it reads |
//! |---|---|---|---|
//! | 1 | the `.cbz` archive comment | `ComicBookInfoProvider` | the ComicBookInfo JSON schema |
//! | 2 | `<stem>.xml`, else `ComicInfo.xml`, beside the file | `ExternalComicInfoProvider` | the ComicRack schema, as a sidecar |
//! | 3 | `ComicInfo.xml` inside a `.cbz` | `InternalComicInfoProvider` | the same schema, bundled |
//! | 4 | the OPF inside a `.epub` | `EpubProvider` | Dublin Core + Calibre |
//! | 5 | `<stem>.opf`, `content.opf`, or `metadata.opf` | `OpfProvider` | Dublin Core + Calibre |
//!
//! `OpfProvider` is unfiltered, so step 5 runs for a comic too — a `.cbz` in a
//! Calibre directory resolves through it.
//!
//! Covers come from an explicitly named `cover.<ext>` in a comic archive, else
//! its first page in name order (`ComicImageProvider`), or the EPUB's declared
//! cover (`EpubImageProvider`).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::Path;

use chrono::{DateTime, NaiveDate, TimeZone as _, Utc};
use ferrofin_util::invariant_float;
use serde::Deserialize;

use crate::xbmc::xml_reader::XmlCursor;

mod page_count;

pub use page_count::{
    DEFAULT_ARCHIVE_MAX_ENTRIES, NOMINAL_BOOK_RUN_TIME_TICKS, book_run_time_ticks,
    has_countable_pages,
};

/// The comic-archive extensions Jellyfin recognizes
/// (`ComicImageProvider._comicBookExtensions`).
pub const COMIC_EXTENSIONS: [&str; 4] = ["cb7", "cbr", "cbt", "cbz"];

/// The largest single archive entry this module will decompress into memory.
///
/// A cover page or an OPF document is kilobytes; the cap is what stops a
/// malicious `.cbz`/`.epub` from turning a scan into an OOM abort.
const MAX_ARCHIVE_ENTRY_BYTES: u64 = 128 * 1024 * 1024;

/// How long one run of the archive tool that reads a RAR comic may take
/// (`7z i`, listing the entries, or writing out the cover) before it is
/// killed.
const ARCHIVE_TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(1);

/// A tar block, the size of a tar header and of the head [`read_comic_cover`]
/// sniffs the archive format from.
const TAR_BLOCK_BYTES: usize = 512;

/// A tar header's checksum field.
const TAR_CHECKSUM_FIELD: std::ops::Range<usize> = 148..156;

/// The image extensions a comic page may have, for the cover extractor.
const PAGE_EXTENSIONS: [&str; 6] = ["png", "jpeg", "jpg", "webp", "bmp", "gif"];

/// A book's parsed metadata — the subset of the C# `Book` entity the readers
/// fill.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BookMetadata {
    /// `Name` — the title.
    pub name: Option<String>,
    /// `OriginalTitle` — a manga's original-language series name.
    pub original_title: Option<String>,
    /// `SeriesName`.
    pub series_name: Option<String>,
    /// `ForcedSortName` — the OPF's `file-as` refinement of the main title, or
    /// Calibre's `calibre:title_sort`.
    pub sort_name: Option<String>,
    /// `IndexNumber` — the issue or series index.
    pub index_number: Option<i32>,
    /// `Overview`.
    pub overview: Option<String>,
    /// `ProductionYear`.
    pub production_year: Option<i32>,
    /// `PremiereDate`.
    pub premiere_date: Option<DateTime<Utc>>,
    /// `Genres`.
    pub genres: Vec<String>,
    /// `Studios` — the publisher.
    pub studios: Vec<String>,
    /// `Tags`.
    pub tags: Vec<String>,
    /// `CommunityRating`.
    pub community_rating: Option<f64>,
    /// The item's language, when the source declares one.
    pub language: Option<String>,
    /// `ProviderIds` — an EPUB's ISBN/Amazon/Google identifiers.
    pub provider_ids: HashMap<String, String>,
    /// The credited people as `(name, person kind)`.
    pub people: Vec<(String, String)>,
}

impl BookMetadata {
    /// Whether any field was filled — C#'s `hasFoundMetadata`, which decides
    /// whether the reader reports a hit at all.
    #[must_use]
    pub fn has_metadata(&self) -> bool {
        self.name.is_some()
            || self.series_name.is_some()
            || self.index_number.is_some()
            || self.overview.is_some()
            || self.production_year.is_some()
            || !self.genres.is_empty()
            || !self.studios.is_empty()
            || !self.tags.is_empty()
            || !self.provider_ids.is_empty()
    }
}

/// Enabled local book readers in the library's configured order. Each reader
/// has upstream default order 50, so registration breaks unconfigured ties.
#[must_use]
pub fn book_metadata_readers(
    library: Option<&ferrofin_model::configuration::LibraryOptions>,
    global: Option<&ferrofin_model::configuration::MetadataOptions>,
) -> Vec<&'static str> {
    use crate::library_options::{fetcher_names, local_metadata_reader_rank};
    let mut readers = vec![
        fetcher_names::COMIC,
        fetcher_names::EPUB,
        fetcher_names::OPF,
    ];
    readers.retain(|name| {
        library.is_none_or(|library| {
            !library
                .disabled_local_metadata_readers
                .iter()
                .any(|disabled| disabled.eq_ignore_ascii_case(name))
        })
    });
    readers.sort_by_key(|name| local_metadata_reader_rank(library, global, name));
    readers
}

/// Reads the first successful local reader in the default registration order.
#[must_use]
pub fn read_book_metadata(path: &str) -> Option<BookMetadata> {
    read_book_metadata_with_readers(path, &book_metadata_readers(None, None))
}

/// Runs the selected local readers until one supplies metadata. Readers are
/// separate from image extraction and never merge fields across local sources,
/// matching `MetadataService.ExecuteMetadataProviders`' first-success break.
#[must_use]
pub fn read_book_metadata_with_readers(path: &str, readers: &[&str]) -> Option<BookMetadata> {
    use crate::library_options::fetcher_names;
    readers.iter().find_map(|reader| match *reader {
        fetcher_names::COMIC => read_comic_metadata(path),
        fetcher_names::EPUB if extension_of(path) == "epub" => read_epub_metadata(path),
        fetcher_names::OPF => read_sidecar(
            path,
            &["opf"],
            &["content.opf", "metadata.opf"],
            fetcher_names::OPF,
            LineEnds::AsWritten,
        )
        .and_then(|(opf, cursor)| {
            // The span gives `calibre_int`'s Debug line its file (see there).
            tracing::debug_span!("opf", path = %opf.display()).in_scope(|| opf_metadata(cursor))
        }),
        _ => None,
    })
}

/// The newest modification time among the files the enabled local readers
/// watch for `path` — `IHasItemChangeMonitor.HasChanged` of the Comic and
/// Open Packaging Format providers, whose test is `file.Exists && mtime >
/// item.DateLastSaved`, so any watched file being newer is the newest being
/// newer. `None` when no watched file exists.
///
/// - **Open Packaging Format** (`OpfProvider.GetXmlFile`): `<stem>.opf`, else
///   `content.opf`, else `metadata.opf` beside the book.
/// - **Comic Provider**: the external ComicInfo file (`ExternalComicInfoProvider`:
///   `<stem>.xml`, else `ComicInfo.xml`), and for a `.cbz` the book file itself
///   (`InternalComicInfoProvider` and `ComicBookInfoProvider`).
/// - The EPUB reader has no change monitor.
#[must_use]
pub fn book_change_mtime(path: &str, readers: &[&str]) -> Option<std::time::SystemTime> {
    use crate::library_options::fetcher_names;
    let file = Path::new(path);
    let dir = file.parent()?;
    let first_existing = |candidates: Vec<std::path::PathBuf>| {
        candidates.into_iter().find_map(|candidate| {
            let metadata = std::fs::metadata(candidate).ok()?;
            metadata.is_file().then_some(metadata.modified().ok()?)
        })
    };
    let mut newest: Option<std::time::SystemTime> = None;
    let mut consider = |mtime: Option<std::time::SystemTime>| {
        newest = newest.max(mtime);
    };
    for reader in readers {
        match *reader {
            fetcher_names::OPF => consider(first_existing(vec![
                file.with_extension("opf"),
                dir.join("content.opf"),
                dir.join("metadata.opf"),
            ])),
            fetcher_names::COMIC => {
                consider(first_existing(vec![
                    file.with_extension("xml"),
                    dir.join("ComicInfo.xml"),
                ]));
                if extension_of(path) == "cbz" {
                    consider(first_existing(vec![file.to_path_buf()]));
                }
            }
            _ => {}
        }
    }
    newest
}

/// ComicProvider's internal readers have a fixed registration order. The
/// external ComicInfo reader is applicable to any Book, including EPUB/PDF.
///
/// `ComicBookInfoProvider` and `InternalComicInfoProvider` both open a `.cbz`
/// as a ZIP and log an Error when it does not open. It is opened once here,
/// so a damaged one is one `warn!` (LOGGING.md: a per-file failure that the
/// scan handles), not two errors.
fn read_comic_metadata(path: &str) -> Option<BookMetadata> {
    use crate::library_options::fetcher_names::COMIC;
    let mut archive = None;
    if extension_of(path) == "cbz" {
        match open_zip(path) {
            Ok(zip) => archive = Some(zip),
            // A 7z, RAR or tar named `.cbz` is a comic that works: the cover
            // extractor opens it by its content. Only ZIP carries embedded
            // metadata, so that is no failure.
            Err(err) => match open_comic(path).map(|(_, format)| format) {
                Some(format) if format != ArchiveFormat::Zip => tracing::debug!(
                    provider = COMIC,
                    path,
                    ?format,
                    "the comic archive is not a ZIP: no embedded metadata to read"
                ),
                _ => tracing::warn!(
                    provider = COMIC,
                    path,
                    %err,
                    "the comic archive could not be read; its embedded metadata is skipped"
                ),
            },
        }
    } else {
        tracing::debug!(
            provider = COMIC,
            path,
            "not a .cbz: no archive comment or bundled ComicInfo.xml to read"
        );
    }
    if let Some(zip) = &archive
        && let Some(book) = read_comic_book_info(path, zip)
    {
        return Some(book);
    }
    // `ExternalComicInfoProvider` logs its Debug line for a sidecar that did
    // not load too, after `read_sidecar`'s warning.
    if let Some((_, cursor)) = read_sidecar(
        path,
        &["xml"],
        &["ComicInfo.xml"],
        COMIC,
        LineEnds::Normalized,
    ) {
        if let Some(book) = comic_info_metadata(cursor) {
            return Some(book);
        }
    } else {
        tracing::debug!(provider = COMIC, path, "no external ComicInfo metadata");
    }
    read_internal_comic_info(path, archive.as_mut()?)
}

/// `ComicBookInfoProvider.ReadMetadata`: the archive comment as ComicBookInfo
/// JSON. The comment is free text that any packer may fill, so a comment that
/// holds no ComicBookInfo is logged at `debug!` only, as upstream does. A JSON
/// `null` is one of those too: upstream logs it as an Error (its
/// deserializer returns `null` instead of throwing), but nothing is broken,
/// so it stays at `debug!` with the other non-ComicBookInfo comments.
fn read_comic_book_info(path: &str, archive: &ZipBook) -> Option<BookMetadata> {
    use crate::library_options::fetcher_names::COMIC;
    let parsed = match std::str::from_utf8(archive.comment()).map(str::trim) {
        Ok("") => {
            tracing::debug!(
                provider = COMIC,
                path,
                "no ComicBookInfo in the archive comment"
            );
            return None;
        }
        Ok(comment) => {
            serde_json::from_str::<ComicBookInfoFormat>(comment).map_err(|e| e.to_string())
        }
        Err(err) => Err(err.to_string()),
    };
    match parsed {
        Ok(format) => {
            // Upstream returns no metadata here without a line; one Debug line
            // tells this case from the ones above.
            let book = comic_book_info_metadata(format);
            if book.is_none() {
                tracing::debug!(
                    provider = COMIC,
                    path,
                    "the archive comment's ComicBookInfo holds no metadata"
                );
            }
            book
        }
        Err(err) => {
            tracing::debug!(
                provider = COMIC,
                path,
                %err,
                "the archive comment is not ComicBookInfo metadata"
            );
            None
        }
    }
}

/// `InternalComicInfoProvider.ReadMetadata`: the `ComicInfo.xml` bundled in
/// the archive. Upstream's Error for one that does not load is a `warn!`
/// here, for the reason [`read_comic_metadata`] gives.
fn read_internal_comic_info(path: &str, archive: &mut ZipBook) -> Option<BookMetadata> {
    use crate::library_options::fetcher_names::COMIC;
    match zip_xml_entry(archive, "comicinfo.xml", LineEnds::Normalized) {
        None => {
            tracing::debug!(
                provider = COMIC,
                path,
                "no ComicInfo.xml in the comic archive"
            );
            None
        }
        Some(Err(reason)) => {
            tracing::warn!(
                provider = COMIC,
                path,
                err = reason,
                "the comic archive's ComicInfo.xml could not be loaded"
            );
            None
        }
        Some(Ok(cursor)) => comic_info_metadata(cursor),
    }
}

/// Reads the first sidecar that exists beside `path`: one named after the
/// file's own stem with each of `stem_extensions`, then each of `fixed_names`
/// in the file's directory. Returns it with its path, as an XML document
/// read with `line_ends`.
///
/// A candidate file that exists but cannot be read is skipped for the next one;
/// a document that does not load ends the search. Both are logged as
/// `warn!` under `provider`, as `ExternalComicInfoProvider` logs a Warning
/// (and `MetadataService` an Error for `OpfProvider`'s). A fixed-name sidecar
/// is shared by every book in its directory, so a broken one is one line per
/// book that reads it (the `book` field tells them apart), as upstream logs
/// it per item.
fn read_sidecar(
    path: &str,
    stem_extensions: &[&str],
    fixed_names: &[&str],
    provider: &str,
    line_ends: LineEnds,
) -> Option<(std::path::PathBuf, XmlCursor)> {
    let file = Path::new(path);
    let dir = file.parent()?;
    let (sidecar, bytes) = stem_extensions
        .iter()
        .map(|extension| file.with_extension(extension))
        .chain(fixed_names.iter().map(|name| dir.join(name)))
        .find_map(|candidate| match std::fs::read(&candidate) {
            Ok(bytes) => Some((candidate, bytes)),
            // `FileInfo.Exists` is false for a directory too.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory
                ) =>
            {
                None
            }
            Err(err) => {
                tracing::warn!(
                    provider,
                    path = %candidate.display(),
                    book = path,
                    %err,
                    "the metadata file could not be read"
                );
                None
            }
        })?;
    match xml_document(&bytes, line_ends) {
        Ok(cursor) => Some((sidecar, cursor)),
        Err(reason) => {
            tracing::warn!(
                provider,
                path = %sidecar.display(),
                book = path,
                err = reason,
                "the metadata file could not be loaded"
            );
            None
        }
    }
}

/// What the .NET reader that loads a book's XML document does with its line
/// ends (measured on Jellyfin 12.4, gl-2029).
#[derive(Clone, Copy)]
enum LineEnds {
    /// `XmlReader.Create`, which `XDocument.Load` reads through: CR LF and a
    /// lone CR in the document are one line feed (XML 1.0, section 2.11). A
    /// character reference (`&#13;`) is not a line end and stays.
    Normalized,
    /// `XmlDocument.Load`, whose `XmlTextReader` has `Normalization` off: the
    /// text is as the document holds it, and so is an attribute value.
    AsWritten,
}

/// An XML file's bytes as a document, decoded as [`decode_xml`] does and read
/// with `line_ends`: the reason it does not load otherwise, as
/// `XDocument.Load` would throw.
///
/// An empty or blank file (an interrupted write) fails as "Root element is
/// missing" does. Beyond that, "does not load" is what the tokenizer refuses:
/// it accepts a document that is not well-formed (an end tag with another
/// name, a root never closed, a file cut off in its text), which
/// `XDocument.Load` and `XmlDocument.Load` refuse, so such a file is read for
/// what it holds. That is an open difference: owner decision pending, tracked
/// in gl-2032.
fn xml_document(bytes: &[u8], line_ends: LineEnds) -> Result<XmlCursor, &'static str> {
    let xml = decode_xml(bytes).ok_or("the bytes do not decode in the document's encoding")?;
    if xml.trim().is_empty() {
        return Err("the document is empty");
    }
    match line_ends {
        LineEnds::Normalized => XmlCursor::new(&xml),
        LineEnds::AsWritten => XmlCursor::as_written(&xml),
    }
    .map_err(|_| "the document is not well-formed XML")
}

/// Decodes an XML document as `XmlReader`/`XmlDocument.Load` do
/// (`XmlTextReaderImpl.DetectEncoding`): a UTF-32 or UTF-16 byte-order mark,
/// or a leading `<` in one of those encodings, picks the encoding; then a
/// UTF-8 BOM; otherwise the `<?xml … encoding="…"?>` declaration does, and
/// without one it is UTF-8. Bytes invalid in UTF-8, UTF-16 or UTF-32, or an
/// unknown declared encoding, fail the read as `XmlException` does: for those
/// `XmlReader` takes a decoder that throws (`UTF8BomThrowing`), or checks the
/// characters itself. A declared legacy encoding never fails it: `XmlReader`
/// takes `Encoding.GetEncoding`'s decoder, which replaces what it cannot
/// decode, and so does [`ferrofin_util::code_page::Decoder`], with what the
/// .NET code page of that name writes (gl-2011, measured on Jellyfin 12.4).
///
/// `encoding_rs` follows WHATWG labels, so a declared `ISO-8859-1` decodes as
/// windows-1252 (C1 controls upstream in 0x80–0x9F, punctuation here) and
/// `us-ascii` too (`?` upstream for a high byte). The unusual-octet UCS-4
/// orders (2143, 3412) are not recognised and read as UTF-8.
fn decode_xml(bytes: &[u8]) -> Option<String> {
    use encoding_rs::{REPLACEMENT, UTF_8, UTF_16BE, UTF_16LE};
    // UTF-32LE's BOM and leading `<` start like UTF-16LE's, so they come first.
    let (encoding, body) = match bytes {
        [0xFF, 0xFE, 0x00, 0x00, rest @ ..] => return decode_utf32(rest, u32::from_le_bytes),
        [0x00, 0x00, 0xFE, 0xFF, rest @ ..] => return decode_utf32(rest, u32::from_be_bytes),
        [b'<', 0x00, 0x00, 0x00, ..] => return decode_utf32(bytes, u32::from_le_bytes),
        [0x00, 0x00, 0x00, b'<', ..] => return decode_utf32(bytes, u32::from_be_bytes),
        [0xFF, 0xFE, rest @ ..] => (UTF_16LE, rest),
        [0xFE, 0xFF, rest @ ..] => (UTF_16BE, rest),
        [b'<', 0x00, ..] => (UTF_16LE, bytes),
        [0x00, b'<', ..] => (UTF_16BE, bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => (UTF_8, rest),
        _ => match declared_xml_encoding(bytes) {
            Some(label) => (encoding_rs::Encoding::for_label(label)?, bytes),
            None => (UTF_8, bytes),
        },
    };
    if [UTF_8, UTF_16LE, UTF_16BE, REPLACEMENT].contains(&encoding) {
        return encoding
            .decode_without_bom_handling_and_without_replacement(body)
            .map(std::borrow::Cow::into_owned);
    }
    let mut text = String::new();
    ferrofin_util::code_page::Decoder::declared(encoding).decode(body, true, &mut text);
    Some(text)
}

/// Strict UTF-32 in `unit`'s byte order (`encoding_rs` has none): an invalid
/// code point or a partial unit fails the read.
fn decode_utf32(bytes: &[u8], unit: fn([u8; 4]) -> u32) -> Option<String> {
    let (units, tail) = bytes.as_chunks::<4>();
    if !tail.is_empty() {
        return None;
    }
    units
        .iter()
        .map(|&quad| char::from_u32(unit(quad)))
        .collect()
}

/// The `encoding` label of a leading `<?xml … ?>` declaration, if it has one.
/// A `<?xml-stylesheet …?>` instruction is not a declaration.
fn declared_xml_encoding(bytes: &[u8]) -> Option<&[u8]> {
    let declaration = bytes.strip_prefix(b"<?xml")?;
    if !declaration.first()?.is_ascii_whitespace() {
        return None;
    }
    let declaration = &declaration[..declaration.windows(2).position(|w| w == b"?>")?];
    let key: &[u8] = b"encoding";
    let at = declaration.windows(key.len()).position(|w| w == key)?;
    let value = declaration[at + key.len()..]
        .trim_ascii_start()
        .strip_prefix(b"=")?
        .trim_ascii_start();
    let (&quote, value) = value
        .split_first()
        .filter(|(q, _)| matches!(q, b'"' | b'\''))?;
    Some(&value[..value.iter().position(|&b| b == quote)?])
}

/// An EPUB's metadata: the OPF the container points at.
///
/// Upstream's `EpubProvider` lets a damaged archive, container or OPF throw,
/// and `MetadataService` logs it as an Error; it is a `warn!` here, for the
/// reason [`read_comic_metadata`] gives. A missing container or OPF entry is
/// no failure upstream either.
fn read_epub_metadata(path: &str) -> Option<BookMetadata> {
    use crate::library_options::fetcher_names::EPUB;
    let mut archive = match open_zip(path) {
        Ok(archive) => archive,
        Err(err) => {
            tracing::warn!(provider = EPUB, path, %err, "the EPUB's archive could not be loaded");
            return None;
        }
    };
    // `EpubUtils.ReadContentFilePath` loads the container with `XDocument.Load`,
    // `EpubProvider` the OPF with `XmlDocument.Load`.
    let container = match zip_xml_entry(&mut archive, EPUB_CONTAINER, LineEnds::Normalized)? {
        Ok(container) => container,
        Err(err) => {
            tracing::warn!(
                provider = EPUB,
                path,
                err,
                "the EPUB's container could not be loaded"
            );
            return None;
        }
    };
    let opf_path = rootfile_path(container)?;
    let opf = match zip_xml_entry(&mut archive, &opf_path.to_lowercase(), LineEnds::AsWritten)? {
        Ok(opf) => opf,
        Err(err) => {
            tracing::warn!(
                provider = EPUB,
                path,
                err,
                "the EPUB's OPF could not be loaded"
            );
            return None;
        }
    };
    // The span gives `calibre_int`'s Debug line its file (see there).
    tracing::debug_span!("opf", path).in_scope(|| opf_metadata(opf))
}

/// Where an EPUB keeps its container document, lowercase.
const EPUB_CONTAINER: &str = "meta-inf/container.xml";

/// The OPF path an EPUB's `META-INF/container.xml` declares — port of
/// `EpubUtils.ReadContentFilePath`.
fn read_epub_content_path(path: &str) -> Option<String> {
    let container = read_archive_entry_text(path, EPUB_CONTAINER)?;
    rootfile_path(XmlCursor::new(&container).ok()?)
}

/// The first `<rootfile full-path>` of a loaded container document.
fn rootfile_path(mut cursor: XmlCursor) -> Option<String> {
    while !cursor.eof() {
        if cursor.is_element()
            && cursor.name().eq_ignore_ascii_case("rootfile")
            && let Some(full_path) = cursor.get_attribute("full-path")
        {
            let full_path = full_path.trim().to_owned();
            if !full_path.is_empty() {
                return Some(full_path);
            }
        }
        cursor.read();
    }
    None
}

/// Parses a ComicRack `ComicInfo.xml` document — port of
/// `ComicInfoReader.ReadComicBookMetadata` + `ReadPeopleMetadata`.
#[must_use]
pub fn parse_comic_info(xml: &str) -> Option<BookMetadata> {
    comic_info_metadata(XmlCursor::new(xml).ok()?)
}

/// [`parse_comic_info`] over a document already loaded.
fn comic_info_metadata(mut cursor: XmlCursor) -> Option<BookMetadata> {
    let mut book = BookMetadata::default();
    let mut is_manga = false;
    let mut alternate_series = None;
    let (mut year, mut month, mut day) = (None, None, None);
    // Step into the root element, as the NFO parsers do: reading the root's own
    // content would swallow the whole document in one go.
    cursor.move_to_content();
    cursor.read();
    while !cursor.eof() {
        if !cursor.is_element() {
            cursor.read();
            continue;
        }
        let name = cursor.name().to_ascii_lowercase();
        let value = cursor.read_element_content_as_string();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match name.as_str() {
            "title" => book.name = Some(value.to_owned()),
            "manga" => is_manga = value.eq_ignore_ascii_case("Yes"),
            "series" => book.series_name = Some(value.to_owned()),
            "number" => book.index_number = value.parse().ok(),
            "summary" => book.overview = Some(value.to_owned()),
            "year" => {
                year = value.parse::<i32>().ok();
                book.production_year = year;
            }
            "month" => month = value.parse::<u32>().ok(),
            "day" => day = value.parse::<u32>().ok(),
            "genre" => book.genres = split_commas(value),
            "publisher" => book.studios = vec![value.to_owned()],
            "languageiso" => book.language = Some(value.to_owned()),
            "alternateseries" => alternate_series = Some(value.to_owned()),
            "writer" => add_people(&mut book, value, "Author"),
            "penciller" => add_people(&mut book, value, "Penciller"),
            "inker" => add_people(&mut book, value, "Inker"),
            "letterer" => add_people(&mut book, value, "Letterer"),
            "coverartist" => add_people(&mut book, value, "CoverArtist"),
            "colourist" | "colorist" => add_people(&mut book, value, "Colorist"),
            _ => {}
        }
    }
    // ComicTagger stores a manga's original-language series in AlternateSeries.
    if is_manga {
        book.original_title = alternate_series;
    }
    book.premiere_date = three_part_date(year, month, day);
    book.has_metadata().then_some(book)
}

/// Parses a ComicBookInfo JSON document (a `.cbz`'s archive comment) — port of
/// `ComicBookInfoProvider.ReadComicBookMetadata`.
#[must_use]
pub fn parse_comic_book_info(json: &str) -> Option<BookMetadata> {
    comic_book_info_metadata(serde_json::from_str(json).ok()?)
}

/// [`parse_comic_book_info`] over a document already deserialized.
fn comic_book_info_metadata(format: ComicBookInfoFormat) -> Option<BookMetadata> {
    let comic = format.metadata?;
    let mut book = BookMetadata {
        name: non_empty(comic.title),
        series_name: non_empty(comic.series),
        overview: non_empty(comic.comments),
        production_year: comic.publication_year,
        index_number: comic.issue,
        tags: comic.tags,
        language: non_empty(comic.language),
        ..BookMetadata::default()
    };
    if let Some(genre) = non_empty(comic.genre) {
        book.genres = vec![genre];
    }
    if let Some(publisher) = non_empty(comic.publisher) {
        book.studios = vec![publisher];
    }
    book.premiere_date = match (comic.publication_year, comic.publication_month) {
        (Some(year), Some(month)) => u32::try_from(month)
            .ok()
            .and_then(|m| two_part_date(year, m)),
        _ => None,
    };
    for credit in comic.credits {
        let (Some(person), Some(role)) = (non_empty(credit.person), non_empty(credit.role)) else {
            continue;
        };
        // "Last, First" is stored by some taggers; C# flips it.
        let name = match person.split_once(',') {
            Some((last, first)) => format!("{} {}", first.trim(), last.trim()),
            None => person,
        };
        book.people.push((name, person_kind(&role)));
    }
    book.has_metadata().then_some(book)
}

/// Parses an Open Packaging Format document — port of `OpfReader.ReadOpfData`.
///
/// Reads the Dublin Core elements plus the two Calibre `<meta>` extensions
/// Jellyfin looks for (`calibre:series`/`series_index`/`rating`).
#[must_use]
pub fn parse_opf(xml: &str) -> Option<BookMetadata> {
    opf_metadata(XmlCursor::as_written(xml).ok()?)
}

/// [`parse_opf`] over a document already loaded.
fn opf_metadata(mut cursor: XmlCursor) -> Option<BookMetadata> {
    let mut book = BookMetadata::default();
    // EPUB 3 refines the title through sibling `<meta property=…>` elements
    // that point back at a `<dc:title id=…>`. They can appear either side of
    // the title they refine, so both are collected and resolved at the end.
    let mut titles: Vec<(Option<String>, String)> = Vec::new();
    let mut refinements: Vec<(String, String, String)> = Vec::new();
    let mut calibre_title_sort: Option<String> = None;
    let mut first_seen = HashSet::new();
    cursor.move_to_content();
    cursor.read();
    while !cursor.eof() {
        if !cursor.is_element() {
            cursor.read();
            continue;
        }
        let name = cursor.name().to_ascii_lowercase();
        // Descend through the container elements: reading their content would
        // swallow every child in one string.
        if matches!(
            name.rsplit(':').next().unwrap_or(&name),
            "package" | "metadata" | "manifest" | "spine" | "guide"
        ) {
            cursor.read();
            continue;
        }
        // Calibre's series/rating live on `<meta name= content= />` attributes,
        // which carry no element text; EPUB 3 refinements carry theirs as
        // element text keyed by `property`.
        if name == "meta" || name.ends_with(":meta") {
            if read_opf_meta(
                &mut cursor,
                &mut book,
                &mut refinements,
                &mut calibre_title_sort,
                &mut first_seen,
            ) {
                continue;
            }
            cursor.read();
            continue;
        }
        let element_id = cursor.get_attribute("id").map(str::to_owned);
        let scheme = cursor
            .get_attribute("opf:scheme")
            .or_else(|| cursor.get_attribute("scheme"))
            .map(str::to_owned);
        let role = cursor
            .get_attribute("opf:role")
            .or_else(|| cursor.get_attribute("role"))
            .map(str::to_owned);
        let local = name.rsplit(':').next().unwrap_or(&name).to_owned();
        let value = cursor.read_element_content_as_string();
        let value = value.trim();
        // `ReadStringInto` is `SelectSingleNode`: only the first element of
        // each of these counts, and a blank one leaves its field unset.
        let single = match local.as_str() {
            "description" | "publisher" | "language" | "date" => Some(local.clone()),
            "identifier" => scheme
                .as_deref()
                .and_then(opf_identifier_key)
                .map(|key| format!("identifier:{key}")),
            _ => None,
        };
        if single.is_some_and(|key| !first_seen.insert(key)) || value.is_empty() {
            continue;
        }
        match local.as_str() {
            "title" => titles.push((element_id, value.to_owned())),
            "description" => book.overview = Some(value.to_owned()),
            "publisher" => book.studios.push(value.to_owned()),
            "language" => book.language = Some(value.to_owned()),
            // "specification has no rules about content and some books combine
            // every genre into a single element" — C# splits on all five.
            "subject" => book.genres.extend(split_genres(value)),
            "date" => {
                if let Some(date) = parse_opf_date(value) {
                    book.production_year = Some(date.year());
                    book.premiere_date = Some(date.date);
                }
            }
            "identifier" => {
                if let Some(key) = scheme.as_deref().and_then(opf_identifier_key) {
                    book.provider_ids.insert(key.to_owned(), value.to_owned());
                }
            }
            "creator" => {
                let kind = opf_role(role.as_deref());
                for name in split_creators(value) {
                    book.people.push((name, kind.clone()));
                }
            }
            _ => {}
        }
    }
    // C# `FindMainTitle`: the title a `title-type` of `main` refines wins (the
    // loop keeps the LAST such match), else the first `<dc:title>`. Without
    // this an EPUB 3 that also declares a subtitle can name the book after it.
    book.name = refinements
        .iter()
        .filter(|(property, _, value)| {
            property == "title-type" && value.eq_ignore_ascii_case("main")
        })
        .filter_map(|(_, refines, _)| title_with_id(&titles, refines))
        .next_back()
        .or_else(|| titles.first().map(|(_, text)| text.clone()));
    // C# `FindSortTitle`: the first `file-as` refining a real title, then
    // OPF 2.0's `calibre:title_sort`.
    book.sort_name = refinements
        .iter()
        .filter(|(property, _, _)| property == "file-as")
        .find(|(_, refines, _)| title_with_id(&titles, refines).is_some())
        .map(|(_, _, value)| value.clone())
        .or(calibre_title_sort);
    book.has_metadata().then_some(book)
}

/// Applies one `<meta>` element to the book being parsed.
///
/// Returns `true` when the cursor was already advanced past the element (the
/// refinement branch reads its text), `false` when the caller must advance it.
fn read_opf_meta(
    cursor: &mut XmlCursor,
    book: &mut BookMetadata,
    refinements: &mut Vec<(String, String, String)>,
    calibre_title_sort: &mut Option<String>,
    first_seen: &mut HashSet<String>,
) -> bool {
    let meta_name = cursor
        .get_attribute("name")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let content = cursor
        .get_attribute("content")
        .unwrap_or_default()
        .to_owned();
    // Each of these is read with `SelectSingleNode` too: the first `<meta>`
    // of the name only, whatever its content.
    let first = meta_name.starts_with("calibre:") && first_seen.insert(format!("meta:{meta_name}"));
    match meta_name.as_str() {
        _ if !first => {}
        "calibre:series" => book.series_name = non_empty(Some(content)),
        "calibre:series_index" => book.index_number = calibre_int(&meta_name, &content),
        "calibre:rating" => {
            book.community_rating = calibre_int(&meta_name, &content).map(f64::from);
        }
        // OPF 2.0's sort title.
        "calibre:title_sort" => *calibre_title_sort = non_empty(Some(content)),
        _ => {}
    }
    // EPUB 3 refinements carry their value as element TEXT, keyed by
    // `property` and pointing at `refines="#id"`.
    let property = cursor
        .get_attribute("property")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(property.as_str(), "title-type" | "file-as") {
        return false;
    }
    let refines = cursor
        .get_attribute("refines")
        .unwrap_or_default()
        .trim_start_matches('#')
        .to_owned();
    let value = cursor.read_element_content_as_string();
    let value = value.trim();
    if !refines.is_empty() && !value.is_empty() {
        refinements.push((property, refines, value.to_owned()));
    }
    true
}

/// The text of the collected `<dc:title>` carrying `id`.
fn title_with_id(titles: &[(Option<String>, String)], id: &str) -> Option<String> {
    titles
        .iter()
        .find(|(title_id, _)| title_id.as_deref() == Some(id))
        .map(|(_, text)| text.clone())
}

/// A Calibre `<meta content>` number as `ReadInt32AttributeInto` stores it:
/// `Convert.ToInt32(Convert.ToDouble(value))`, which rounds half to even
/// (Calibre writes floats, `1.0`). `None` when it does not parse or does not
/// fit, where C# throws and the field stays unset.
///
/// C# logs the throw as an Error. Here it is a `debug!`: unlike a file that
/// does not load (a `warn!` in this module), the document read and the book
/// keeps its other fields, and a malformed value inside a metadata document
/// that loaded is logged at `debug!` elsewhere too (a malformed MusicBrainz id)
/// or not at all (a ComicInfo `<Number>` that does not parse, upstream too).
///
/// The line names its file through the `opf` span its callers open around
/// [`opf_metadata`], a deliberate exception to "no span on pure functions"
/// (LOGGING.md, rule 3): the parser has no path to pass, and the span is at
/// `debug` level, so it costs nothing at the default level.
fn calibre_int(meta: &str, content: &str) -> Option<i32> {
    let value = invariant_float::parse::<f64>(content)
        .map(f64::round_ties_even)
        .filter(|v| v.is_finite() && v.abs() <= f64::from(i32::MAX))
        .map(|v| {
            #[allow(clippy::cast_possible_truncation)]
            let rounded = v as i32;
            rounded
        });
    // C# converts only a non-empty attribute (`IsNullOrEmpty`).
    if value.is_none() && !content.is_empty() {
        tracing::debug!(
            meta,
            content = ?content,
            "the Calibre number does not convert to Int32; the field stays unset"
        );
    }
    value
}

/// The `ProviderIds` key an OPF `opf:scheme` maps to, or `None` for a scheme
/// Jellyfin does not record.
fn opf_identifier_key(scheme: &str) -> Option<&'static str> {
    match scheme.trim().to_ascii_uppercase().as_str() {
        "AMAZON" => Some("Amazon"),
        "GOOGLE" => Some("GoogleBooks"),
        "ISBN" => Some("ISBN"),
        _ => None,
    }
}

/// A ComicBookInfo credit role as a `PersonKind` name — port of
/// `ComicBookInfoProvider`'s case-sensitive `Enum.TryParse(person.Role, out
/// PersonKind)` with its `Unknown` fallback, then the `"Colorer"` → `Colorist`
/// special case, which ignores case (`StringComparison.OrdinalIgnoreCase`).
fn person_kind(role: &str) -> String {
    let kind = if role.eq_ignore_ascii_case("Colorer") {
        ferrofin_model::data::PersonKind::Colorist
    } else {
        ferrofin_model::json::enums::try_parse(role, false)
            .unwrap_or(ferrofin_model::data::PersonKind::Unknown)
    };
    kind.json_name().into_owned()
}

/// The person kind an OPF `opf:role` MARC relator marks — port of
/// `OpfReader.GetRole`, including its default-to-`Author` fallthrough.
fn opf_role(role: Option<&str>) -> String {
    match role.map(str::trim) {
        Some("arr") => "Arranger",
        Some("art") => "Artist",
        Some("edt") => "Editor",
        Some("ill") => "Illustrator",
        Some("lyr") => "Lyricist",
        Some("mus") => "AlbumArtist",
        Some("nrt") => "Narrator",
        Some("oth") => "Unknown",
        Some("trl") => "Translator",
        // `aut`/`aqt`/`aft`/`aui`, an unknown relator, and no role at all.
        _ => "Author",
    }
    .to_owned()
}

/// Splits one `<dc:creator>` into names — port of `FindAuthors`: entries are
/// separated by `;`, a `"Last, First"` pair is flipped, and an initial that is
/// not already followed by a space gets one (`"J.R.R. Tolkien"`).
fn split_creators(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let flipped = match entry.split_once(',') {
                Some((last, first)) if !last.trim().is_empty() && !first.trim().is_empty() => {
                    format!("{} {}", first.trim(), last.trim())
                }
                _ => entry.to_owned(),
            };
            expand_initials(&flipped)
        })
        .collect()
}

/// C# `InitialsRegex` — `(?<=\p{L})\.(?!\s|$)` replaced by `". "`: a period
/// that follows a letter and is not already followed by whitespace or the end
/// of the string gains a space.
fn expand_initials(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len());
    for (index, ch) in chars.iter().enumerate() {
        out.push(*ch);
        if *ch != '.' {
            continue;
        }
        let follows_letter = index
            .checked_sub(1)
            .and_then(|i| chars.get(i))
            .is_some_and(|prev| prev.is_alphabetic());
        let next_is_space_or_end = chars.get(index + 1).is_none_or(|next| next.is_whitespace());
        if follows_letter && !next_is_space_or_end {
            out.push(' ');
        }
    }
    out
}

/// A parsed OPF `<dc:date>`.
struct OpfDate {
    /// The instant, at midnight UTC.
    date: DateTime<Utc>,
}

impl OpfDate {
    /// The date's year.
    fn year(&self) -> i32 {
        self.date.format("%Y").to_string().parse().unwrap_or(0)
    }
}

/// Parses an OPF date, which may be a full timestamp or a bare `YYYY`.
fn parse_opf_date(value: &str) -> Option<OpfDate> {
    let value = value.trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(OpfDate {
            date: parsed.with_timezone(&Utc),
        });
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return Some(OpfDate {
            date: Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?),
        });
    }
    let year: i32 = value.get(..4)?.parse().ok()?;
    Some(OpfDate {
        date: Utc.from_utc_datetime(&NaiveDate::from_ymd_opt(year, 1, 1)?.and_hms_opt(0, 0, 0)?),
    })
}

/// Whether the Comic Book Archive Cover Extractor handles `path` — a comic
/// archive extension (`ComicImageProvider.GetImage`'s test), whether or not
/// this port can open that archive type.
#[must_use]
pub fn is_comic_path(path: &str) -> bool {
    COMIC_EXTENSIONS.contains(&extension_of(path).as_str())
}

/// Whether the EPUB cover extractor handles `path` (`EpubImageProvider.GetImage`
/// tests for `.epub`).
#[must_use]
pub fn is_epub_path(path: &str) -> bool {
    extension_of(path) == "epub"
}

/// The cover image bytes for a book, or `None` when none can be extracted.
///
/// A comic's cover is its first page (`ComicImageProvider`); an EPUB's is the
/// image its OPF declares as the cover (`EpubImageProvider`).
#[must_use]
pub fn read_book_cover(path: &str) -> Option<(String, Vec<u8>)> {
    if is_epub_path(path) {
        return read_epub_cover(path);
    }
    read_comic_cover(path)
}

/// A comic archive's cover (`ComicImageProvider`): an entry named
/// `cover.<ext>`, else its first page in key order (`pick_cover`). The
/// archive is opened as what its content is — ZIP, 7z, tar or RAR — whatever
/// its comic extension says; RAR through an external tool (`RarReader`).
/// `None` for anything else, a RAR archive with no tool to read it, or an
/// archive with no image.
#[must_use]
pub fn read_comic_cover(path: &str) -> Option<(String, Vec<u8>)> {
    if !COMIC_EXTENSIONS.contains(&extension_of(path).as_str()) {
        return None;
    }
    let (file, format) = open_comic(path)?;
    match format {
        ArchiveFormat::Zip => zip_cover(file),
        ArchiveFormat::SevenZip => seven_zip_cover(file),
        ArchiveFormat::Tar => tar_cover(file),
        ArchiveFormat::Rar => rar_cover(RarReader::get()?, path),
    }
}

/// The archive at `path`, opened at its start, and the format its first bytes
/// show (SharpCompress's `ArchiveFactory` reads the format from the content,
/// whatever the extension says). `None` for a file that is no archive known
/// here.
fn open_comic(path: &str) -> Option<(std::fs::File, ArchiveFormat)> {
    use std::io::{Read as _, Seek as _};
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = Vec::with_capacity(TAR_BLOCK_BYTES);
    (&mut file)
        .take(TAR_BLOCK_BYTES as u64)
        .read_to_end(&mut head)
        .ok()?;
    file.rewind().ok()?;
    Some((file, archive_format(&head)?))
}

/// What a comic archive really is, read from its first bytes as
/// SharpCompress's `ArchiveFactory` reads it, whatever its extension says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    Zip,
    SevenZip,
    Rar,
    Tar,
}

/// The format `head` (an archive's first 512 bytes, or all of a shorter one)
/// opens with: the ZIP, 7z and RAR signatures, else a tar header block.
fn archive_format(head: &[u8]) -> Option<ArchiveFormat> {
    if [b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"]
        .iter()
        .any(|signature| head.starts_with(*signature))
    {
        Some(ArchiveFormat::Zip)
    } else if head.starts_with(b"7z\xBC\xAF\x27\x1C") {
        Some(ArchiveFormat::SevenZip)
    } else if head.starts_with(b"Rar!\x1A\x07") {
        Some(ArchiveFormat::Rar)
    } else if is_tar_header(head) {
        Some(ArchiveFormat::Tar)
    } else {
        None
    }
}

/// Whether `head` starts with a tar header block: its checksum field holds
/// the sum of the block's bytes, with the field itself read as spaces
/// (`TarArchive.IsTarFile` reads a header and checks it). Old v7 archives
/// carry no `ustar` magic, so the checksum is what identifies a tar.
fn is_tar_header(head: &[u8]) -> bool {
    let Some(block) = head.get(..TAR_BLOCK_BYTES) else {
        return false;
    };
    let stored = std::str::from_utf8(&block[TAR_CHECKSUM_FIELD])
        .ok()
        .map(|field| field.trim_matches(|c: char| c == '\0' || c == ' '))
        .and_then(|field| u32::from_str_radix(field, 8).ok());
    let sum: u32 = block
        .iter()
        .enumerate()
        .map(|(i, byte)| {
            if TAR_CHECKSUM_FIELD.contains(&i) {
                u32::from(b' ')
            } else {
                u32::from(*byte)
            }
        })
        .sum();
    stored == Some(sum)
}

/// The cover of a ZIP comic ([`pick_cover`]).
fn zip_cover(file: std::fs::File) -> Option<(String, Vec<u8>)> {
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file)).ok()?;
    let names: Vec<String> = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok()?.name().ok().map(Cow::into_owned))
        .collect();
    let cover = pick_cover(&names)?;
    let mut entry = archive.by_name(&cover).ok()?;
    let bytes = read_capped(&mut entry)?;
    Some((cover, bytes))
}

/// The cover of a 7z comic ([`pick_cover`]). Entries are decoded in archive
/// order, as a solid archive requires, so each one before the cover is read
/// through and discarded (`Continue` drains and checks it). That costs CPU,
/// never memory, for whatever comes before the cover, as SharpCompress's
/// decoding does. Iteration stops at the cover: nothing after it is decoded,
/// so a damaged later block cannot discard a cover already read.
fn seven_zip_cover(file: std::fs::File) -> Option<(String, Vec<u8>)> {
    let mut reader =
        sevenz_rust2::ArchiveReader::new(file, sevenz_rust2::Password::empty()).ok()?;
    let names: Vec<String> = reader
        .archive()
        .files
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    let cover = pick_cover(&names)?;
    let mut bytes = None;
    reader
        .for_each_entries_with_decision(|entry, data| {
            if entry.name == cover {
                bytes = read_stream_capped(&entry.name, entry.size, data, MAX_ARCHIVE_ENTRY_BYTES);
                return Ok(sevenz_rust2::EntryDecision::Stop);
            }
            Ok(sevenz_rust2::EntryDecision::Continue)
        })
        .ok()?;
    Some((cover, bytes?))
}

/// The cover of a tar comic ([`pick_cover`]): one pass lists the entries, a
/// second reads the chosen one.
fn tar_cover(mut file: std::fs::File) -> Option<(String, Vec<u8>)> {
    use std::io::Seek as _;
    let key = |entry: &tar::Entry<'_, &std::fs::File>| {
        String::from_utf8_lossy(&entry.path_bytes()).into_owned()
    };
    let names: Vec<String> = tar::Archive::new(&file)
        .entries()
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| key(&entry)))
        .collect();
    let cover = pick_cover(&names)?;
    file.rewind().ok()?;
    let mut archive = tar::Archive::new(&file);
    let entry = archive
        .entries()
        .ok()?
        .filter_map(Result::ok)
        .find(|entry| key(entry) == cover)?;
    let size = entry.size();
    let bytes = read_stream_capped(&cover, size, entry, MAX_ARCHIVE_ENTRY_BYTES)?;
    Some((cover, bytes))
}

/// The cover of a RAR comic ([`pick_cover`]): one run of the tool lists the
/// entries, a second writes the chosen one to its stdout.
fn rar_cover(reader: &RarReader, path: &str) -> Option<(String, Vec<u8>)> {
    let program = reader.program();
    let listing = run_archive_tool(program, &reader.list_args(path), path)?;
    let cover = pick_cover(&reader.entries(&String::from_utf8_lossy(&listing)))?;
    let bytes = run_archive_tool(program, &reader.extract_args(path, &cover), &cover)?;
    // A name the tool did not match is written as nothing, and 7z exits 0.
    Some((cover, bytes)).filter(|(_, bytes)| !bytes.is_empty())
}

/// The external program RAR comics are read with. `ComicImageProvider` reads
/// RAR4 and RAR5 through SharpCompress; no pure-Rust reader does, and the
/// `unrar` bindings' licence is not compatible with GPL-3.0-only, so Ferrofin
/// runs a tool found on `$PATH`, as it finds ffmpeg, and links nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RarReader {
    /// 7-Zip's `7z`.
    SevenZip(std::path::PathBuf),
    /// libarchive's `bsdtar`.
    Bsdtar(std::path::PathBuf),
}

impl RarReader {
    /// The tool on `$PATH`, looked for once, on the first RAR comic.
    fn get() -> Option<&'static Self> {
        static READER: std::sync::OnceLock<Option<RarReader>> = std::sync::OnceLock::new();
        READER
            .get_or_init(|| Self::find(std::env::var_os("PATH").as_deref()))
            .as_ref()
    }

    /// `7z` when it decodes RAR, else `bsdtar`, else a `7z` that reads only
    /// uncompressed entries. Logs once when no tool decodes RAR.
    fn find(path_var: Option<&std::ffi::OsStr>) -> Option<Self> {
        use ferrofin_util::program_path::which_in;
        let seven_zip = which_in("7z", path_var);
        if seven_zip.as_deref().is_some_and(seven_zip_decodes_rar) {
            return seven_zip.map(Self::SevenZip);
        }
        if let Some(bsdtar) = which_in("bsdtar", path_var) {
            return Some(Self::Bsdtar(bsdtar));
        }
        if seven_zip.is_some() {
            tracing::warn!(
                "7z lists no RAR decoder (Debian and Ubuntu ship it as 7zip-rar or p7zip-rar) \
                 and bsdtar is not on PATH: compressed RAR comics get no cover"
            );
        } else {
            tracing::warn!("neither 7z nor bsdtar is on PATH: RAR comics get no cover");
        }
        seven_zip.map(Self::SevenZip)
    }

    fn program(&self) -> &Path {
        match self {
            Self::SevenZip(program) | Self::Bsdtar(program) => program,
        }
    }

    /// The arguments that list `archive`'s entries; 7z with wildcards off
    /// (`-spd`), or `What?.cbr` would list its siblings too.
    fn list_args(&self, archive: &str) -> Vec<String> {
        let args: &[&str] = match self {
            Self::SevenZip(_) => &["l", "-slt", "-spd", "--", archive],
            Self::Bsdtar(_) => &["-t", "-f", archive],
        };
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// The entry names in the tool's listing: `7z l -slt` gives a `Path = `
    /// line per entry, after the archive's own block and a `----------` line;
    /// bsdtar a name per line.
    fn entries(&self, listing: &str) -> Vec<String> {
        match self {
            Self::SevenZip(_) => listing
                .lines()
                .skip_while(|line| *line != "----------")
                .filter_map(|line| line.strip_prefix("Path = "))
                .map(str::to_owned)
                .collect(),
            Self::Bsdtar(_) => listing.lines().map(str::to_owned).collect(),
        }
    }

    /// The arguments that write the entry named exactly `entry` to stdout:
    /// 7z with wildcards off (`-spd`), bsdtar (which matches shell patterns)
    /// with the pattern characters escaped, stopping at the first match.
    fn extract_args(&self, archive: &str, entry: &str) -> Vec<String> {
        let mut pattern = String::with_capacity(entry.len());
        for c in entry.chars() {
            if matches!(c, '*' | '?' | '[' | '\\') {
                pattern.push('\\');
            }
            pattern.push(c);
        }
        let args: &[&str] = match self {
            Self::SevenZip(_) => &["x", "-so", "-spd", "-bd", "-y", "--", archive, entry],
            Self::Bsdtar(_) => &["-x", "-q", "-O", "-f", archive, "--", &pattern],
        };
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }
}

/// Whether `7z i` lists the RAR5 decoder. Debian and Ubuntu leave the RAR
/// decoders out of their 7-Zip and ship them in a non-free plugin; without
/// it 7z lists a RAR archive but extracts only its uncompressed entries.
fn seven_zip_decodes_rar(program: &Path) -> bool {
    run_archive_tool(program, &["i".to_owned()], "7z i")
        .is_some_and(|info| lists_rar_decoder(&String::from_utf8_lossy(&info)))
}

/// Whether `7z i`'s output has the RAR5 codec line (` 1   D     40305 Rar5`),
/// which ends in the codec's name; the RAR5 format's line ends in its
/// signature bytes.
fn lists_rar_decoder(info: &str) -> bool {
    info.lines()
        .any(|line| line.split_whitespace().last() == Some("Rar5"))
}

/// What an archive tool writes to stdout, when it exits successfully within
/// [`ARCHIVE_TOOL_TIMEOUT`]: at most [`MAX_ARCHIVE_ENTRY_BYTES`]
/// ([`read_stream_capped`]), past which, or past the timeout, the tool is
/// killed. `what` names the output in log lines. The tool runs with no shell
/// and a UTF-8 locale, so entry names are listed and matched as they are
/// stored.
fn run_archive_tool(program: &Path, args: &[String], what: &str) -> Option<Vec<u8>> {
    run_archive_tool_within(
        program,
        args,
        what,
        ARCHIVE_TOOL_TIMEOUT,
        MAX_ARCHIVE_ENTRY_BYTES,
    )
}

/// [`run_archive_tool`] with an explicit timeout and cap, so both can be
/// exercised without a minute's wait or 128 MiB of output.
fn run_archive_tool_within(
    program: &Path,
    args: &[String],
    what: &str,
    timeout: std::time::Duration,
    cap: u64,
) -> Option<Vec<u8>> {
    use std::process::Stdio;
    let mut child = std::process::Command::new(program)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .inspect_err(|err| {
            tracing::debug!(%err, program = %program.display(), "archive tool did not start");
        })
        .ok()?;
    let stdout = child.stdout.take();
    let name = what.to_owned();
    let (sender, receiver) = std::sync::mpsc::channel();
    // A thread that cannot start drops the sender, and the tool is killed below.
    if let Err(err) = std::thread::Builder::new().spawn(move || {
        let output = stdout.and_then(|stdout| read_stream_capped(&name, 0, stdout, cap));
        // The receiver is gone after a timeout: there is no one left to tell.
        let _ = sender.send(output);
    }) {
        tracing::debug!(%err, "archive tool output reader did not start");
    }
    let output = match receiver.recv_timeout(timeout) {
        Ok(output) => output,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!(program = %program.display(), ?args, "archive tool timed out; killed");
            None
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
    };
    if output.is_none() {
        // Ignored: a tool that has already exited cannot be killed, and is reaped below.
        let _ = child.kill();
    }
    // With its stdout read to the end the tool is exiting; its status says
    // whether what it wrote is whole.
    let status = child
        .wait()
        .inspect_err(|err| tracing::debug!(%err, "archive tool could not be waited for"))
        .ok()?;
    if !status.success() {
        tracing::debug!(program = %program.display(), ?args, %status, "archive tool failed");
        return None;
    }
    output
}

/// `ComicImageProvider.FindCoverEntryInArchiveAsync`: the entry named exactly
/// `cover.<ext>`, trying the cover extensions in their order; else the first
/// image entry in the order LINQ's `OrderBy(x => x.Key)` gives
/// ([`dotnet_key_order`]). Skipping the first pass hands back page 001 for
/// every comic that names its cover.
fn pick_cover(names: &[String]) -> Option<String> {
    let explicit = PAGE_EXTENSIONS.iter().find_map(|ext| {
        let wanted = format!("cover.{ext}");
        names.iter().find(|name| **name == wanted)
    });
    explicit
        .or_else(|| {
            names
                .iter()
                .filter(|name| PAGE_EXTENSIONS.contains(&extension_of(name).as_str()))
                .min_by(|a, b| dotnet_key_order(a, b))
        })
        .cloned()
}

/// The order .NET's culture-aware default comparer gives two keys,
/// approximated: case is ignored first, then at the first letter that
/// differs only in case the lower-case one comes first (ICU's tertiary
/// order), then ordinal. Punctuation and digits keep their code-point order,
/// where ICU weighs punctuation first.
fn dotnet_key_order(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| {
            a.chars()
                .zip(b.chars())
                .find(|(x, y)| x != y)
                .map_or(std::cmp::Ordering::Equal, |(x, y)| {
                    y.is_lowercase().cmp(&x.is_lowercase())
                })
        })
        .then_with(|| a.cmp(b))
}

/// The EPUB's declared cover image (`EpubImageProvider`).
#[must_use]
pub fn read_epub_cover(path: &str) -> Option<(String, Vec<u8>)> {
    let opf_path = read_epub_content_path(path)?;
    let opf = read_archive_entry_text(path, &opf_path.to_lowercase())?;
    // C# `ReadCoverPath` probes in order: a manifest item with
    // `properties="cover-image"` (the EPUB 3 way), then the image with id
    // `cover` (its `id='*cover-image'` probe is a literal that never
    // matches), and only then `<meta name="cover" content="…"/>`: the image
    // at `Images/<content>`, else the manifest item with that id.
    let href = epub_manifest_href_by_property(&opf, "cover-image")
        .or_else(|| epub_manifest_href(&opf, "cover"))
        .or_else(|| {
            epub_cover_id(&opf).and_then(|content| {
                epub_manifest_image_at(&opf, &format!("Images/{content}"))
                    .or_else(|| epub_manifest_href(&opf, &content))
            })
        })?;
    // Manifest hrefs are relative to the OPF's own directory.
    let root = Path::new(&opf_path)
        .parent()
        .map_or_default(|p| p.to_string_lossy().into_owned());
    let entry = if root.is_empty() {
        href.clone()
    } else {
        format!("{root}/{href}")
    };
    let bytes = read_archive_entry_bytes(path, &entry.to_lowercase())?;
    Some((href, bytes))
}

/// The manifest id an EPUB's `<meta name="cover" content="…"/>` points at.
fn epub_cover_id(opf: &str) -> Option<String> {
    let Ok(mut cursor) = XmlCursor::as_written(opf) else {
        return None;
    };
    while !cursor.eof() {
        if cursor.is_element()
            && cursor.name().eq_ignore_ascii_case("meta")
            && cursor
                .get_attribute("name")
                .is_some_and(|n| n.eq_ignore_ascii_case("cover"))
            && let Some(content) = cursor.get_attribute("content")
        {
            let content = content.trim().to_owned();
            if !content.is_empty() {
                return Some(content);
            }
        }
        cursor.read();
    }
    None
}

/// The `href` of the manifest item carrying `properties="…"` — the EPUB 3
/// declaration, which most modern books use instead of the `<meta>` pointer.
fn epub_manifest_href_by_property(opf: &str, property: &str) -> Option<String> {
    let Ok(mut cursor) = XmlCursor::as_written(opf) else {
        return None;
    };
    while !cursor.eof() {
        if cursor.is_element()
            && cursor.name().eq_ignore_ascii_case("item")
            && cursor
                .get_attribute("properties")
                .is_some_and(|v| v.split_whitespace().any(|p| p == property))
            && cursor
                .get_attribute("media-type")
                .is_some_and(is_image_media_type)
            && let Some(href) = cursor.get_attribute("href")
        {
            let href = href.trim().to_owned();
            if !href.is_empty() {
                return Some(href);
            }
        }
        cursor.read();
    }
    None
}

/// `href` when a manifest image item has exactly that `href`
/// (`//opf:item[@href='…']` with an image media type).
fn epub_manifest_image_at(opf: &str, href: &str) -> Option<String> {
    let Ok(mut cursor) = XmlCursor::as_written(opf) else {
        return None;
    };
    while !cursor.eof() {
        if cursor.is_element()
            && cursor.name().eq_ignore_ascii_case("item")
            && cursor.get_attribute("href") == Some(href)
            && cursor
                .get_attribute("media-type")
                .is_some_and(is_image_media_type)
        {
            return Some(href.to_owned());
        }
        cursor.read();
    }
    None
}

/// Whether a manifest `media-type` names an image — C# `IsValidImage`.
fn is_image_media_type(media_type: &str) -> bool {
    media_type.trim().to_ascii_lowercase().starts_with("image/")
}

/// The `href` of the manifest item with `id`.
fn epub_manifest_href(opf: &str, id: &str) -> Option<String> {
    let Ok(mut cursor) = XmlCursor::as_written(opf) else {
        return None;
    };
    while !cursor.eof() {
        if cursor.is_element()
            && cursor.name().eq_ignore_ascii_case("item")
            && cursor.get_attribute("id").is_some_and(|v| v == id)
            // C# probes `//opf:item[@id='cover' and @media-type='image/*']`:
            // the common EPUB 2 `id="cover"` points at an XHTML wrapper page,
            // and attaching that as the cover would store markup as an image.
            && cursor.get_attribute("media-type").is_some_and(is_image_media_type)
            && let Some(href) = cursor.get_attribute("href")
        {
            let href = href.trim().to_owned();
            if !href.is_empty() {
                return Some(href);
            }
        }
        cursor.read();
    }
    None
}

/// A ZIP-based book (`.cbz`, `.epub`), opened for reading.
type ZipBook = zip::ZipArchive<std::io::BufReader<std::fs::File>>;

/// Opens `path` as a ZIP archive.
fn open_zip(path: &str) -> zip::result::ZipResult<ZipBook> {
    let file = std::fs::File::open(path)?;
    zip::ZipArchive::new(std::io::BufReader::new(file))
}

/// The index of the archive entry named `wanted_lower`, matched
/// case-insensitively.
fn zip_entry_index(archive: &mut ZipBook, wanted_lower: &str) -> Option<usize> {
    (0..archive.len()).find(|i| {
        archive.by_index(*i).is_ok_and(|e| {
            e.name()
                .is_ok_and(|name| name.to_lowercase() == wanted_lower)
        })
    })
}

/// One archive entry's bytes, matched case-insensitively by name.
fn read_archive_entry_bytes(path: &str, wanted_lower: &str) -> Option<Vec<u8>> {
    // Embedded metadata is read from ZIP only, as upstream's
    // `InternalComicInfoProvider` and `ComicBookInfoProvider` read `.cbz`
    // through `ZipFile`; only the cover extractor opens the other formats.
    if !matches!(extension_of(path).as_str(), "cbz" | "epub") {
        return None;
    }
    let mut archive = open_zip(path).ok()?;
    let index = zip_entry_index(&mut archive, wanted_lower)?;
    let mut entry = archive.by_index(index).ok()?;
    read_capped(&mut entry)
}

/// The archive entry named `wanted_lower` as an XML document read with
/// `line_ends`: `None` when the archive has no such entry, else the document
/// or the reason it does not load. An entry over the size cap also has
/// [`read_stream_capped`]'s line, which names the entry but not the book; this
/// one names the book.
fn zip_xml_entry(
    archive: &mut ZipBook,
    wanted_lower: &str,
    line_ends: LineEnds,
) -> Option<Result<XmlCursor, &'static str>> {
    let index = zip_entry_index(archive, wanted_lower)?;
    let bytes = archive
        .by_index(index)
        .ok()
        .and_then(|mut entry| read_capped(&mut entry));
    Some(
        bytes
            .ok_or("the entry is over the size cap or does not decompress")
            .and_then(|bytes| xml_document(&bytes, line_ends)),
    )
}

/// Reads one archive entry, refusing anything that inflates past
/// [`MAX_ARCHIVE_ENTRY_BYTES`].
///
/// A comic page or an OPF is kilobytes. The cap is enforced on the BYTES READ,
/// not on `ZipFile.size()`: that header field is attacker-controlled, so a
/// zip bomb declaring a small size would sail past a header check and then
/// inflate unbounded into memory. C# catches the resulting exception; an
/// unbounded read here would abort the process on OOM instead.
fn read_capped(entry: &mut zip::read::ZipFile<'_, impl std::io::Read>) -> Option<Vec<u8>> {
    read_capped_to(entry, MAX_ARCHIVE_ENTRY_BYTES)
}

/// [`read_capped`] with an explicit cap, so the read-side enforcement can be
/// exercised without a 128 MiB fixture.
fn read_capped_to(
    entry: &mut zip::read::ZipFile<'_, impl std::io::Read>,
    cap: u64,
) -> Option<Vec<u8>> {
    // Only names the entry in a log line: an undecodable name is shown lossily.
    let name = entry.name().map_or_else(
        |_| String::from_utf8_lossy(entry.name_raw()).into_owned(),
        Cow::into_owned,
    );
    let size = entry.size();
    read_stream_capped(&name, size, entry, cap)
}

/// Reads the archive entry `name` from `stream`, at most `cap` bytes, whatever
/// the archive format; `declared` is the size its header claims.
fn read_stream_capped(
    name: &str,
    declared: u64,
    stream: impl std::io::Read,
    cap: u64,
) -> Option<Vec<u8>> {
    // The declared size is still worth honouring as a capacity hint and as a
    // cheap early-out, but only ever as a hint.
    if declared > cap {
        tracing::warn!(
            entry = name,
            size = declared,
            "archive entry is implausibly large; skipping"
        );
        return None;
    }
    // The capacity hint is bounded by the cap as well as by the declared size,
    // so a lying header cannot make this allocate more than one capped read
    // could ever fill.
    let hint = usize::try_from(declared.min(cap)).unwrap_or_default();
    let mut bytes = Vec::with_capacity(hint);
    // One byte past the cap is enough to tell "at the limit" from "over it".
    stream
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > cap {
        tracing::warn!(
            entry = name,
            "archive entry inflated past the cap; skipping"
        );
        return None;
    }
    Some(bytes)
}

/// One archive entry as XML text, decoded as [`decode_xml`] does.
fn read_archive_entry_text(path: &str, wanted_lower: &str) -> Option<String> {
    let bytes = read_archive_entry_bytes(path, wanted_lower)?;
    decode_xml(&bytes)
}

/// The lowercase extension (no dot) of a path, or `""`.
fn extension_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.')
        .map_or_default(|(_, ext)| ext.to_ascii_lowercase())
}

/// Splits an OPF `<dc:subject>` on the separators C# uses (`/`, `&`, `,`, `;`
/// and `" - "`), trimming and dropping empties.
fn split_genres(value: &str) -> Vec<String> {
    value
        .replace(" - ", ",")
        .replace(['/', '&', ';'], ",")
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Splits a comma-separated list, trimming and dropping empties.
fn split_commas(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Adds one credit per comma-separated name.
fn add_people(book: &mut BookMetadata, value: &str, kind: &str) {
    for name in split_commas(value) {
        book.people.push((name, kind.to_owned()));
    }
}

/// A `None` for an absent or blank string.
fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// A `(year, month, day)` triple as a UTC instant.
///
/// C# `ReadThreePartDateInto` initialises all three parts to `0` and lets
/// `new DateTime(year, month, day)` throw for a missing part, catching the
/// exception and recording no date — so a `ComicInfo.xml` carrying only
/// `<Year>` yields **no** `PremiereDate`, not January 1st.
fn three_part_date(
    year: Option<i32>,
    month: Option<u32>,
    day: Option<u32>,
) -> Option<DateTime<Utc>> {
    let date = NaiveDate::from_ymd_opt(year?, month?, day?)?;
    Some(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?))
}

/// A `(year, month)` pair as a UTC instant — C# `ReadTwoPartDateInto`, which
/// passes `1` for the day, so a year+month pair *does* yield a date.
fn two_part_date(year: i32, month: u32) -> Option<DateTime<Utc>> {
    let date = NaiveDate::from_ymd_opt(year, month, 1)?;
    Some(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?))
}

/// The ComicBookInfo JSON envelope (`{"ComicBookInfo/1.0": {…}}`).
#[derive(Debug, Deserialize)]
struct ComicBookInfoFormat {
    #[serde(rename = "ComicBookInfo/1.0")]
    metadata: Option<ComicBookInfoMetadata>,
}

/// The ComicBookInfo metadata object.
#[derive(Debug, Deserialize)]
struct ComicBookInfoMetadata {
    #[serde(default)]
    series: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    publisher: Option<String>,
    #[serde(rename = "publicationMonth", default)]
    publication_month: Option<i32>,
    #[serde(rename = "publicationYear", default)]
    publication_year: Option<i32>,
    #[serde(default)]
    issue: Option<i32>,
    #[serde(default)]
    genre: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    credits: Vec<ComicBookInfoCredit>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    comments: Option<String>,
}

/// One ComicBookInfo credit.
#[derive(Debug, Deserialize)]
struct ComicBookInfoCredit {
    #[serde(default)]
    person: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

#[cfg(test)]
mod change_monitor_tests {
    use super::*;
    use crate::library_options::fetcher_names::{COMIC, EPUB, OPF};
    use std::time::{Duration, SystemTime};

    fn touch(path: &Path, age_secs: u64) -> SystemTime {
        std::fs::write(path, "x").unwrap();
        let mtime = SystemTime::now() - Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    /// `OpfProvider`/`ComicProvider.HasChanged`: each enabled reader watches
    /// its own file, the first of its candidates that exists, and the newest
    /// watched file decides.
    #[test]
    fn readers_watch_their_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let book = dir.path().join("Story.epub");
        let book = book.to_str().unwrap();
        assert_eq!(book_change_mtime(book, &[COMIC, EPUB, OPF]), None);

        let opf_specific = touch(&dir.path().join("Story.opf"), 300);
        touch(&dir.path().join("content.opf"), 10);
        // The specific name wins over content.opf, and it is the only OPF watched.
        assert_eq!(book_change_mtime(book, &[OPF]), Some(opf_specific));
        // The EPUB reader has no monitor; the Comic reader does not watch OPFs.
        assert_eq!(book_change_mtime(book, &[EPUB]), None);
        assert_eq!(book_change_mtime(book, &[COMIC]), None);

        let comic_xml = touch(&dir.path().join("ComicInfo.xml"), 100);
        assert_eq!(book_change_mtime(book, &[COMIC]), Some(comic_xml));
        // Both enabled: the newer of the two files.
        assert_eq!(book_change_mtime(book, &[COMIC, OPF]), Some(comic_xml));
        let stem_xml = touch(&dir.path().join("Story.xml"), 5);
        assert_eq!(book_change_mtime(book, &[COMIC]), Some(stem_xml));
    }

    #[test]
    fn a_cbz_is_watched_itself_but_other_comic_formats_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("Issue.cbz");
        let cbr = dir.path().join("Issue.cbr");
        let cbz_time = touch(&cbz, 20);
        touch(&cbr, 20);
        assert_eq!(
            book_change_mtime(cbz.to_str().unwrap(), &[COMIC]),
            Some(cbz_time)
        );
        assert_eq!(book_change_mtime(cbr.to_str().unwrap(), &[COMIC]), None);
        assert_eq!(book_change_mtime(cbz.to_str().unwrap(), &[OPF]), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comic_info_maps_the_comicrack_schema() {
        let book = parse_comic_info(
            r"<ComicInfo>
                <Title>The Killing Joke</Title>
                <Series>Batman</Series>
                <Number>1</Number>
                <Summary>One bad day.</Summary>
                <Year>1988</Year><Month>3</Month><Day>29</Day>
                <Genre>Superhero, Crime</Genre>
                <Publisher>DC Comics</Publisher>
                <Writer>Alan Moore</Writer>
                <Penciller>Brian Bolland</Penciller>
                <Colourist>John Higgins</Colourist>
              </ComicInfo>",
        )
        .expect("metadata");
        assert_eq!(book.name.as_deref(), Some("The Killing Joke"));
        assert_eq!(book.series_name.as_deref(), Some("Batman"));
        assert_eq!(book.index_number, Some(1));
        assert_eq!(book.overview.as_deref(), Some("One bad day."));
        assert_eq!(book.production_year, Some(1988));
        assert_eq!(book.genres, ["Superhero", "Crime"]);
        assert_eq!(book.studios, ["DC Comics"]);
        assert_eq!(
            book.premiere_date.map(|d| d.format("%Y-%m-%d").to_string()),
            Some("1988-03-29".to_owned())
        );
        assert_eq!(
            book.people,
            [
                ("Alan Moore".to_owned(), "Author".to_owned()),
                ("Brian Bolland".to_owned(), "Penciller".to_owned()),
                ("John Higgins".to_owned(), "Colorist".to_owned()),
            ]
        );
    }

    #[test]
    fn a_manga_keeps_its_alternate_series_as_the_original_title() {
        // ComicTagger writes the original-language series into AlternateSeries.
        let manga = parse_comic_info(
            r"<ComicInfo><Series>Attack on Titan</Series><Manga>Yes</Manga>
              <AlternateSeries>Shingeki no Kyojin</AlternateSeries></ComicInfo>",
        )
        .expect("metadata");
        assert_eq!(manga.original_title.as_deref(), Some("Shingeki no Kyojin"));
        // A non-manga's AlternateSeries is a cross-over arc, not a title.
        let comic = parse_comic_info(
            r"<ComicInfo><Series>Batman</Series>
              <AlternateSeries>Knightfall</AlternateSeries></ComicInfo>",
        )
        .expect("metadata");
        assert_eq!(comic.original_title, None);
    }

    #[test]
    fn an_empty_comic_info_is_not_a_hit() {
        assert!(parse_comic_info("<ComicInfo></ComicInfo>").is_none());
        assert!(parse_comic_info("not xml at all").is_none());
    }

    #[test]
    fn comic_book_info_maps_its_json_schema() {
        let book = parse_comic_book_info(
            r#"{"appID":"x","ComicBookInfo/1.0":{
                "series":"Batman","title":"The Killing Joke","publisher":"DC Comics",
                "publicationMonth":3,"publicationYear":1988,"issue":1,
                "genre":"Superhero","comments":"One bad day.","tags":["classic"],
                "credits":[{"person":"Moore, Alan","role":"Writer"},
                           {"person":"John Higgins","role":"Colorer"}]}}"#,
        )
        .expect("metadata");
        assert_eq!(book.name.as_deref(), Some("The Killing Joke"));
        assert_eq!(book.tags, ["classic"]);
        assert_eq!(book.index_number, Some(1));
        assert_eq!(
            book.premiere_date.map(|d| d.format("%Y-%m-%d").to_string()),
            Some("1988-03-01".to_owned())
        );
        // "Last, First" is flipped, and the Colorer spelling is normalized.
        assert_eq!(
            book.people,
            [
                ("Alan Moore".to_owned(), "Writer".to_owned()),
                ("John Higgins".to_owned(), "Colorist".to_owned()),
            ]
        );
    }

    #[test]
    fn a_comic_book_info_without_metadata_is_not_a_hit() {
        assert!(parse_comic_book_info(r#"{"appID":"x"}"#).is_none());
        assert!(parse_comic_book_info("{}").is_none());
    }

    #[test]
    fn opf_maps_dublin_core_and_calibre_fields() {
        let book = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
                <metadata>
                  <dc:title>Dune</dc:title>
                  <dc:creator opf:role="aut">Frank Herbert</dc:creator>
                  <dc:description>Arrakis.</dc:description>
                  <dc:publisher>Chilton Books</dc:publisher>
                  <dc:language>en</dc:language>
                  <dc:subject>Science Fiction</dc:subject>
                  <dc:date>1965-08-01</dc:date>
                  <dc:identifier opf:scheme="ISBN">9780441013593</dc:identifier>
                  <meta name="calibre:series" content="Dune Chronicles"/>
                  <meta name="calibre:series_index" content="1"/>
                  <meta name="calibre:rating" content="8"/>
                </metadata>
              </package>"#,
        )
        .expect("metadata");
        assert_eq!(book.name.as_deref(), Some("Dune"));
        assert_eq!(book.overview.as_deref(), Some("Arrakis."));
        assert_eq!(book.studios, ["Chilton Books"]);
        assert_eq!(book.genres, ["Science Fiction"]);
        assert_eq!(book.production_year, Some(1965));
        assert_eq!(book.provider_ids["ISBN"], "9780441013593");
        assert_eq!(book.series_name.as_deref(), Some("Dune Chronicles"));
        assert_eq!(book.index_number, Some(1));
        assert_eq!(book.community_rating, Some(8.0));
        assert_eq!(
            book.people,
            [("Frank Herbert".to_owned(), "Author".to_owned())]
        );
    }

    /// `OpfReader.ReadStringInto` is `SelectSingleNode`: the first element of
    /// a kind in document order, and nothing at all when that one is blank or
    /// (a date) does not parse — never a later one.
    #[test]
    fn only_the_first_single_valued_element_counts() {
        let book = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
                <metadata>
                  <dc:title>T</dc:title>
                  <dc:description>First.</dc:description>
                  <dc:description>Second.</dc:description>
                  <dc:publisher>Print House</dc:publisher>
                  <dc:publisher>Ebook House</dc:publisher>
                  <dc:language>en</dc:language>
                  <dc:language>fr</dc:language>
                  <dc:date opf:event="publication">1996-02-01</dc:date>
                  <dc:date opf:event="conversion">2021-03-09T18:31:22+00:00</dc:date>
                  <dc:identifier opf:scheme="ISBN">9780000000001</dc:identifier>
                  <dc:identifier opf:scheme="ISBN">9780000000002</dc:identifier>
                </metadata>
              </package>"#,
        )
        .expect("metadata");
        assert_eq!(book.overview.as_deref(), Some("First."));
        assert_eq!(book.studios, ["Print House"]);
        assert_eq!(book.language.as_deref(), Some("en"));
        assert_eq!(book.production_year, Some(1996));
        assert_eq!(book.provider_ids["ISBN"], "9780000000001");

        let book = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                <dc:title>T</dc:title>
                <dc:description>  </dc:description>
                <dc:description>Later.</dc:description>
                <dc:date>not a date</dc:date>
                <dc:date>1965</dc:date>
              </package>"#,
        )
        .expect("metadata");
        assert_eq!(book.overview, None, "a blank first description");
        assert_eq!(book.production_year, None, "an unparseable first date");
    }

    /// `ReadInt32AttributeInto` stores `Convert.ToInt32(Convert.ToDouble(…))`,
    /// which rounds half to even, for the series index and the rating alike.
    #[rstest::rstest]
    #[case("2.5", Some(2))]
    #[case("0.5", Some(0))]
    #[case("1.5", Some(2))]
    #[case("3.49", Some(3))]
    #[case("1.0", Some(1))]
    #[case("1,000", Some(1000))]
    #[case("\u{a0}1", None)]
    #[case("x", None)]
    fn calibre_numbers_round_half_to_even(#[case] content: &str, #[case] expected: Option<i32>) {
        let book = parse_opf(&format!(
            r#"<package><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">T</dc:title>
                <meta name="calibre:series_index" content="{content}"/>
                <meta name="calibre:rating" content="{content}"/></package>"#
        ))
        .expect("metadata");
        assert_eq!(book.index_number, expected);
        assert_eq!(book.community_rating, expected.map(f64::from));
    }

    /// The Calibre `<meta>` values are each read with `SelectSingleNode` too:
    /// a later meta of the same name never replaces, or clears, the first.
    #[test]
    fn only_the_first_calibre_meta_of_a_name_counts() {
        let book = parse_opf(
            r#"<package><dc:title xmlns:dc="http://purl.org/dc/elements/1.1/">T</dc:title>
                <meta name="calibre:series" content="First Saga"/>
                <meta name="calibre:series" content="Second Saga"/>
                <meta name="calibre:series_index" content="1"/>
                <meta name="calibre:series_index" content="2"/>
                <meta name="calibre:rating" content="8"/>
                <meta name="calibre:rating" content="x"/>
                <meta name="calibre:title_sort" content="First, The"/>
                <meta name="calibre:title_sort" content="Second, The"/></package>"#,
        )
        .expect("metadata");
        assert_eq!(book.series_name.as_deref(), Some("First Saga"));
        assert_eq!(book.index_number, Some(1));
        assert_eq!(book.community_rating, Some(8.0));
        assert_eq!(book.sort_name.as_deref(), Some("First, The"));
    }

    #[test]
    fn a_bare_year_date_still_yields_a_production_year() {
        let book = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                <dc:title>T</dc:title><dc:date>1965</dc:date></package>"#,
        )
        .expect("metadata");
        assert_eq!(book.production_year, Some(1965));
    }

    #[test]
    fn a_year_only_comic_info_has_no_premiere_date() {
        // C# builds the date from three parts initialised to 0 and lets the
        // DateTime constructor throw, so a Year on its own yields no date —
        // NOT January 1st.
        let book = parse_comic_info(r"<ComicInfo><Title>T</Title><Year>1988</Year></ComicInfo>")
            .expect("metadata");
        assert_eq!(book.production_year, Some(1988));
        assert_eq!(book.premiere_date, None);

        // All three parts present still yields a date.
        let full = parse_comic_info(
            r"<ComicInfo><Year>1988</Year><Month>3</Month><Day>29</Day></ComicInfo>",
        )
        .expect("metadata");
        assert_eq!(
            full.premiere_date.map(|d| d.format("%Y-%m-%d").to_string()),
            Some("1988-03-29".to_owned())
        );
    }

    #[test]
    fn comic_book_info_credits_map_to_real_person_kinds() {
        let book = parse_comic_book_info(
            r#"{"ComicBookInfo/1.0":{"title":"T","credits":[
                {"person":"A","role":"Penciller"},
                {"person":"B","role":"Colorer"},
                {"person":"C","role":"Chief Vibes Officer"}]}}"#,
        )
        .expect("metadata");
        let kinds: Vec<&str> = book.people.iter().map(|(_, k)| k.as_str()).collect();
        // A real PersonKind survives, "Colorer" is normalized, and anything
        // Enum.TryParse would reject becomes Unknown rather than a raw string.
        assert_eq!(kinds, ["Penciller", "Colorist", "Unknown"]);
    }

    /// `ComicBookInfoProvider` parses the role with the case-sensitive
    /// `Enum.TryParse(person.Role, out PersonKind)`, and only the `Colorer`
    /// special case ignores case (`StringComparison.OrdinalIgnoreCase`).
    #[test]
    fn comic_book_info_roles_parse_case_sensitively() {
        let book = parse_comic_book_info(
            r#"{"ComicBookInfo/1.0":{"title":"T","credits":[
                {"person":"A","role":"penciller"},
                {"person":"B","role":"colorer"},
                {"person":"C","role":"CoverArtist"}]}}"#,
        )
        .expect("metadata");
        let kinds: Vec<&str> = book.people.iter().map(|(_, k)| k.as_str()).collect();
        assert_eq!(kinds, ["Unknown", "Colorist", "CoverArtist"]);
    }

    #[test]
    fn opf_roles_map_marc_relators_and_default_to_author() {
        assert_eq!(opf_role(Some("edt")), "Editor");
        assert_eq!(opf_role(Some("ill")), "Illustrator");
        assert_eq!(opf_role(Some("trl")), "Translator");
        assert_eq!(opf_role(Some("oth")), "Unknown");
        // `aut` and every unknown relator fall through to Author, as C# does.
        assert_eq!(opf_role(Some("aut")), "Author");
        assert_eq!(opf_role(Some("zzz")), "Author");
        assert_eq!(opf_role(None), "Author");
    }

    #[test]
    fn opf_creators_are_split_flipped_and_initial_spaced() {
        let book = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                 <metadata>
                   <dc:title>T</dc:title>
                   <dc:creator>Herbert, Frank; Tolkien, J.R.R.</dc:creator>
                 </metadata></package>"#,
        )
        .expect("metadata");
        let names: Vec<&str> = book.people.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Frank Herbert", "J. R. R. Tolkien"]);
    }

    #[test]
    fn a_calibre_float_series_index_is_rounded() {
        // Calibre writes `1.0`, which an integer parse would reject outright.
        let book = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                 <metadata><dc:title>T</dc:title>
                 <meta name="calibre:series_index" content="1.0"/></metadata></package>"#,
        )
        .expect("metadata");
        assert_eq!(book.index_number, Some(1));
    }

    #[test]
    fn a_combined_subject_element_is_split_on_every_upstream_separator() {
        let book = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                 <metadata><dc:title>T</dc:title>
                 <dc:subject>Fantasy / Adventure &amp; Myth; Epic - Classic</dc:subject>
                 </metadata></package>"#,
        )
        .expect("metadata");
        assert_eq!(
            book.genres,
            ["Fantasy", "Adventure", "Myth", "Epic", "Classic"]
        );
    }

    #[test]
    fn an_unrecognized_identifier_scheme_is_not_recorded() {
        assert_eq!(opf_identifier_key("uuid"), None);
        assert_eq!(opf_identifier_key("isbn"), Some("ISBN"));
        assert_eq!(opf_identifier_key(" AMAZON "), Some("Amazon"));
    }

    /// Writes a zip archive of `(name, bytes)` entries, optionally with an
    /// archive comment, and returns its path.
    fn write_archive(
        dir: &tempfile::TempDir,
        name: &str,
        entries: &[(&str, &[u8])],
        comment: Option<&str>,
    ) -> String {
        use std::io::Write as _;
        let path = dir.path().join(name);
        let file = std::fs::File::create(&path).expect("create archive");
        let mut writer = zip::ZipWriter::new(file);
        if let Some(comment) = comment {
            writer.set_comment(comment).expect("set comment");
        }
        for (entry, bytes) in entries {
            writer
                .start_file(*entry, zip::write::SimpleFileOptions::default())
                .expect("start entry");
            writer.write_all(bytes).expect("write entry");
        }
        writer.finish().expect("finish archive");
        path.to_string_lossy().into_owned()
    }

    #[rstest::rstest]
    #[case::sidecar(Some(vec!["Open Packaging Format", "EPUB Metadata"]), "Sidecar")]
    #[case::embedded(Some(vec!["EPUB Metadata", "Open Packaging Format"]), "Embedded")]
    #[case::comic(Some(vec!["Comic Provider", "EPUB Metadata"]), "Comic")]
    #[case::exact_names(Some(vec!["open packaging format", "EPUB Metadata"]), "Embedded")]
    #[case::empty_overrides_server(Some(vec![]), "Comic")]
    #[case::absent_inherits_server(None, "Sidecar")]
    fn configured_readers_choose_one_metadata_source(
        #[case] order: Option<Vec<&str>>,
        #[case] expected: &str,
    ) {
        use ferrofin_model::configuration::{LibraryOptions, MetadataOptions};
        let dir = tempfile::tempdir().unwrap();
        let path = write_archive(&dir, "book.epub", &[
            ("META-INF/container.xml", br#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"#),
            ("content.opf", br#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Embedded</dc:title></metadata></package>"#),
        ], None);
        std::fs::write(dir.path().join("metadata.opf"), r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Sidecar</dc:title><dc:description>Sidecar only</dc:description></metadata></package>"#).unwrap();
        std::fs::write(
            dir.path().join("ComicInfo.xml"),
            "<ComicInfo><Title>Comic</Title></ComicInfo>",
        )
        .unwrap();
        let library = LibraryOptions {
            local_metadata_reader_order: order
                .map(|names| names.into_iter().map(str::to_owned).collect()),
            ..Default::default()
        };
        let global = MetadataOptions {
            local_metadata_reader_order: vec!["Open Packaging Format".to_owned()],
            ..Default::default()
        };
        let readers = book_metadata_readers(Some(&library), Some(&global));
        let found = read_book_metadata_with_readers(&path, &readers).unwrap();
        assert_eq!(found.name.as_deref(), Some(expected));
        assert_eq!(
            found.overview.as_deref(),
            (expected == "Sidecar").then_some("Sidecar only"),
            "later local providers must not fill fields"
        );
    }

    #[test]
    fn an_empty_preferred_reader_falls_through_and_disabled_readers_do_not_run() {
        use ferrofin_model::configuration::LibraryOptions;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.pdf");
        std::fs::write(&path, "fixture").unwrap();
        std::fs::write(
            dir.path().join("ComicInfo.xml"),
            "<ComicInfo><Title>Comic</Title></ComicInfo>",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("metadata.opf"),
            "<package><metadata><title>Sidecar</title></metadata></package>",
        )
        .unwrap();
        let mut library = LibraryOptions {
            local_metadata_reader_order: Some(vec![
                "EPUB Metadata".to_owned(),
                "Comic Provider".to_owned(),
            ]),
            ..Default::default()
        };
        let read = |library: &LibraryOptions| {
            read_book_metadata_with_readers(
                path.to_str().unwrap(),
                &book_metadata_readers(Some(library), None),
            )
            .and_then(|book| book.name)
        };
        assert_eq!(read(&library).as_deref(), Some("Comic"));
        library.disabled_local_metadata_readers = vec!["comic provider".to_owned()];
        assert_eq!(read(&library).as_deref(), Some("Sidecar"));
        library
            .disabled_local_metadata_readers
            .push("Open Packaging Format".to_owned());
        assert_eq!(read(&library), None);
    }

    #[test]
    fn the_archive_comment_outranks_a_bundled_comic_info() {
        // `ComicProvider` returns the first source with metadata over the DI
        // order ComicBookInfo → external sidecar → in-archive. A bundled
        // ComicInfo.xml must not beat the comment.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "issue.cbz",
            &[(
                "ComicInfo.xml",
                br"<ComicInfo><Title>From the archive</Title></ComicInfo>",
            )],
            Some(r#"{"appID":"t","ComicBookInfo/1.0":{"title":"From the comment"}}"#),
        );
        let book = read_book_metadata(&path).expect("metadata");
        assert_eq!(book.name.as_deref(), Some("From the comment"));

        // …and a sidecar outranks the bundled file, but not the comment.
        let plain = write_archive(
            &dir,
            "other.cbz",
            &[(
                "ComicInfo.xml",
                br"<ComicInfo><Title>From the archive</Title></ComicInfo>",
            )],
            None,
        );
        std::fs::write(
            dir.path().join("ComicInfo.xml"),
            r"<ComicInfo><Title>From the sidecar</Title></ComicInfo>",
        )
        .expect("write sidecar");
        let book = read_book_metadata(&plain).expect("metadata");
        assert_eq!(book.name.as_deref(), Some("From the sidecar"));
    }

    #[test]
    fn the_main_title_and_its_sort_form_win_over_a_subtitle() {
        // C# `FindMainTitle` prefers the `<dc:title>` a `title-type` of `main`
        // refines; `FindSortTitle` takes the matching `file-as`. Without the
        // refinement pass an EPUB 3 gets named after whichever title came
        // first, which is often the subtitle.
        let parsed = parse_opf(
            r##"<package xmlns:dc="http://purl.org/dc/elements/1.1/"
                        xmlns:opf="http://www.idpf.org/2007/opf">
                 <metadata>
                   <dc:title id="sub">A Tale of Two Halves</dc:title>
                   <dc:title id="main">The Hobbit</dc:title>
                   <meta refines="#sub" property="title-type">subtitle</meta>
                   <meta refines="#main" property="title-type">main</meta>
                   <meta refines="#main" property="file-as">Hobbit, The</meta>
                 </metadata>
               </package>"##,
        )
        .expect("parse");
        assert_eq!(parsed.name.as_deref(), Some("The Hobbit"));
        assert_eq!(parsed.sort_name.as_deref(), Some("Hobbit, The"));
    }

    #[test]
    fn an_opf_2_falls_back_to_the_first_title_and_calibre_sort() {
        let parsed = parse_opf(
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"
                        xmlns:opf="http://www.idpf.org/2007/opf">
                 <metadata>
                   <dc:title>The Silmarillion</dc:title>
                   <meta name="calibre:title_sort" content="Silmarillion, The"/>
                 </metadata>
               </package>"#,
        )
        .expect("parse");
        assert_eq!(parsed.name.as_deref(), Some("The Silmarillion"));
        assert_eq!(parsed.sort_name.as_deref(), Some("Silmarillion, The"));
    }

    #[test]
    fn a_calibre_metadata_opf_is_found_beside_the_book() {
        // C# `GetXmlFile` probes `<stem>.opf`, then `content.opf`, then
        // Calibre's `metadata.opf`. Without the last one an entire Calibre
        // library reads nothing.
        let dir = tempfile::tempdir().expect("tempdir");
        let book = dir.path().join("book.azw3");
        std::fs::write(&book, b"").expect("write book");
        std::fs::write(
            dir.path().join("metadata.opf"),
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata>
                 <dc:title>Calibre Title</dc:title></metadata></package>"#,
        )
        .expect("write opf");
        let parsed = read_book_metadata(&book.to_string_lossy()).expect("metadata");
        assert_eq!(parsed.name.as_deref(), Some("Calibre Title"));
    }

    #[test]
    fn an_explicitly_named_cover_beats_the_first_page() {
        // C# probes `cover.<ext>` over its own extension order before falling
        // back to the first image in name order.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "named.cbz",
            &[
                ("001.jpg", b"page-one"),
                ("cover.png", b"the-cover"),
                ("002.jpg", b"page-two"),
            ],
            None,
        );
        let (name, bytes) = read_book_cover(&path).expect("cover");
        assert_eq!(name, "cover.png");
        assert_eq!(bytes, b"the-cover");

        // With no explicit cover, the first image in name order wins.
        let path = write_archive(
            &dir,
            "unnamed.cbz",
            &[("002.jpg", b"page-two"), ("001.jpg", b"page-one")],
            None,
        );
        let (name, _) = read_book_cover(&path).expect("cover");
        assert_eq!(name, "001.jpg");
    }

    #[test]
    fn an_entry_that_inflates_past_the_cap_is_refused() {
        // The cap must bind on the BYTES READ, not on `ZipFile::size()` — that
        // header field is attacker-controlled, so a zip bomb declaring a tiny
        // size would sail past a header-only check and inflate unbounded.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(&dir, "bomb.cbz", &[("page.jpg", &[b'A'; 4096])], None);
        let read = |cap: u64| {
            let file = std::fs::File::open(&path).expect("open");
            let mut archive =
                zip::ZipArchive::new(std::io::BufReader::new(file)).expect("read archive");
            let mut entry = archive.by_name("page.jpg").expect("entry");
            super::read_capped_to(&mut entry, cap).map(|b| b.len())
        };
        // An honest header well over the cap: refused before any read.
        assert_eq!(read(16), None);
        assert_eq!(read(8192), Some(4096));
        assert_eq!(read(4096), Some(4096), "content exactly at the cap is fine");

        // The case that actually exercises the READ-side cap: a header that
        // lies. `size()` claims 8 bytes so the early-out lets it through, but
        // the entry inflates to 4096. Patch both the local-file-header and the
        // central-directory uncompressed-size fields, which is exactly what a
        // zip bomb does.
        let mut raw = std::fs::read(&path).expect("read archive bytes");
        let lie = 8u32.to_le_bytes();
        // Local file header: PK\x03\x04, uncompressed size at +22.
        let local = raw
            .windows(4)
            .position(|w| w == b"PK\x03\x04")
            .expect("local header");
        raw[local + 22..local + 26].copy_from_slice(&lie);
        // Central directory: PK\x01\x02, uncompressed size at +24.
        let central = raw
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central header");
        raw[central + 24..central + 28].copy_from_slice(&lie);
        let bomb = dir.path().join("lying.cbz");
        std::fs::write(&bomb, &raw).expect("write patched archive");

        let file = std::fs::File::open(&bomb).expect("open");
        let mut archive =
            zip::ZipArchive::new(std::io::BufReader::new(file)).expect("read archive");
        let mut entry = archive.by_name("page.jpg").expect("entry");
        assert_eq!(entry.size(), 8, "the header must be the one that lies");
        assert_eq!(
            super::read_capped_to(&mut entry, 64),
            None,
            "a lying header must not let 4096 bytes past a 64-byte cap"
        );
    }

    #[test]
    fn a_cbz_is_read_from_its_internal_comic_info() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "batman.cbz",
            &[
                (
                    "ComicInfo.xml",
                    b"<ComicInfo><Title>The Killing Joke</Title><Number>1</Number></ComicInfo>",
                ),
                ("002.jpg", b"second page"),
                ("001.jpg", b"first page"),
            ],
            None,
        );
        let book = read_book_metadata(&path).expect("metadata");
        assert_eq!(book.name.as_deref(), Some("The Killing Joke"));
        assert_eq!(book.index_number, Some(1));

        // The cover is the first page in name order, not archive order.
        let (name, bytes) = read_book_cover(&path).expect("cover");
        assert_eq!(name, "001.jpg");
        assert_eq!(bytes, b"first page");
    }

    #[test]
    fn a_cbz_falls_back_to_a_sidecar_then_to_the_archive_comment() {
        let dir = tempfile::tempdir().expect("tempdir");
        // No internal ComicInfo, but a sidecar next to it.
        let path = write_archive(&dir, "a.cbz", &[("001.jpg", b"page")], None);
        std::fs::write(
            dir.path().join("ComicInfo.xml"),
            "<ComicInfo><Title>From the sidecar</Title></ComicInfo>",
        )
        .expect("write sidecar");
        assert_eq!(
            read_book_metadata(&path).and_then(|b| b.name).as_deref(),
            Some("From the sidecar")
        );

        // A different directory, with only the archive comment.
        let other = tempfile::tempdir().expect("tempdir");
        let commented = write_archive(
            &other,
            "b.cbz",
            &[("001.jpg", b"page")],
            Some(r#"{"ComicBookInfo/1.0":{"title":"From the comment"}}"#),
        );
        assert_eq!(
            read_book_metadata(&commented)
                .and_then(|b| b.name)
                .as_deref(),
            Some("From the comment")
        );
    }

    #[test]
    fn a_comic_with_no_metadata_anywhere_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(&dir, "bare.cbz", &[("001.jpg", b"page")], None);
        assert!(read_book_metadata(&path).is_none());
    }

    /// What `read` logs at DEBUG and above, one line per event, as the text
    /// sink writes it (`DEBUG ferrofin_providers::books: <message> <fields>`).
    fn logs_of<T>(read: impl FnOnce() -> T) -> (T, String) {
        use crate::log_capture::{LogBuffer, init_log_capture};
        init_log_capture();
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.clone())
            .finish();
        let value = tracing::subscriber::with_default(subscriber, read);
        let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        (value, text)
    }

    /// The captured lines logged above DEBUG.
    fn above_debug(logs: &str) -> Vec<&str> {
        logs.lines()
            .filter(|line| !line.trim_start().starts_with("DEBUG"))
            .collect()
    }

    /// How many captured lines carry `message` at `level`.
    fn count(logs: &str, level: &str, message: &str) -> usize {
        logs.lines()
            .filter(|line| line.trim_start().starts_with(level) && line.contains(message))
            .count()
    }

    // Transliterated from Jellyfin v12.4 `ComicBookInfoProviderTests`, whose
    // archive bundles an empty `<ComicInfo />` (no metadata either), so the
    // result is the comment reader's alone, with its Debug line logged once
    // and nothing above Debug (`VerifyLogged`, `VerifyNothingLoggedAbove`).
    #[rstest::rstest]
    // `ReadMetadata_EmptyArchiveComment_SkipsWithoutDeserializing`; the first
    // is an archive written without ever touching its comment.
    #[case::no_comment(None, "no ComicBookInfo in the archive comment")]
    #[case::empty(Some(""), "no ComicBookInfo in the archive comment")]
    #[case::whitespace(Some("   "), "no ComicBookInfo in the archive comment")]
    // `ReadMetadata_ArchiveCommentIsNotComicBookInfo_SkipsWithoutError`.
    #[case::not_comic_book_info(
        Some("Created by some packer"),
        "the archive comment is not ComicBookInfo metadata"
    )]
    // Upstream's Error branch (a JSON `null` deserializes to `null`): no
    // failure either, so it stays at Debug with the other comments.
    #[case::json_null(Some("null"), "the archive comment is not ComicBookInfo metadata")]
    // Upstream says nothing for a JSON document without the block.
    #[case::no_block(
        Some(r#"{"appID":"x"}"#),
        "the archive comment's ComicBookInfo holds no metadata"
    )]
    fn an_archive_comment_without_comic_book_info_has_no_metadata(
        #[case] comment: Option<&str>,
        #[case] logged: &str,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "comic.cbz",
            &[("ComicInfo.xml", b"<ComicInfo />")],
            comment,
        );
        let (book, logs) = logs_of(|| read_book_metadata(&path));
        assert!(book.is_none());
        assert_eq!(count(&logs, "DEBUG", logged), 1, "{logs}");
        assert!(above_debug(&logs).is_empty(), "{logs}");
    }

    // `ReadMetadata_ValidComicBookInfoComment_ReturnsMetadata`.
    #[test]
    fn a_valid_comic_book_info_comment_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "comic.cbz",
            &[("ComicInfo.xml", b"<ComicInfo />")],
            Some(
                r#"{"appID":"test","ComicBookInfo/1.0":{"series":"Jungle Juice","title":"Episode 36","issue":175}}"#,
            ),
        );
        let (book, logs) = logs_of(|| read_book_metadata(&path));
        let book = book.expect("metadata");
        assert_eq!(book.name.as_deref(), Some("Episode 36"));
        assert_eq!(book.series_name.as_deref(), Some("Jungle Juice"));
        assert_eq!(book.index_number, Some(175));
        assert!(above_debug(&logs).is_empty(), "{logs}");
    }

    /// A tar, 7z or RAR named `.cbz` is a working comic (its cover is read by
    /// its content) with no embedded metadata: a Debug line, not a warning.
    #[test]
    fn a_cbz_that_holds_another_archive_format_is_a_debug_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pages: &[(&str, &[u8])] = &[("001.jpg", b"page")];
        for path in [
            write_tar(&dir, "t.cbz", pages),
            write_7z(&dir, "s.cbz", pages),
        ] {
            let (book, logs) = logs_of(|| read_book_metadata(&path));
            assert!(book.is_none());
            let line = "the comic archive is not a ZIP";
            assert_eq!(count(&logs, "DEBUG", line), 1, "{logs}");
            assert!(above_debug(&logs).is_empty(), "{logs}");
            assert!(read_book_cover(&path).is_some(), "{path}");
        }
        // A RAR is told by its signature alone (its cover needs a tool).
        let rar = dir.path().join("r.cbz");
        std::fs::write(&rar, b"Rar!\x1A\x07\x01\x00 not read").expect("write");
        let (_, logs) = logs_of(|| read_book_metadata(&rar.to_string_lossy()));
        assert_eq!(
            count(&logs, "DEBUG", "the comic archive is not a ZIP"),
            1,
            "{logs}"
        );
        assert!(above_debug(&logs).is_empty(), "{logs}");
        // A ZIP signature that does not open is a damaged ZIP: a warning.
        let truncated = dir.path().join("z.cbz");
        std::fs::write(&truncated, b"PK\x03\x04 and nothing after").expect("write");
        let (_, logs) = logs_of(|| read_book_metadata(&truncated.to_string_lossy()));
        let damaged = "the comic archive could not be read";
        assert_eq!(count(&logs, "WARN", damaged), 1, "{logs}");
    }

    /// A comment that is not UTF-8 is not ComicBookInfo: a Debug line too.
    #[test]
    fn a_comment_that_is_not_utf8_is_a_debug_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("latin1.cbz");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).expect("create"));
        writer
            .set_raw_comment(b"caf\xe9".to_vec().into_boxed_slice())
            .expect("set comment");
        writer.finish().expect("finish archive");
        let (book, logs) = logs_of(|| read_book_metadata(&path.to_string_lossy()));
        assert!(book.is_none());
        let line = "the archive comment is not ComicBookInfo metadata";
        assert_eq!(count(&logs, "DEBUG", line), 1, "{logs}");
        assert!(above_debug(&logs).is_empty(), "{logs}");
    }

    /// A `.cbz` that does not open as a ZIP is one warning naming the file
    /// (upstream: an Error from each of the two archive readers), and the
    /// external sidecar is still read.
    #[test]
    fn a_damaged_cbz_is_one_warning_and_its_sidecar_still_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("broken.cbz");
        std::fs::write(&path, b"not a zip archive").expect("write");
        let path = path.to_string_lossy().into_owned();
        let (book, logs) = logs_of(|| read_book_metadata(&path));
        assert!(book.is_none());
        let warned = above_debug(&logs);
        assert_eq!(warned.len(), 1, "{logs}");
        assert!(
            warned[0].contains("WARN")
                && warned[0].contains("the comic archive could not be read")
                && warned[0].contains(&path),
            "{logs}"
        );

        std::fs::write(
            dir.path().join("broken.xml"),
            "<ComicInfo><Title>Beside it</Title></ComicInfo>",
        )
        .expect("write sidecar");
        assert_eq!(
            read_book_metadata(&path).and_then(|b| b.name).as_deref(),
            Some("Beside it")
        );
    }

    /// Each reader's "nothing here" is a Debug line, once per reader.
    #[test]
    fn each_book_reader_says_nothing_here_at_debug() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bare = write_archive(&dir, "bare.cbz", &[("001.jpg", b"page")], None);
        let (_, logs) = logs_of(|| read_book_metadata(&bare));
        let external = "no external ComicInfo metadata";
        assert_eq!(count(&logs, "DEBUG", external), 1, "{logs}");
        let internal = "no ComicInfo.xml in the comic archive";
        assert_eq!(count(&logs, "DEBUG", internal), 1, "{logs}");
        assert!(above_debug(&logs).is_empty(), "{logs}");

        let pdf = dir.path().join("novel.pdf");
        std::fs::write(&pdf, b"%PDF-1.7").expect("write");
        let (_, logs) = logs_of(|| read_book_metadata(&pdf.to_string_lossy()));
        assert_eq!(count(&logs, "DEBUG", "not a .cbz"), 1, "{logs}");
        assert!(above_debug(&logs).is_empty(), "{logs}");
    }

    /// Only a file that is there but does not load reaches WARN: the external
    /// sidecar (`ExternalComicInfoProvider`'s Warning), the bundled
    /// `ComicInfo.xml` (`InternalComicInfoProvider`'s Error), and an OPF
    /// sidecar (`MetadataService`'s Error for `OpfProvider`).
    #[test]
    fn a_book_reader_warns_only_for_a_file_that_does_not_load() {
        // An unknown entity fails the load, as `XDocument.Load` throws on it.
        let malformed = "<ComicInfo><Title>&missing;</Title></ComicInfo>";
        let dir = tempfile::tempdir().expect("tempdir");
        let bundled = write_archive(
            &dir,
            "bundled.cbz",
            &[("ComicInfo.xml", malformed.as_bytes())],
            None,
        );
        std::fs::write(dir.path().join("bundled.xml"), malformed).expect("write sidecar");
        std::fs::write(
            dir.path().join("bundled.opf"),
            "<package>&missing;</package>",
        )
        .expect("write opf");
        let (book, logs) = logs_of(|| read_book_metadata(&bundled));
        assert!(book.is_none());
        let sidecars = "the metadata file could not be loaded";
        assert_eq!(
            count(&logs, "WARN", sidecars),
            2,
            "ComicInfo and OPF: {logs}"
        );
        let inside = "the comic archive's ComicInfo.xml could not be loaded";
        assert_eq!(count(&logs, "WARN", inside), 1, "{logs}");
        assert_eq!(above_debug(&logs).len(), 3, "{logs}");

        // An empty file is "Root element is missing" upstream.
        let other = tempfile::tempdir().expect("tempdir");
        let empty = write_archive(&other, "empty.cbz", &[("ComicInfo.xml", b"")], None);
        std::fs::write(other.path().join("empty.xml"), "").expect("write sidecar");
        let (_, logs) = logs_of(|| read_book_metadata(&empty));
        assert_eq!(count(&logs, "WARN", "the document is empty"), 2, "{logs}");
        assert_eq!(above_debug(&logs).len(), 2, "{logs}");
    }

    /// A bundled `ComicInfo.xml` whose bytes fail their checksum is one
    /// warning naming the book, with the reason.
    #[test]
    fn a_bundled_comic_info_that_does_not_decompress_is_one_warning() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("crc.cbz");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).expect("create"));
        let stored = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        writer
            .start_file("ComicInfo.xml", stored)
            .expect("start entry");
        writer
            .write_all(b"<ComicInfo><Title>Original</Title></ComicInfo>")
            .expect("write entry");
        writer.finish().expect("finish archive");
        let mut bytes = std::fs::read(&path).expect("read archive");
        let at = bytes
            .windows(8)
            .position(|w| w == b"Original")
            .expect("stored text");
        bytes[at] = b'X';
        std::fs::write(&path, bytes).expect("rewrite archive");
        let path = path.to_string_lossy().into_owned();

        let (book, logs) = logs_of(|| read_book_metadata(&path));
        assert!(book.is_none());
        let warned = above_debug(&logs);
        assert_eq!(warned.len(), 1, "{logs}");
        assert!(
            warned[0].contains("the comic archive's ComicInfo.xml could not be loaded")
                && warned[0].contains("over the size cap or does not decompress")
                && warned[0].contains(&path),
            "{logs}"
        );
    }

    /// A sidecar file that exists but cannot be read is a warning, and the
    /// next candidate is read; a directory with a sidecar's name is no
    /// sidecar (`FileInfo.Exists` is false for it) and is passed over quietly.
    #[test]
    fn an_unreadable_sidecar_warns_and_the_next_one_is_read() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let book = dir.path().join("comic.pdf");
        std::fs::write(&book, b"%PDF-1.7").expect("write");
        let book = book.to_string_lossy().into_owned();
        std::fs::write(
            dir.path().join("ComicInfo.xml"),
            "<ComicInfo><Title>Shared</Title></ComicInfo>",
        )
        .expect("write sidecar");
        std::fs::create_dir(dir.path().join("comic.xml")).expect("mkdir");
        let (read, logs) = logs_of(|| read_book_metadata(&book));
        assert_eq!(read.and_then(|b| b.name).as_deref(), Some("Shared"));
        assert!(above_debug(&logs).is_empty(), "{logs}");

        std::fs::remove_dir(dir.path().join("comic.xml")).expect("rmdir");
        let locked = dir.path().join("comic.xml");
        std::fs::write(&locked, "<ComicInfo><Title>Own</Title></ComicInfo>").expect("write");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::read(&locked).is_ok() {
            eprintln!("skipped the unreadable-sidecar half: this user reads a mode-000 file");
            return;
        }
        let (read, logs) = logs_of(|| read_book_metadata(&book));
        assert_eq!(read.and_then(|b| b.name).as_deref(), Some("Shared"));
        let warned = above_debug(&logs);
        assert_eq!(warned.len(), 1, "{logs}");
        assert!(
            warned[0].contains("the metadata file could not be read")
                && warned[0].contains("comic.xml"),
            "{logs}"
        );
    }

    /// `EpubProvider` throws for a damaged archive or OPF and `MetadataService`
    /// logs it; a missing container is no failure.
    #[rstest::rstest]
    #[case::damaged_archive(None, Some("the EPUB's archive could not be loaded"))]
    #[case::no_container(Some(&[("mimetype", b"application/epub+zip" as &[u8])][..]), None)]
    #[case::malformed_container(
        Some(&[("META-INF/container.xml", b"<container>&missing;</container>" as &[u8])][..]),
        Some("the EPUB's container could not be loaded")
    )]
    #[case::malformed_opf(
        Some(&[
            ("META-INF/container.xml", br#"<container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"# as &[u8]),
            ("content.opf", b"<package>&missing;</package>" as &[u8]),
        ][..]),
        Some("the EPUB's OPF could not be loaded")
    )]
    fn an_epub_warns_only_when_it_does_not_load(
        #[case] entries: Option<&[(&str, &[u8])]>,
        #[case] warned: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = if let Some(entries) = entries {
            write_archive(&dir, "book.epub", entries, None)
        } else {
            let path = dir.path().join("book.epub");
            std::fs::write(&path, b"not a zip archive").expect("write");
            path.to_string_lossy().into_owned()
        };
        let (book, logs) = logs_of(|| read_book_metadata(&path));
        assert!(book.is_none());
        match warned {
            Some(message) => {
                assert_eq!(count(&logs, "WARN", message), 1, "{logs}");
                assert_eq!(above_debug(&logs).len(), 1, "{logs}");
            }
            None => assert!(above_debug(&logs).is_empty(), "{logs}"),
        }
    }

    /// `ReadInt32AttributeInto` logs a non-empty value it cannot convert; an
    /// empty one is skipped without a line. The line is Debug here and says
    /// which book's OPF it came from.
    #[test]
    fn an_unconvertible_calibre_number_is_a_debug_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let book = dir.path().join("novel.pdf");
        std::fs::write(&book, b"%PDF-1.7").expect("write");
        let opf = dir.path().join("novel.opf");
        let package = r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata>
                 <dc:title>Novel</dc:title>
                 <meta name="calibre:series_index" content="first"/>
                 <meta name="calibre:rating" content=""/>
               </metadata></package>"#;
        std::fs::write(&opf, package).expect("write opf");
        let (parsed, logs) = logs_of(|| read_book_metadata(&book.to_string_lossy()));
        let parsed = parsed.expect("metadata");
        assert_eq!(parsed.index_number, None);
        let converted: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("does not convert to Int32"))
            .collect();
        assert_eq!(converted.len(), 1, "{logs}");
        assert!(converted[0].trim_start().starts_with("DEBUG"), "{logs}");
        assert!(converted[0].contains("calibre:series_index"), "{logs}");
        assert!(converted[0].contains(&*opf.to_string_lossy()), "{logs}");
        assert!(above_debug(&logs).is_empty(), "{logs}");

        // Read from inside an EPUB, the line names the EPUB.
        let other = tempfile::tempdir().expect("tempdir");
        let epub = write_archive(
            &other,
            "novel.epub",
            &[
                (
                    "META-INF/container.xml",
                    br#"<container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"# as &[u8],
                ),
                ("content.opf", package.as_bytes()),
            ],
            None,
        );
        let (_, logs) = logs_of(|| read_book_metadata(&epub));
        let converted: Vec<_> = logs
            .lines()
            .filter(|line| line.contains("does not convert to Int32"))
            .collect();
        assert_eq!(converted.len(), 1, "{logs}");
        assert!(converted[0].contains(&epub), "{logs}");
    }

    #[test]
    fn an_epub_is_read_through_its_container_and_opf() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "dune.epub",
            &[
                (
                    "META-INF/container.xml",
                    br#"<container><rootfiles>
                          <rootfile full-path="OEBPS/content.opf"/>
                        </rootfiles></container>"#,
                ),
                (
                    "OEBPS/content.opf",
                    br#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                          <metadata>
                            <dc:title>Dune</dc:title>
                            <meta name="cover" content="cover-image"/>
                          </metadata>
                          <manifest>
                            <item id="cover-page" href="cover.xhtml"
                                  media-type="application/xhtml+xml"/>
                            <item id="cover-image" href="cover.jpg"
                                  media-type="image/jpeg"/>
                          </manifest>
                        </package>"#,
                ),
                ("OEBPS/cover.jpg", b"cover bytes"),
            ],
            None,
        );
        assert_eq!(
            read_book_metadata(&path).and_then(|b| b.name).as_deref(),
            Some("Dune")
        );
        let (name, bytes) = read_book_cover(&path).expect("cover");
        assert_eq!(name, "cover.jpg");
        assert_eq!(bytes, b"cover bytes");
    }

    /// `ReadCoverPath`: a `<meta name="cover">` holding a file name finds the
    /// manifest image at `Images/<name>` before looking the value up as an id.
    #[test]
    fn an_epub_cover_meta_can_name_the_file_under_images() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "book.epub",
            &[
                (
                    "META-INF/container.xml",
                    br#"<container><rootfiles>
                          <rootfile full-path="OEBPS/content.opf"/>
                        </rootfiles></container>"#,
                ),
                (
                    "OEBPS/content.opf",
                    br#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                          <metadata>
                            <dc:title>T</dc:title>
                            <meta name="cover" content="front.jpg"/>
                          </metadata>
                          <manifest>
                            <item id="img1" href="Images/front.jpg" media-type="image/jpeg"/>
                          </manifest>
                        </package>"#,
                ),
                ("OEBPS/Images/front.jpg", b"front bytes"),
            ],
            None,
        );
        let (name, bytes) = read_book_cover(&path).expect("cover");
        assert_eq!(name, "Images/front.jpg");
        assert_eq!(bytes, b"front bytes");
    }

    #[test]
    fn a_rar_comic_yields_no_metadata() {
        // `InternalComicInfoProvider` reads ZIP only, so a real RAR `.cbr`
        // has no embedded metadata.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.cbr");
        std::fs::write(&path, b"Rar!\x1a\x07\x00").expect("write");
        let path = path.to_string_lossy().into_owned();
        assert!(read_book_metadata(&path).is_none());
    }

    /// Writes a tar archive of `(name, bytes)` entries and returns its path.
    fn write_tar(dir: &tempfile::TempDir, name: &str, entries: &[(&str, &[u8])]) -> String {
        let path = dir.path().join(name);
        let mut builder = tar::Builder::new(std::fs::File::create(&path).expect("create tar"));
        for (entry, bytes) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, entry, *bytes)
                .expect("append entry");
        }
        builder.finish().expect("finish tar");
        path.to_string_lossy().into_owned()
    }

    /// Writes a 7z archive of `(name, bytes)` entries and returns its path.
    fn write_7z(dir: &tempfile::TempDir, name: &str, entries: &[(&str, &[u8])]) -> String {
        let path = dir.path().join(name);
        let mut writer =
            sevenz_rust2::ArchiveWriter::new(std::fs::File::create(&path).expect("create 7z"))
                .expect("7z writer");
        for (entry, bytes) in entries {
            writer
                .push_archive_entry(sevenz_rust2::ArchiveEntry::new_file(entry), Some(*bytes))
                .expect("push entry");
        }
        writer.finish().expect("finish 7z");
        path.to_string_lossy().into_owned()
    }

    /// `ComicImageProvider` opens every comic extension with
    /// `ArchiveFactory.OpenAsyncArchive`, which reads the archive's own
    /// format from its content: a `.cbt` is read as tar, a `.cb7` as 7z, and
    /// a misnamed `.cbr` holding a ZIP (or a `.cbz` holding a tar) as what it
    /// is. `cover.<ext>` wins; else the first image in key order.
    #[test]
    fn every_comic_archive_is_opened_by_its_content() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pages: &[(&str, &[u8])] = &[("page002.jpg", b"two"), ("page001.jpg", b"one")];
        let named: &[(&str, &[u8])] = &[("page001.jpg", b"one"), ("cover.png", b"cover")];
        for (path, cover, bytes) in [
            (
                write_tar(&dir, "a.cbt", pages),
                "page001.jpg",
                b"one".as_slice(),
            ),
            (
                write_tar(&dir, "b.cbt", named),
                "cover.png",
                b"cover".as_slice(),
            ),
            (
                write_7z(&dir, "c.cb7", pages),
                "page001.jpg",
                b"one".as_slice(),
            ),
            (
                write_7z(&dir, "d.cb7", named),
                "cover.png",
                b"cover".as_slice(),
            ),
            (
                write_archive(&dir, "e.cbr", pages, None),
                "page001.jpg",
                b"one".as_slice(),
            ),
            (
                write_tar(&dir, "f.cbz", named),
                "cover.png",
                b"cover".as_slice(),
            ),
        ] {
            assert_eq!(
                read_comic_cover(&path),
                Some((cover.to_owned(), bytes.to_vec())),
                "{path}"
            );
        }
        // Not an archive at all, whatever its name: nothing.
        let junk = dir.path().join("g.cbz");
        std::fs::write(&junk, b"not an archive").expect("write");
        assert!(read_comic_cover(&junk.to_string_lossy()).is_none());
    }

    /// The 7z and bsdtar on `PATH` that can list the fixture (a 7z without
    /// the RAR format cannot), so the tests that run the real tools skip the
    /// ones that cannot read RAR.
    fn rar_readers(fixture: &str) -> Vec<RarReader> {
        use ferrofin_util::program_path::which_on_path;
        let readers: Vec<RarReader> = [
            which_on_path("7z").map(RarReader::SevenZip),
            which_on_path("bsdtar").map(RarReader::Bsdtar),
        ]
        .into_iter()
        .flatten()
        .filter(|reader| {
            run_archive_tool(reader.program(), &reader.list_args(fixture), fixture).is_some_and(
                |listing| {
                    !reader
                        .entries(&String::from_utf8_lossy(&listing))
                        .is_empty()
                },
            )
        })
        .collect();
        if readers.is_empty() {
            eprintln!("skipped: no 7z or bsdtar on PATH reads RAR");
        }
        readers
    }

    /// A RAR comic's cover is read through 7z, or bsdtar. The fixture is a RAR 4
    /// archive written byte by byte from the format, with no rar tool: the
    /// marker block, the main header, then per entry a file header (method
    /// 0x30, stored; header CRC = the low 16 bits of the CRC-32 of the header
    /// after its CRC field) followed by the entry's bytes, and the end block.
    /// It holds two 1x1 PNGs, `page002.png` then `[Scans] 001.png`. The cover
    /// is the second, the first in key order, whose name is no pattern to
    /// match.
    #[test]
    fn a_rar_comic_cover_is_read_through_the_archive_tool() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/stored-pages.cbr");
        let archive = std::fs::read(path).expect("read the fixture");
        let readers = rar_readers(path);
        for reader in &readers {
            let (name, bytes) = rar_cover(reader, path).expect("the cover");
            assert_eq!(name, "[Scans] 001.png", "{reader:?}");
            let at = archive
                .windows(bytes.len())
                .position(|window| window == bytes)
                .expect("the cover is stored as is");
            assert!(bytes.starts_with(b"\x89PNG"), "{reader:?}");
            assert!(archive[..at].ends_with(b"[Scans] 001.png"), "{reader:?}");
        }
        // And through the tool `read_comic_cover` finds, when it reads RAR.
        if RarReader::get().is_some_and(|reader| readers.contains(reader)) {
            assert_eq!(
                read_comic_cover(path).map(|(name, _)| name).as_deref(),
                Some("[Scans] 001.png")
            );
        }
    }

    /// Each tool writes out only the entry named exactly: a decoy that a
    /// wildcard, an unanchored or a recursive match would also take comes
    /// first in the archive. The tools read tar as well, which the test
    /// writes; a non-ASCII name is read and matched as UTF-8.
    #[test]
    fn an_archive_tool_extracts_only_the_entry_named_exactly() {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/stored-pages.cbr");
        let dir = tempfile::tempdir().expect("tempdir");
        for reader in &rar_readers(fixture) {
            for (decoy, cover) in [
                ("abc.png", "a*.png"),
                ("a.png", "?.png"),
                ("sub/001.png", "001.png"),
                ("notes.txt", "Café 表紙 001.png"),
            ] {
                let path = write_tar(&dir, "names.cbt", &[(decoy, b"decoy"), (cover, b"cover")]);
                assert_eq!(
                    rar_cover(reader, &path),
                    Some((cover.to_owned(), b"cover".to_vec())),
                    "{reader:?}"
                );
            }
            // The archive's own name is no pattern either: a sibling it would
            // match, whose page comes first, is not listed with it.
            let sibling = write_tar(&dir, "What!.cbt", &[("page1.png", b"sibling")]);
            let path = write_tar(&dir, "What?.cbt", &[("page2.png", b"mine")]);
            assert_eq!(
                rar_cover(reader, &path),
                Some(("page2.png".to_owned(), b"mine".to_vec())),
                "{reader:?} beside {sibling}"
            );
        }
    }

    /// A 7z whose `7z i` lists the RAR5 decoder is preferred to bsdtar.
    #[cfg(unix)]
    #[test]
    fn a_7z_that_decodes_rar_is_preferred() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let seven_zip = dir.path().join("7z");
        std::fs::write(&seven_zip, "#!/bin/sh\necho ' 1   D     40305 Rar5'\n").expect("write");
        std::fs::set_permissions(&seven_zip, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        std::fs::write(dir.path().join("bsdtar"), b"").expect("write");
        // Another test thread that forks while the script is open for writing
        // holds it open until its child execs, and running it fails meanwhile
        // (ETXTBSY): run it once it runs.
        while std::process::Command::new(&seven_zip)
            .output()
            .is_err_and(|err| err.kind() == std::io::ErrorKind::ExecutableFileBusy)
        {
            std::thread::yield_now();
        }
        assert_eq!(
            RarReader::find(Some(dir.path().as_os_str())),
            Some(RarReader::SevenZip(seven_zip))
        );
    }

    /// 7z is preferred when it decodes RAR, else bsdtar, else a 7z that reads
    /// only uncompressed entries. The files here cannot run, so 7z never
    /// shows a RAR decoder ([`a_7z_that_decodes_rar_is_preferred`] runs one).
    #[test]
    fn the_rar_reader_is_bsdtar_unless_7z_decodes_rar() {
        let only = |names: &[&str]| {
            let dir = tempfile::tempdir().expect("tempdir");
            for name in names {
                std::fs::write(dir.path().join(name), b"").expect("write");
            }
            let found = RarReader::find(Some(dir.path().as_os_str()));
            (found, dir)
        };
        let (found, dir) = only(&["7z", "bsdtar"]);
        assert_eq!(found, Some(RarReader::Bsdtar(dir.path().join("bsdtar"))));
        let (found, dir) = only(&["7z"]);
        assert_eq!(found, Some(RarReader::SevenZip(dir.path().join("7z"))));
        let (found, dir) = only(&["bsdtar"]);
        assert_eq!(found, Some(RarReader::Bsdtar(dir.path().join("bsdtar"))));
        assert_eq!(only(&[]).0, None);
        assert_eq!(RarReader::find(None), None);
    }

    /// Debian's 7-Zip without its RAR plugin lists the RAR formats but no
    /// RAR codecs (`7z i`, 7-Zip 25.01).
    #[test]
    fn a_7z_decodes_rar_only_with_the_rar5_codec() {
        let formats = " 0  ...F..................  Rar      rar r00       R a r ! 1A 07 00\n \
                       0  ...F..................  Rar5     rar r00       R a r ! 1A 07 01 00\n";
        assert!(!lists_rar_decoder(formats));
        assert!(lists_rar_decoder(&format!(
            "{formats}\nCodecs:\n 1   D     40303 Rar3\n 1   D     40305 Rar5\n"
        )));
    }

    #[test]
    fn rar_listings_name_every_entry() {
        let seven_zip = RarReader::SevenZip("7z".into());
        let listing = "Listing archive: a.cbr\n\n--\nPath = a.cbr\nType = Rar\n\n----------\n\
                       Path = page002.png\nFolder = -\nSize = 69\n\nPath = sub/[Scans] 001.png\n\
                       Folder = -\n";
        assert_eq!(
            seven_zip.entries(listing),
            ["page002.png", "sub/[Scans] 001.png"]
        );
        let bsdtar = RarReader::Bsdtar("bsdtar".into());
        assert_eq!(
            bsdtar.entries("page002.png\nsub/[Scans] 001.png\n"),
            ["page002.png", "sub/[Scans] 001.png"]
        );
        assert_eq!(
            bsdtar
                .extract_args("a.cbr", r"a*?[\b.png")
                .last()
                .map(String::as_str),
            Some(r"a\*\?\[\\b.png")
        );
        assert_eq!(
            seven_zip
                .extract_args("a.cbr", "a*.png")
                .last()
                .map(String::as_str),
            Some("a*.png")
        );
    }

    /// The archive tool's output is what it wrote, only when it exits
    /// successfully, and only within the timeout: a tool that runs past it is
    /// killed.
    #[cfg(unix)]
    #[test]
    fn an_archive_tool_is_bounded_and_must_succeed() {
        let sh = ferrofin_util::program_path::which_on_path("sh").expect("sh on PATH");
        let run = |script: &str, timeout| {
            let args = ["-c".to_owned(), script.to_owned()];
            run_archive_tool_within(&sh, &args, "x", timeout, 1024)
        };
        let long = std::time::Duration::from_secs(30);
        assert_eq!(run("printf cover", long), Some(b"cover".to_vec()));
        assert_eq!(run("printf partial; exit 2", long), None);
        let started = std::time::Instant::now();
        assert_eq!(run("sleep 30", std::time::Duration::from_millis(200)), None);
        assert!(
            started.elapsed() < long,
            "the tool was killed at the timeout"
        );
        // Past the cap and still running: only the cap's kill stops it.
        let started = std::time::Instant::now();
        assert_eq!(run("head -c 4096 /dev/zero; exec sleep 30", long), None);
        assert!(started.elapsed() < long, "the tool was killed at the cap");
        assert!(
            run_archive_tool(Path::new("/nonexistent/7z"), &[], "x").is_none(),
            "a tool that cannot start"
        );
    }

    /// A damaged block after the cover's own does not cost the cover: nothing
    /// after it is decoded. sevenz-rust2 0.25 checks every block it decodes, so
    /// reading on would turn the damage into an error that discards the cover.
    #[test]
    fn a_damaged_block_after_the_cover_does_not_lose_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("non-solid.cb7");
        let tail = b"later page stored uncompressed for the test".as_slice();
        let mut writer =
            sevenz_rust2::ArchiveWriter::new(std::fs::File::create(&path).expect("create 7z"))
                .expect("7z writer");
        // Stored, one block per entry, so the later page's bytes sit in the file as is.
        writer.set_content_methods(vec![sevenz_rust2::EncoderMethod::COPY.into()]);
        for (name, bytes) in [
            ("cover.png", b"the cover".as_slice()),
            ("page002.jpg", tail),
        ] {
            writer
                .push_archive_entry(sevenz_rust2::ArchiveEntry::new_file(name), Some(bytes))
                .expect("push entry");
        }
        writer.finish().expect("finish 7z");
        let mut archive = std::fs::read(&path).expect("read 7z");
        let at = archive
            .windows(tail.len())
            .position(|window| window == tail)
            .expect("the later page is stored as is");
        archive[at] ^= 0xFF;
        std::fs::write(&path, &archive).expect("damage the later block");
        assert_eq!(
            read_comic_cover(&path.to_string_lossy()),
            Some(("cover.png".to_owned(), b"the cover".to_vec()))
        );
    }

    /// A solid 7z decodes its entries in one stream, so the ones before the
    /// cover are read through first; an empty entry has no stream at all.
    #[test]
    fn a_solid_7z_comic_yields_the_cover_after_other_pages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("solid.cb7");
        let mut writer =
            sevenz_rust2::ArchiveWriter::new(std::fs::File::create(&path).expect("create 7z"))
                .expect("7z writer");
        let entries: [(&str, &[u8]); 3] = [
            ("page002.jpg", b"second page"),
            ("blank.txt", b""),
            ("page001.jpg", b"first page"),
        ];
        writer
            .push_archive_entries(
                entries
                    .iter()
                    .map(|(name, _)| sevenz_rust2::ArchiveEntry::new_file(name))
                    .collect(),
                entries
                    .iter()
                    .map(|(_, bytes)| sevenz_rust2::SourceReader::new(*bytes))
                    .collect(),
            )
            .expect("solid block");
        writer.finish().expect("finish 7z");
        assert_eq!(
            read_comic_cover(&path.to_string_lossy()),
            Some(("page001.jpg".to_owned(), b"first page".to_vec()))
        );
    }

    /// The per-entry cap holds for any archive's stream: a declared size
    /// over it is refused unread, and so is a stream that runs past it
    /// whatever size it declared.
    #[test]
    fn any_archive_stream_is_read_within_the_cap() {
        let data = vec![7u8; 100];
        assert_eq!(
            read_stream_capped("x", 100, data.as_slice(), 100).map(|b| b.len()),
            Some(100)
        );
        assert!(read_stream_capped("x", 101, data.as_slice(), 100).is_none());
        assert!(read_stream_capped("x", 10, data.as_slice(), 64).is_none());
    }

    #[test]
    fn keys_order_case_first_then_lower_case_then_ordinal() {
        use std::cmp::Ordering::{Equal, Less};
        assert_eq!(dotnet_key_order("page1.jpg", "Page2.jpg"), Less);
        assert_eq!(dotnet_key_order("a.jpg", "A.jpg"), Less);
        assert_eq!(dotnet_key_order("a.jpg", "a.jpg"), Equal);
        // Equal keys: the first entry wins, as `OrderBy` keeps their order.
        let names = vec!["dup.jpg".to_owned(), "dup.jpg".to_owned()];
        assert_eq!(pick_cover(&names).as_deref(), Some("dup.jpg"));
    }

    /// The first-image fallback orders keys as LINQ's `OrderBy(x => x.Key)`
    /// does, with .NET's culture-aware comparer: case is ignored first, and
    /// on a tie the lower-case key comes first.
    #[test]
    fn pages_are_ordered_as_dotnet_orders_their_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (entries, cover) in [
            (vec!["ZZ_scan.jpg", "page001.jpg"], "page001.jpg"),
            (vec!["Page2.jpg", "page1.jpg"], "page1.jpg"),
            (vec!["A.jpg", "a.jpg"], "a.jpg"),
        ] {
            let entries: Vec<(&str, &[u8])> =
                entries.iter().map(|e| (*e, b"x".as_slice())).collect();
            let path = write_archive(&dir, "order.cbz", &entries, None);
            assert_eq!(
                read_comic_cover(&path).map(|(name, _)| name).as_deref(),
                Some(cover)
            );
        }
    }

    #[test]
    fn a_book_with_an_opf_sidecar_is_read_from_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("dune.mobi"), b"book").expect("write");
        std::fs::write(
            dir.path().join("dune.opf"),
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                 <metadata><dc:title>Dune</dc:title></metadata></package>"#,
        )
        .expect("write opf");
        let path = dir.path().join("dune.mobi").to_string_lossy().into_owned();
        assert_eq!(
            read_book_metadata(&path).and_then(|b| b.name).as_deref(),
            Some("Dune")
        );
    }

    /// `XmlDocument.Load` picks the encoding from a BOM, then from the XML
    /// declaration; without either it is strict UTF-8 and the read fails.
    #[rstest::rstest]
    #[case::utf16_le_bom(
        [&b"\xFF\xFE"[..], &"<package xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><metadata><dc:title>Café</dc:title></metadata></package>"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()]
        .concat(),
        Some("Café")
    )]
    #[case::declared_latin1(
        b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><package xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><metadata><dc:title>Caf\xE9</dc:title></metadata></package>".to_vec(),
        Some("Café")
    )]
    #[case::undeclared_latin1(
        b"<package xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><metadata><dc:title>Caf\xE9</dc:title></metadata></package>".to_vec(),
        None
    )]
    #[case::declared_cp949_with_an_unassigned_pair(
        b"<?xml version=\"1.0\" encoding=\"ks_c_5601-1987\"?><package xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><metadata><dc:title>\xc7\xd1\xa2\xe8\xc9\xa1</dc:title></metadata></package>".to_vec(),
        Some("한?\u{E000}")
    )]
    fn an_opf_sidecar_is_decoded_like_the_xml_reader(
        #[case] bytes: Vec<u8>,
        #[case] expected: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("dune.mobi"), b"book").expect("write");
        std::fs::write(dir.path().join("dune.opf"), bytes).expect("write opf");
        let path = dir.path().join("dune.mobi").to_string_lossy().into_owned();
        assert_eq!(
            read_book_metadata(&path).and_then(|b| b.name).as_deref(),
            expected
        );
    }

    /// `text` in UTF-16 or UTF-32, little- or big-endian, with an optional BOM.
    fn wide(text: &str, width: usize, little_endian: bool, bom: bool) -> Vec<u8> {
        bom.then_some(0xFEFF)
            .into_iter()
            .chain(text.chars().map(u32::from))
            .flat_map(|unit| {
                let bytes = if little_endian {
                    unit.to_le_bytes().to_vec()
                } else {
                    unit.to_be_bytes().to_vec()
                };
                match (width, little_endian) {
                    (2, true) => bytes[..2].to_vec(),
                    (2, false) => bytes[2..].to_vec(),
                    _ => bytes,
                }
            })
            .collect()
    }

    const DOC: &str = "<a>Café</a>";

    #[rstest::rstest]
    #[case::utf8(DOC.as_bytes().to_vec(), Some(DOC))]
    #[case::utf8_bom([&b"\xEF\xBB\xBF"[..], DOC.as_bytes()].concat(), Some(DOC))]
    #[case::utf16_be_bom(wide(DOC, 2, false, true), Some(DOC))]
    #[case::utf16_le_bomless(wide(DOC, 2, true, false), Some(DOC))]
    #[case::utf16_be_bomless(wide(DOC, 2, false, false), Some(DOC))]
    #[case::utf32_le_bom(wide(DOC, 4, true, true), Some(DOC))]
    #[case::utf32_be_bom(wide(DOC, 4, false, true), Some(DOC))]
    #[case::utf32_le_bomless(wide(DOC, 4, true, false), Some(DOC))]
    #[case::utf32_partial_unit([wide(DOC, 4, true, true), vec![0]].concat(), None)]
    #[case::single_quoted(
        b"<?xml version='1.0' encoding = 'windows-1252' ?><a>Caf\xE9</a>".to_vec(),
        Some("<?xml version='1.0' encoding = 'windows-1252' ?><a>Café</a>")
    )]
    #[case::unknown_label(b"<?xml version=\"1.0\" encoding=\"klingon\"?><a/>".to_vec(), None)]
    #[case::unterminated_label(
        b"<?xml version=\"1.0\" encoding=\"latin1?><a>Caf\xC3\xA9</a>".to_vec(),
        Some("<?xml version=\"1.0\" encoding=\"latin1?><a>Café</a>")
    )]
    #[case::stylesheet_is_not_a_declaration(
        b"<?xml-stylesheet encoding=\"latin1\"?><a>Caf\xC3\xA9</a>".to_vec(),
        Some("<?xml-stylesheet encoding=\"latin1\"?><a>Café</a>")
    )]
    #[case::undeclared_invalid_utf8(b"<a>Caf\xE9</a>".to_vec(), None)]
    #[case::empty(Vec::new(), Some(""))]
    fn decode_xml_detects_the_encoding_like_xml_text_reader(
        #[case] bytes: Vec<u8>,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(decode_xml(&bytes).as_deref(), expected);
    }

    /// `OpfProvider.GetXmlFile` takes the first OPF that exists; one that
    /// fails to load does not fall through to `content.opf`.
    #[test]
    fn an_undecodable_opf_sidecar_does_not_fall_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("dune.mobi"), b"book").expect("write");
        std::fs::write(dir.path().join("dune.opf"), b"<package>\xE9</package>").expect("bad opf");
        std::fs::write(
            dir.path().join("content.opf"),
            r#"<package xmlns:dc="http://purl.org/dc/elements/1.1/">
                 <metadata><dc:title>Dune</dc:title></metadata></package>"#,
        )
        .expect("content.opf");
        let path = dir.path().join("dune.mobi").to_string_lossy().into_owned();
        assert!(read_book_metadata(&path).is_none());
    }

    #[test]
    fn a_comic_info_entry_declared_latin1_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_archive(
            &dir,
            "comic.cbz",
            &[(
                "ComicInfo.xml",
                b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><ComicInfo><Title>Ast\xE9rix</Title></ComicInfo>",
            )],
            None,
        );
        assert_eq!(
            read_book_metadata(&path).and_then(|b| b.name).as_deref(),
            Some("Astérix")
        );
    }

    /// The title of a comic whose `ComicInfo.xml` declares `label` and holds
    /// `title` there, read from the archive.
    fn comic_title_in(label: &str, title: &[u8]) -> Option<String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let document = [
            format!("<?xml version=\"1.0\" encoding=\"{label}\"?><ComicInfo><Title>").as_bytes(),
            title,
            b"</Title></ComicInfo>",
        ]
        .concat();
        let path = write_archive(
            &dir,
            "comic.cbz",
            &[("ComicInfo.xml", document.as_slice())],
            None,
        );
        read_book_metadata(&path).and_then(|b| b.name)
    }

    /// What Jellyfin 12.4 reads from a `ComicInfo.xml` that declares a legacy
    /// encoding (gl-2011): the text .NET's code page of that name gives, with
    /// its replacement for a sequence it has no character for, never a failed
    /// read. `gb2312` and `gbk` are code page 936 there, which takes a lead
    /// byte and the byte after it where `gb18030` takes the lead byte alone.
    #[rstest::rstest]
    #[case::cp949_user_defined("ks_c_5601-1987", b"\xc7\xd1 \xc9\xa1", "한 \u{E000}")]
    #[case::cp949_unassigned("ks_c_5601-1987", b"\xa2\xe8a", "?a")]
    #[case::euc_kr_unassigned("euc-kr", b"\xa2\xe8a", "?a")]
    #[case::gb18030_m_acute("gb18030", b"\x81\x35\xf4\x37", "\u{1E3F}")]
    #[case::gb18030_four_bytes("gb18030", b"\x84\x31\xa5\x30a", "?a")]
    #[case::gb18030_lead_byte("gb18030", b"\x81 a", "? a")]
    #[case::cp936_lead_byte("gbk", b"\x81 a", "?a")]
    #[case::cp936_other_name("gb2312", b"\x81\xffa\xff", "?a\u{F8F5}")]
    #[case::big5_unassigned("big5", b"\xa4\xa4\xa3\xe2", "中?")]
    #[case::shift_jis_unassigned("shift_jis", b"\x82\xa0\x81\xad", "あ\u{30FB}")]
    #[case::euc_jp_unassigned("euc-jp", b"\xa4\xa2\xa3\xa1", "あ\u{30FB}")]
    #[case::windows_1253_unassigned("windows-1253", b"\xe1\xaa", "α\u{F8F9}")]
    #[case::iso_8859_3_unassigned("iso-8859-3", b"\xa5", "\u{F7F5}")]
    #[case::iso_8859_8_i_unassigned("iso-8859-8-i", b"\xe0\xa1", "א\u{F79C}")]
    fn a_declared_legacy_encoding_is_read_with_dotnets_replacement(
        #[case] label: &str,
        #[case] title: &[u8],
        #[case] expected: &str,
    ) {
        assert_eq!(comic_title_in(label, title).as_deref(), Some(expected));
    }

    /// A double-byte code page takes the byte after a lead byte whatever it
    /// is, the `<` of a closing tag too, where `gb18030` takes the lead byte
    /// alone. Jellyfin 12.4 reads the `gb18030` document and none of the
    /// others: its `XDocument.Load` refuses the element left open. The
    /// tokenizer here does not check end tags, so the title is read with the
    /// tag's remains (owner decision pending, tracked in gl-2032).
    #[rstest::rstest]
    #[case("gb18030", b"x\x81", "x?")]
    #[case("ks_c_5601-1987", b"x\x81", "x?/Title>")]
    #[case("gbk", b"x\x81", "x?/Title>")]
    #[case("big5", b"x\x81", "x?/Title>")]
    #[case("shift_jis", b"x\x81", "x\u{30FB}/Title>")]
    #[case("euc-jp", b"x\xa1", "x\u{30FB}/Title>")]
    fn a_lead_byte_before_markup_takes_it_where_dotnets_decoder_does(
        #[case] label: &str,
        #[case] title: &[u8],
        #[case] expected: &str,
    ) {
        assert_eq!(comic_title_in(label, title).as_deref(), Some(expected));
    }

    /// UTF-8 and UTF-16 stay strict, as `XmlReader`'s throwing decoders are:
    /// Jellyfin 12.4 reads none of these documents.
    #[rstest::rstest]
    #[case::declared("utf-8", b"Caf\xe9")]
    #[case::upper_case("UTF-8", b"Caf\xe9")]
    #[case::cut_off("utf-8", b"\xe4\xb8")]
    fn a_declared_utf8_document_with_invalid_bytes_is_not_read(
        #[case] label: &str,
        #[case] title: &[u8],
    ) {
        assert_eq!(comic_title_in(label, title), None);
    }

    /// What stays as it was, each an open question of its own: sequences
    /// `encoding_rs` decodes to a character where the .NET code page of the
    /// declared name has a Private Use Area code point, `?` or another
    /// character (gl-2008), and Big5's user-defined pairs (gl-2012).
    #[rstest::rstest]
    #[case::cp936_euro("gbk", b"\xa2\xe3", "\u{20AC}")]
    #[case::cp936_four_bytes("gbk", b"\x81\x30\x81\x30a", "\u{80}a")]
    #[case::cp51949_user_defined("euc-kr", b"\xc9\xa1a", "\u{E000}a")]
    #[case::cp51949_b4d3("euc-kr", b"\xb4\xd3", "\u{B2D2}")]
    #[case::euc_jp_jis_x_0212("euc-jp", b"\x8f\xb0\xa1", "\u{4E02}")]
    #[case::big5_user_defined("big5", b"\x81\x40", "\u{FFFD}@")]
    #[case::latin1_is_windows_1252("iso-8859-1", b"\x92", "\u{2019}")]
    #[case::ascii_is_windows_1252("us-ascii", b"\xe9", "é")]
    fn declared_encoding_differences_that_wait_for_a_decision_are_left_alone(
        #[case] label: &str,
        #[case] title: &[u8],
        #[case] expected: &str,
    ) {
        assert_eq!(comic_title_in(label, title).as_deref(), Some(expected));
    }

    /// CR LF, a lone CR and an LF as a document holds them, then as character
    /// references and in a CDATA section.
    const MIXED_LINE_ENDS: &str = "one\r\ntwo\rthree\nfour [&#13;&#10;] [<![CDATA[x\ry\r\nz]]>]";

    /// Jellyfin's `ComicInfo.xml` readers load through `XmlReader.Create`,
    /// which reads CR LF and a lone CR in the document as one line feed, in a
    /// CDATA section too; a character reference is no line end (gl-2029,
    /// measured on Jellyfin 12.4 through all three files).
    #[rstest::rstest]
    #[case::beside_the_comic(Some("ComicInfo.xml"))]
    #[case::named_after_the_comic(Some("comic.xml"))]
    #[case::inside_the_archive(None)]
    fn a_comic_infos_line_ends_are_read_as_line_feeds(#[case] sidecar: Option<&str>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let document = format!(
            "<ComicInfo>\r\n<Title>T</Title>\r\n<Summary>{MIXED_LINE_ENDS}</Summary>\r\n</ComicInfo>\r\n"
        );
        let mut entries: Vec<(&str, &[u8])> = vec![("001.jpg", b"page")];
        match sidecar {
            Some(name) => std::fs::write(dir.path().join(name), &document).expect("write sidecar"),
            None => entries.push(("ComicInfo.xml", document.as_bytes())),
        }
        let path = write_archive(&dir, "comic.cbz", &entries, None);
        assert_eq!(
            read_book_metadata(&path)
                .and_then(|b| b.overview)
                .as_deref(),
            Some("one\ntwo\nthree\nfour [\r\n] [x\ny\nz]")
        );
    }

    /// An OPF is loaded by `XmlDocument.Load`, whose reader does not normalise
    /// line ends: Jellyfin 12.4 stores every carriage return of a sidecar's
    /// and of an EPUB's description, and so does the reader here.
    #[rstest::rstest]
    #[case::sidecar(false)]
    #[case::epub(true)]
    fn an_opfs_line_ends_are_kept_as_written(#[case] epub: bool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let opf = format!(
            "<package xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\r\n<metadata>\r\n\
             <dc:title>T</dc:title>\r\n<dc:description>{MIXED_LINE_ENDS}</dc:description>\r\n\
             </metadata>\r\n</package>\r\n"
        );
        let path = if epub {
            let container = br#"<container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"#;
            write_archive(
                &dir,
                "book.epub",
                &[
                    ("META-INF/container.xml", container),
                    ("content.opf", opf.as_bytes()),
                ],
                None,
            )
        } else {
            std::fs::write(dir.path().join("book.mobi"), b"book").expect("write book");
            std::fs::write(dir.path().join("book.opf"), &opf).expect("write opf");
            dir.path().join("book.mobi").to_string_lossy().into_owned()
        };
        assert_eq!(
            read_book_metadata(&path)
                .and_then(|b| b.overview)
                .as_deref(),
            Some("one\r\ntwo\rthree\nfour [\r\n] [x\ry\r\nz]")
        );
    }

    /// `XmlDocument.Load`'s reader has `Normalization` off for an attribute
    /// value too: Jellyfin 12.4 stores the line ends and the tab an OPF's
    /// `calibre:series` attribute holds as the document has them, where
    /// `XmlReader.Create` reads each as one space (an NFO's attribute).
    #[rstest::rstest]
    #[case::sidecar(false)]
    #[case::epub(true)]
    fn an_opfs_attribute_keeps_its_white_space_as_written(#[case] epub: bool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let opf = "<package xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\r\n<metadata>\r\n\
                   <dc:title>T</dc:title>\r\n<meta name=\"calibre:series\" \
                   content=\"crlf[\r\n] cr[\r] lf[\n] tab[\t] ref[&#13;&#10;&#9;]\"/>\r\n\
                   </metadata>\r\n</package>\r\n";
        let path = if epub {
            let container = br#"<container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"#;
            write_archive(
                &dir,
                "book.epub",
                &[
                    ("META-INF/container.xml", container),
                    ("content.opf", opf.as_bytes()),
                ],
                None,
            )
        } else {
            std::fs::write(dir.path().join("book.mobi"), b"book").expect("write book");
            std::fs::write(dir.path().join("book.opf"), opf).expect("write opf");
            dir.path().join("book.mobi").to_string_lossy().into_owned()
        };
        assert_eq!(
            read_book_metadata(&path)
                .and_then(|b| b.series_name)
                .as_deref(),
            Some("crlf[\r\n] cr[\r] lf[\n] tab[\t] ref[\r\n\t]")
        );
    }

    #[test]
    fn a_missing_file_is_never_an_error() {
        assert!(read_book_metadata("/nope/missing.cbz").is_none());
        assert!(read_book_cover("/nope/missing.epub").is_none());
    }

    #[test]
    fn extensions_are_read_case_insensitively() {
        assert_eq!(extension_of("/b/Book.EPUB"), "epub");
        assert_eq!(extension_of("/b/comic.cbz"), "cbz");
        assert_eq!(extension_of("/b/no-extension"), "");
    }

    /// `ProbeProvider.FetchAsync(Book)`: a comic's runtime is its
    /// non-directory entries × 10000 whatever the archive format, read by its
    /// content; an EPUB and the Kindle formats get one second; a RAR is not
    /// counted yet (gl-747).
    #[test]
    fn a_comic_runtime_counts_its_non_directory_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files: &[(&str, &[u8])] = &[
            ("pages/001.jpg", b"one"),
            ("pages/002.jpg", b"two"),
            ("ComicInfo.xml", b"<ComicInfo/>"),
        ];
        let cbz = {
            let path = dir.path().join("a.cbz");
            let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).expect("create"));
            let options = zip::write::SimpleFileOptions::default();
            writer.add_directory("pages/", options).expect("dir");
            for (name, bytes) in files {
                writer.start_file(*name, options).expect("start");
                std::io::Write::write_all(&mut writer, bytes).expect("write");
            }
            writer.finish().expect("finish");
            path.to_string_lossy().into_owned()
        };
        let cbt = {
            let path = write_tar(&dir, "b.cbt", files);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            let mut bytes = std::fs::read(&path).expect("read tar");
            // Rewrite with the directory first: `append_data` after `finish`
            // would land behind the end-of-archive blocks.
            let mut builder = tar::Builder::new(Vec::new());
            builder
                .append_data(&mut header, "pages/", std::io::empty())
                .expect("dir");
            let mut archive = tar::Archive::new(bytes.as_slice());
            for entry in archive.entries().expect("entries") {
                let mut entry = entry.expect("entry");
                let mut header = entry.header().clone();
                let name = entry.path().expect("path").into_owned();
                builder
                    .append_data(&mut header, name, &mut entry)
                    .expect("copy");
            }
            bytes = builder.into_inner().expect("finish");
            std::fs::write(&path, bytes).expect("write tar");
            path
        };
        let cb7 = {
            let path = dir.path().join("c.cb7");
            let mut writer =
                sevenz_rust2::ArchiveWriter::new(std::fs::File::create(&path).expect("create"))
                    .expect("7z writer");
            writer
                .push_archive_entry::<&[u8]>(
                    sevenz_rust2::ArchiveEntry::new_directory("pages"),
                    None,
                )
                .expect("dir");
            for (name, bytes) in files {
                writer
                    .push_archive_entry(sevenz_rust2::ArchiveEntry::new_file(name), Some(*bytes))
                    .expect("push");
            }
            writer.finish().expect("finish");
            path.to_string_lossy().into_owned()
        };
        // A ZIP named `.cbr` is read as the ZIP it is.
        let zip_as_cbr = dir.path().join("d.cbr");
        std::fs::copy(&cbz, &zip_as_cbr).expect("copy");
        for path in [&cbz, &cbt, &cb7, &zip_as_cbr.to_string_lossy().into_owned()] {
            assert_eq!(book_run_time_ticks(path, 100_000), Some(30_000), "{path}");
        }
        // The cap counts every entry, directories too: four fit in four.
        assert_eq!(book_run_time_ticks(&cbz, 4), Some(30_000));
        for path in [&cbz, &cbt, &cb7] {
            assert_eq!(book_run_time_ticks(path, 3), None, "{path} is past the cap");
        }
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).expect("write");
            path.to_string_lossy().into_owned()
        };
        assert_eq!(
            book_run_time_ticks(&write("f.cbz", b"not an archive"), 100_000),
            None
        );
        for name in ["g.epub", "h.mobi", "i.azw", "j.AZW3"] {
            assert_eq!(
                book_run_time_ticks(&write(name, b"any"), 100_000),
                Some(NOMINAL_BOOK_RUN_TIME_TICKS),
                "{name}"
            );
        }
        assert_eq!(book_run_time_ticks(&write("k.txt", b"any"), 100_000), None);
        assert_eq!(
            book_run_time_ticks(&write("l.pdf", b"%PDF-1.4 broken"), 100_000),
            None
        );
    }

    /// Archives at the edges: a real RAR is not counted until gl-747, so the
    /// item keeps its runtime; an empty archive has no pages (upstream stores
    /// 0 too); and a ZIP folder written with a backslash is a folder.
    #[test]
    fn edge_case_comic_archives_count_as_upstream_counts_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).expect("write");
            path.to_string_lossy().into_owned()
        };
        assert_eq!(
            book_run_time_ticks(&write("e.cbr", b"Rar!\x1A\x07\x01\x00rest"), 100_000),
            None
        );
        // An empty archive has no pages (upstream stores 0 too), and a ZIP
        // directory written with a backslash is a directory.
        let empty = dir.path().join("m.cbz");
        zip::ZipWriter::new(std::fs::File::create(&empty).expect("create"))
            .finish()
            .expect("finish");
        assert_eq!(
            book_run_time_ticks(&empty.to_string_lossy(), 100_000),
            Some(0)
        );
        let backslash = dir.path().join("n.cbz");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&backslash).expect("create"));
        for name in ["scans\\", "scans\\001.jpg"] {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .expect("entry");
        }
        writer.finish().expect("finish");
        assert_eq!(
            book_run_time_ticks(&backslash.to_string_lossy(), 100_000),
            Some(10_000)
        );
    }
}
