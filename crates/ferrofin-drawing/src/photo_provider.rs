//! `PhotoProvider` — the photo embedded-information metadata provider, port of
//! `Emby.Photos.PhotoProvider`.
//!
//! In C# this is an `ICustomMetadataProvider<Photo>` + `IForcedProvider` +
//! `IHasItemChangeMonitor`. Two of those strategy interfaces are, per the
//! `ferrofin-traits` port note, **not** ported as traits — they become
//! match-on-item-kind logic in `ferrofin-core`; and `IForcedProvider` is a pure
//! marker. `IHasItemChangeMonitor.HasChanged` (run the provider when the
//! file's last write time moved) belongs to the refresh decision in
//! `ferrofin_providers::refresh_plan`, which covers a changed photo through
//! `RequiresRefresh` in `Default` and `FullRefresh` refreshes; a
//! `ValidationOnly` refresh and a row with no stored `DateModified` do not run
//! this provider yet (gl-1530). So this port is a plain struct exposing the
//! provider's two behaviours as methods:
//!
//! - [`name`](PhotoProvider::name) → the constant `"Embedded Information"`.
//! - [`fetch`](PhotoProvider::fetch) → the `FetchAsync` body: set the Primary
//!   image path, then backfill zero/negative width/height from the
//!   [`ImageProcessor`].
//!
//! # Always-on vs. conditional
//!
//! Two halves, as in C#: the **always-on** dimension backfill, and the
//! **conditional** EXIF mapping behind the extension gate
//! ([`is_exif_candidate`]) — aperture / shutter / make / model / rating /
//! comment / title / date-taken / software / orientation / exposure / focal
//! length / lat-long-alt / ISO.
//!
//! C# reads the tags through TagLib#. This port walks a JPEG's segments
//! (`jpeg_header`), a PNG's chunks (`comment::png_text`) and the IFDs of their
//! EXIF block, or of a TIFF (`primary_tiff`), as TagLib# does, and parses the
//! entries found with `kamadak-exif`. The EXIF block of a WebP or an AVIF, which
//! TagLib# cannot open (`container`), is read the same way.
//! TagLib#'s combined tag takes every field from the first of its tags that has
//! it, the XMP tag before the IFD one (`CombinedImageTag.AllTags`). This port
//! reads the XMP, IPTC-IIM and PNG text tags for the comment and a PNG's
//! software only (`comment`); the other fields, and `Genres` and `Tags`, which
//! only those tags hold, are not mapped yet (gl-1975).
//! [`PhotoItem::kept_fields`] says which of them the XMP packet names, so that a
//! stored one is not taken as gone from the file.

use chrono::{DateTime, Datelike as _, NaiveDateTime, TimeZone as _, Utc};
use ferrofin_model::drawing::ImageOrientation;
use ferrofin_model::entities::ImageType;
use ferrofin_traits::drawing::ImageProcessor;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::{ItemImageInfo, file_date_modified};
use ferrofin_traits::providers::ItemUpdateType;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Cursor, Read, Seek};
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

mod comment;
mod container;

/// The provider's display name. Port of the C# `Name => "Embedded Information"`.
const PROVIDER_NAME: &str = "Embedded Information";

/// The file extensions (leading dot, lowercase) that the EXIF branch is allowed
/// to open.
///
/// Port of the C# `_includeExtensions` set. The C# comment notes the gate
/// exists because "other extensions might cause taglib to hang". Compared
/// case-insensitively against the source extension.
const EXIF_INCLUDE_EXTENSIONS: [&str; 7] =
    [".jpg", ".jpeg", ".png", ".tiff", ".cr2", ".webp", ".avif"];

/// Whether `path`'s extension is one the EXIF branch opens.
///
/// Port of the C# `_includeExtensions.Contains(Path.GetExtension(path),
/// StringComparison.OrdinalIgnoreCase)` gate. Matched case-insensitively; a
/// path with no extension is never a candidate.
#[must_use]
pub fn is_exif_candidate(path: &str) -> bool {
    let ext = extension_of(path);
    EXIF_INCLUDE_EXTENSIONS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&ext))
}

/// The lowercase extension (with leading dot) of `path`, or `""` when there is
/// none. Mirrors C# `Path.GetExtension`, folded to lowercase for the
/// case-insensitive gate.
fn extension_of(path: &str) -> String {
    let last_segment = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match last_segment.rfind('.') {
        Some(idx) => last_segment[idx..].to_ascii_lowercase(),
        None => String::new(),
    }
}

/// The photo whose embedded information is being refreshed.
///
/// A value struct standing in for the C# `Photo` (a `BaseItem` subclass), holding
/// the fields [`fetch`](PhotoProvider::fetch) reads or writes.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PhotoItem {
    /// The item's stable identity. Port of `BaseItem.Id`; forwarded to
    /// [`ImageProcessor::get_item_image_dimensions`] (which uses it only for a
    /// debug log line).
    pub id: Uuid,

    /// The path to the source image file. Port of `BaseItem.Path`.
    pub path: String,

    /// Set by [`PhotoProvider::fetch`] when the file was read as TagLib would
    /// open it, with or without EXIF, and with a size, and for a WebP or an
    /// AVIF Ferrofin reads where TagLib cannot (an accepted divergence,
    /// gl-1614).
    ///
    /// Not a Jellyfin field: C# expresses the same thing by only reaching the
    /// end of the assignment block inside its `try`. A caller must not write
    /// the unconditionally-assigned fields (`overview`, `community_rating`)
    /// back onto a row when this is `false`, or a file TagLib would refuse
    /// would clear values it never spoke about.
    pub exif_was_read: bool,

    /// Set instead of [`exif_was_read`](Self::exif_was_read) when the file
    /// opened as TagLib would open it but holds no size. C# `FetchAsync` has
    /// assigned the aperture and shutter speed the EXIF holds and the camera
    /// make and model when it throws at `Properties.PhotoWidth`
    /// (`PhotoProvider.cs:77-95`), so a caller writes back those four fields
    /// alone, the aperture and shutter speed only where they are `Some`.
    pub exif_partly_read: bool,

    /// The fields, by their `Data` key or `CommunityRating`, whose stored value
    /// a caller keeps when this read found none: those the file's XMP packet
    /// names, which Jellyfin reads there before the EXIF and this does not yet
    /// (gl-1975), and the rating of a WebP or an AVIF, which Jellyfin cannot
    /// open, so it keeps the user's.
    pub kept_fields: Vec<&'static str>,

    /// The image width in pixels (`<= 0` when unknown → backfilled). Port of
    /// `Photo.Width`.
    pub width: i32,

    /// The image height in pixels (`<= 0` when unknown → backfilled). Port of
    /// `Photo.Height`.
    pub height: i32,

    /// The item's attached images, keyed implicitly by [`ItemImageInfo::image_type`].
    /// Port of `BaseItem.ImageInfos`; [`fetch`](PhotoProvider::fetch) sets the
    /// Primary entry and reads it back for dimension probing.
    pub images: Vec<ItemImageInfo>,

    /// The EXIF fields read off the file. Port of the `Photo` subclass's
    /// EXIF-only properties, filled by [`fetch`](PhotoProvider::fetch).
    pub exif: PhotoExif,

    /// `BaseItem.Name` — replaced by the EXIF title when the file carries one
    /// and the field is not locked.
    pub name: Option<String>,

    /// `BaseItem.Overview` — TagLib#'s combined comment, "" when the file holds
    /// none (see `read_exif`).
    pub overview: Option<String>,

    /// `BaseItem.CommunityRating` — the EXIF rating.
    pub community_rating: Option<f64>,

    /// `BaseItem.PremiereDate` / `DateCreated`, from the EXIF date-taken.
    pub date_taken: Option<DateTime<Utc>>,

    /// `BaseItem.ProductionYear`, the year of [`date_taken`](Self::date_taken).
    pub production_year: Option<i32>,

    /// Whether `Name` is admin-locked. Port of
    /// `item.LockedFields.Contains(MetadataField.Name)`, which suppresses the
    /// EXIF title.
    pub name_locked: bool,
}

/// The EXIF-only fields of the C# `Photo`, in the order `FetchAsync` sets them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PhotoExif {
    /// `Photo.Aperture` — the EXIF `ApertureValue` rational.
    pub aperture: Option<f64>,
    /// `Photo.ShutterSpeed` — the EXIF `ShutterSpeedValue` rational.
    pub shutter_speed: Option<f64>,
    /// `Photo.CameraMake` — TIFF `Make`.
    pub camera_make: Option<String>,
    /// `Photo.CameraModel` — TIFF `Model`.
    pub camera_model: Option<String>,
    /// `Photo.Software` — TIFF `Software`.
    pub software: Option<String>,
    /// `Photo.Orientation` — TIFF `Orientation`, `None` for the unset value.
    pub orientation: Option<ImageOrientation>,
    /// `Photo.ExposureTime` — the EXIF `ExposureTime` rational, in seconds.
    pub exposure_time: Option<f64>,
    /// `Photo.FocalLength` — the EXIF `FocalLength` rational, in millimetres.
    pub focal_length: Option<f64>,
    /// `Photo.Latitude` — GPS latitude as signed decimal degrees.
    pub latitude: Option<f64>,
    /// `Photo.Longitude` — GPS longitude as signed decimal degrees.
    pub longitude: Option<f64>,
    /// `Photo.Altitude` — GPS altitude in metres (negative below sea level).
    pub altitude: Option<f64>,
    /// `Photo.IsoSpeedRating` — the EXIF `PhotographicSensitivity`.
    pub iso_speed_rating: Option<i32>,
}

impl PhotoItem {
    /// Points the `image_type` image at the file `path`, last written at
    /// `date_modified`, inserting the entry if absent. Port of
    /// `BaseItem.SetImagePath(ImageType, int, FileSystemMetadata)`: an
    /// existing image has its size reset, which leaves the file to be
    /// measured again, and keeps its blurhash until that happens.
    ///
    /// The `http` arm of the C# string overload has no caller here: the scan's
    /// photos are files.
    fn set_image_path(&mut self, image_type: ImageType, path: &str, date_modified: DateTime<Utc>) {
        if let Some(existing) = self
            .images
            .iter_mut()
            .find(|info| info.image_type == image_type)
        {
            path.clone_into(&mut existing.path);
            existing.date_modified = date_modified;
            // "reset these values"
            existing.width = 0;
            existing.height = 0;
        } else {
            self.images.push(ItemImageInfo {
                path: path.to_owned(),
                image_type,
                date_modified,
                ..Default::default()
            });
        }
    }

    /// Returns the image row for `image_type` (the C# `GetImageInfo(type, 0)`),
    /// or `None` when the item has no such image.
    fn image_info(&self, image_type: ImageType) -> Option<&ItemImageInfo> {
        self.images
            .iter()
            .find(|info| info.image_type == image_type)
    }
}

/// Metadata provider for photos — the embedded-information provider.
///
/// Port of `Emby.Photos.PhotoProvider`. Holds the shared
/// [`ImageProcessor`] used to probe
/// image dimensions when the item's stored width/height are unknown.
pub struct PhotoProvider {
    /// The image processor used for dimension probing. Port of the injected
    /// `IImageProcessor`.
    processor: Arc<dyn ImageProcessor>,
}

impl PhotoProvider {
    /// Constructs a [`PhotoProvider`] over the shared image processor. Port of
    /// the C# constructor (the injected `ILogger` is dropped — logging is the
    /// host's concern and has no oracle).
    #[must_use]
    pub fn new(processor: Arc<dyn ImageProcessor>) -> Self {
        Self { processor }
    }

    /// The provider's display name, always `"Embedded Information"`. Port of the
    /// C# `Name` property.
    #[must_use]
    pub fn name(&self) -> &'static str {
        PROVIDER_NAME
    }

    /// Refreshes the item's embedded information, returning what changed. Port of
    /// `FetchAsync`.
    ///
    /// Always-on behaviour: point the [`ImageType::Primary`] image at the
    /// item's file, dated by its last write time and with an existing image's
    /// size reset, then — when the stored width or height is `<= 0` — probe the
    /// primary image's dimensions through the
    /// [`ImageProcessor`] and write back
    /// any positive result. A "format not supported" probe error
    /// ([`ServiceError::invalid_input`], the analogue of the C# `catch
    /// (ArgumentException)`) is swallowed, leaving the dimensions untouched;
    /// every other error propagates.
    ///
    /// The C# `ImageUpdate | MetadataImport` combined result collapses to
    /// [`ItemUpdateType::ImageUpdate`] — the non-`[Flags]`
    /// [`ItemUpdateType`] port has no
    /// combined variant.
    ///
    /// # Errors
    ///
    /// Returns the underlying [`ServiceError`] if dimension probing fails for a
    /// reason other than an unsupported format.
    pub async fn fetch(&self, item: &mut PhotoItem) -> Result<ItemUpdateType, ServiceError> {
        let path = item.path.clone();
        // On the blocking pool like the EXIF read below: a stalled mount holds
        // a stat as long as it holds an open.
        let owned = path.clone();
        // `file_date_modified` is what every other local image row stores, so
        // the scan's `image_metadata_is_current` compares like with like.
        let modified = tokio::task::spawn_blocking(move || file_date_modified(Path::new(&owned)))
            .await
            .unwrap_or_else(|_| Utc::now());
        item.set_image_path(ImageType::Primary, &path, modified);

        // The EXIF branch, gated on the extension set (C#: "other extensions
        // might cause taglib to hang"). A file TagLib would fail to open leaves
        // the fields alone — C# catches and logs (see `read_exif`).
        if is_exif_candidate(&path) {
            // Opening and parsing the container is synchronous file IO, once
            // per photo — an album is thousands of them. On a stalled NFS mount
            // that would block an async worker thread, so it runs on the
            // blocking pool like the book-archive reads do.
            let owned = path.clone();
            let tags = tokio::task::spawn_blocking(move || read_exif(&owned))
                .await
                .ok()
                .flatten();
            if let Some(tags) = tags {
                apply_exif(item, &tags);
            }
        }

        if (item.width <= 0 || item.height <= 0)
            && let Some(info) = item.image_info(ImageType::Primary).cloned()
        {
            match self
                .processor
                .get_item_image_dimensions(item.id, &info)
                .await
            {
                Ok(size) => {
                    if size.width > 0 && size.height > 0 {
                        item.width = size.width;
                        item.height = size.height;
                    }
                }
                // C# `catch (ArgumentException)` — "format not supported".
                Err(ServiceError::InvalidInput(_)) => {}
                Err(other) => return Err(other),
            }
        }

        Ok(ItemUpdateType::ImageUpdate)
    }
}

/// The EXIF fields read off one file, plus the image size.
///
/// A flat intermediate so the tag→item mapping (`apply_exif`) stays pure and
/// unit-testable without a file on disk.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExifTags {
    /// The EXIF-only fields.
    pub exif: PhotoExif,
    /// TagLib#'s combined comment, "" for a file TagLib would open that holds
    /// none (see `read_exif`).
    pub comment: Option<String>,
    /// `XPTitle`/`ImageDescription` — C# `ImageTag.Title`.
    pub title: Option<String>,
    /// `Rating` — C# `ImageTag.Rating`, 0–5.
    pub rating: Option<f64>,
    /// `DateTimeOriginal` (falling back to `DateTime`) — C# `ImageTag.DateTime`.
    pub date_taken: Option<DateTime<Utc>>,
    /// C# `Properties.PhotoWidth`, each reader's `ExtractProperties`: a
    /// JPEG's frame width, a PNG's IHDR width, a TIFF's IFD0 `ImageWidth`,
    /// else `PixelXDimension` (a CR2's, and a WebP's or an AVIF's, which
    /// TagLib cannot open).
    pub width: Option<i32>,
    /// C# `Properties.PhotoHeight`, from where the width comes from.
    pub height: Option<i32>,
    /// IFD0's `XMLPacket` when it is `BYTE`-typed: the XMP packet TagLib#'s
    /// TIFF reader takes (`Tiff/File.cs`, `Read`), which `read_exif` reads for
    /// a `.tiff` only.
    xmp: Option<Vec<u8>>,
    /// [`PhotoItem::kept_fields`].
    kept_fields: Vec<&'static str>,
    /// IFD0's `ImageWidth` and `ImageLength`, a `.tiff`'s size.
    ifd0_size: (Option<i32>, Option<i32>),
    /// Set for a file TagLib opens without a positive size, of which only the
    /// aperture, shutter speed, camera make and model are read (`read_exif`).
    partial: bool,
}

/// Reads `path`'s EXIF tags, or `None` when TagLib would fail to open it.
///
/// Port of the C# `TagLib.File.Create` + `catch (Exception)` block, and the
/// distinction matters: TagLib opens an image with no EXIF quite happily and
/// hands back an `ImageTag` whose fields are all null, which upstream then
/// assigns — clearing the item's camera/GPS/comment. A file TagLib cannot
/// open throws, and upstream leaves the item alone.
///
/// TagLib picks its reader by the extension, and that reader throws on a file
/// that does not start as its format does, a PNG saved as `.jpg` among them
/// (see `taglib_header`), and on a broken container or EXIF block. Each was
/// measured against Jellyfin 12.4 (gl-1611). A JPEG's container is walked as
/// TagLib walks it (see `jpeg_tags`). A broken IFD it only marks corrupt and
/// reads on, as `primary_tiff` does. So a container that reads with no EXIF in
/// it yields DEFAULT tags, the clearing case; a mismatched, broken or
/// unreadable file yields `None`, the leave-alone case. One it opens without a
/// positive size yields the aperture, shutter speed, camera make and model
/// alone, marked `partial`: `PhotoProvider` reads `Properties.PhotoWidth` after
/// those (`PhotoProvider.cs:68-95`), and `Properties` is null without a size, so
/// it throws there and leaves the rest.
///
/// Ferrofin reads EXIF from containers TagLib reads none from: WebP and AVIF,
/// which it cannot open, and a PNG's `eXIf` chunk, which its PNG reader skips.
/// That is an accepted divergence (owner decision, gl-1614): the files hold the
/// date taken, caption, rating, camera and GPS data, and upstream lists these
/// formats to read them. A PNG's `eXIf` comment takes the IFD tag's place in
/// the combined comment.
fn read_exif(path: &str) -> Option<ExifTags> {
    let file = std::fs::File::open(path).ok()?;
    // A file cut short after this stat can still read as it was; its new write
    // time has it read again on the next scan.
    let len = file.metadata().ok()?.len();
    let mut reader = BufReader::new(file);
    let header = taglib_header(path);
    if let Some(header_matches) = header
        && !header_matches(reader.fill_buf().ok()?)
    {
        return None;
    }
    let extension = extension_of(path);
    let mut tags = match extension.as_str() {
        ".jpg" | ".jpeg" => jpeg_tags(&mut reader, len)?,
        ".png" => png_tags(&mut reader, len)?,
        _ => exif_tags(&mut reader, len)?,
    };
    // TagLib#'s combined `ImageTag.Comment` (`CombinedImageTag.cs:621-631`) is
    // never null: it is "" when no tag holds a comment. A WebP or an AVIF,
    // which TagLib cannot open, keeps only a comment its EXIF holds (gl-1614).
    if header.is_none() {
        tags.comment = tags.comment.filter(|comment| !comment.is_empty());
        tags.kept_fields = vec!["CommunityRating"];
        return Some(tags);
    }
    // A CR2 reads no XMP: its combined tag allows the IFD tag only.
    if extension == ".tiff" {
        (tags.width, tags.height) = tags.ifd0_size;
        tags.kept_fields = xmp_fields(tags.xmp.as_deref().unwrap_or_default());
        let xmp = tags.xmp.as_deref().map(comment::xmp_bytes_comment);
        tags.comment = Some(comment::first_comment([
            xmp.and_then(Result::ok).flatten(),
            tags.comment.take(),
        ]));
    }
    // A CR2 without an Exif IFD is size-less too: TagLib#'s `IFDTag.ExifIFD`
    // makes an empty one for its `ExtractProperties`.
    if tags.width.is_none_or(|w| w <= 0) || tags.height.is_none_or(|h| h <= 0) {
        let PhotoExif {
            aperture,
            shutter_speed,
            camera_make,
            camera_model,
            ..
        } = tags.exif;
        return Some(ExifTags {
            kept_fields: tags.kept_fields,
            exif: PhotoExif {
                aperture,
                shutter_speed,
                camera_make,
                camera_model,
                ..PhotoExif::default()
            },
            partial: true,
            ..ExifTags::default()
        });
    }
    tags.comment.get_or_insert_default();
    Some(tags)
}

/// The header check of the reader TagLibSharp 2.3.0 picks for `path`'s
/// extension (Jpeg and Png `ValidateHeader`, `BaseTiffFile.ReadHeader`, Cr2
/// `ReadAdditionalCR2Header`), or `None` for an extension of
/// [`EXIF_INCLUDE_EXTENSIONS`] it has no reader for: WebP and AVIF, where
/// upstream's `TagLib.File.Create` throws and the photo is left alone.
/// Ferrofin reads those by their content.
fn taglib_header(path: &str) -> Option<fn(&[u8]) -> bool> {
    match extension_of(path).as_str() {
        ".jpg" | ".jpeg" => Some(|head| head.starts_with(b"\xff\xd8")),
        ".png" => Some(|head| head.starts_with(b"\x89PNG\r\n\x1a\n")),
        ".tiff" => Some(tiff_header),
        // After the TIFF header: "CR", version 2.0, and the RAW IFD's offset.
        ".cr2" => Some(|head| {
            tiff_header(head)
                && head
                    .get(8..16)
                    .is_some_and(|cr2| cr2.starts_with(b"CR\x02\x00"))
        }),
        _ => None,
    }
}

/// Whether `head` starts as a TIFF does: a byte order, then the magic 42.
fn tiff_header(head: &[u8]) -> bool {
    head.starts_with(b"II\x2a\x00") || head.starts_with(b"MM\x00\x2a")
}

/// [`read_exif`] for a `.jpg` or `.jpeg`, decided as TagLibSharp 2.3.0's
/// JPEG reader decides (see [`jpeg_header`]). `None` where it throws. With no
/// Exif segment before the scan the tags are the defaults. A TIFF header whose
/// magic is not 42 leaves the photo alone, as `ReadAPP1Segment` throws on one;
/// a byte order other than `MM` it reads as `II`. The size is the frame's, as
/// TagLib#'s `Properties` are, whatever the EXIF says, and 0 without a frame
/// header.
///
/// The comment is the combined one: the XMP tag's, an IPTC-IIM caption
/// filling in for it (`CombinedImageTag.AddTag`), the IFD tag's, then the COM
/// segment's.
fn jpeg_tags<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<ExifTags> {
    let header = jpeg_header(reader, len)?;
    let mut tags = match header.exif {
        Some(mut tiff) => {
            if !tiff.starts_with(b"MM") {
                tiff[..2].copy_from_slice(b"II");
            }
            block_tags(tiff)?
        }
        None => ExifTags::default(),
    };
    tags.width = Some(i32::from(header.width));
    tags.height = Some(i32::from(header.height));
    tags.kept_fields = xmp_fields(header.xmp.as_deref().unwrap_or_default());
    let xmp = header.xmp.as_deref().map(comment::xmp_bytes_comment);
    tags.comment = Some(comment::first_comment([
        xmp.and_then(Result::ok).flatten(),
        header.caption,
        tags.comment.take(),
        header.comment,
    ]));
    Some(tags)
}

/// [`read_exif`] for a `.png`: its IHDR size, the tags of its `eXIf` chunk,
/// which TagLib# skips (gl-1614), so a damaged one counts as none, and the
/// text and XMP TagLib# reads. `None` for one [`comment::png_text`] refuses.
fn png_tags<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<ExifTags> {
    let (width, height) = png_size(reader);
    reader.rewind().ok()?;
    let png = comment::png_text(reader, len)?;
    let mut tags = png.exif.and_then(block_tags).unwrap_or_default();
    (tags.width, tags.height) = (width, height);
    tags.kept_fields = xmp_fields(png.packet.as_deref().unwrap_or_default().as_bytes());
    let software = png.software.filter(|software| !software.is_empty());
    tags.exif.software = tags.exif.software.take().or(software);
    tags.comment = Some(comment::first_comment([
        png.xmp,
        tags.comment.take(),
        png.comment,
    ]));
    Some(tags)
}

/// The fields `PhotoProvider` takes from an XMP packet before the EXIF
/// (TagLibSharp 2.3.0, `XmpTag.cs:1119-1340`): each one's name in the item's
/// `Data`, or the rating's column, and the property it is read from. A position
/// is not among them, as `XmpTag` reads none.
const XMP_FIELDS: [(&str, &str); 8] = [
    ("CameraMake", ":Make"),
    ("CameraModel", ":Model"),
    ("Software", ":CreatorTool"),
    ("Orientation", ":Orientation"),
    ("ExposureTime", ":ExposureTime"),
    ("FocalLength", ":FocalLength"),
    ("IsoSpeedRating", ":ISOSpeedRating"),
    ("CommunityRating", ":Rating"),
];

/// The [`XMP_FIELDS`] whose property `packet` names.
fn xmp_fields(packet: &[u8]) -> Vec<&'static str> {
    let packet = String::from_utf8_lossy(packet);
    XMP_FIELDS
        .into_iter()
        .filter(|(_, property)| packet.contains(property))
        .map(|(field, _)| field)
        .collect()
}

/// What an APP1 segment holding XMP starts with: `XmpTag.XAP_NS` and a NUL.
const XMP_APP1: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

/// What TagLibSharp 2.3.0's `ReadMetadata` (`Jpeg/File.cs`) takes from a
/// JPEG's header segments.
#[derive(Default)]
struct JpegHeader {
    /// The last frame header's width (`ReadSOFSegment`), 0 without one.
    width: u16,
    /// The last frame header's height, 0 without one.
    height: u16,
    /// The TIFF data of the first APP1 segment `ReadAPP1Segment` reads as
    /// Exif.
    exif: Option<Vec<u8>>,
    /// The packet of the first one it reads as XMP.
    xmp: Option<Vec<u8>>,
    /// The first non-empty IPTC-IIM caption of an APP13 segment
    /// (`ReadAPP13Segment`): each one fills in for the XMP comment while it is
    /// empty. A caption TagLib# throws on is none here (gl-1973).
    caption: Option<String>,
    /// The first COM segment's text up to its first NUL (`ReadCOMSegment`),
    /// "" for an empty one.
    comment: Option<String>,
}

/// Walks a JPEG's segments as TagLibSharp 2.3.0's `ValidateHeader` and
/// `ReadMetadata` do, from SOI to SOS or EOI, seeking past each segment, so the
/// scan data is never read. `None` where those throw: no SOI, the file ending
/// in a marker or a size, a marker not starting with `0xFF`
/// (`ReadSegmentMarker`), and a size under 2 or a segment reaching the end of
/// the file (`ReadSegmentSize`).
///
/// `reader` must be at the start of a file of `len` bytes.
fn jpeg_header<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<JpegHeader> {
    let mut header = JpegHeader::default();
    let mut soi = [0; 2];
    reader.read_exact(&mut soi).ok()?;
    if soi != [0xff, 0xd8] {
        return None;
    }
    let mut at: u64 = 2;
    loop {
        let mut marker = [0; 2];
        reader.read_exact(&mut marker).ok()?;
        if marker[0] != 0xff {
            return None;
        }
        // EOI or SOS.
        if matches!(marker[1], 0xd9 | 0xda) {
            return Some(header);
        }
        let mut size = [0; 2];
        reader.read_exact(&mut size).ok()?;
        let size = u16::from_be_bytes(size);
        // The size counts its own two bytes, and a byte must follow the segment.
        let next = at + 2 + u64::from(size);
        if size < 2 || next >= len {
            return None;
        }
        let data = i64::from(size - 2);
        let length = usize::from(size - 2);
        let exif_room = header.exif.is_none() && length >= 14;
        let read = match marker[1] {
            // APP1: the first with room for an Exif header (14 bytes) that
            // has one, else the first XMP one.
            0xe1 if exif_room || (header.xmp.is_none() && length >= XMP_APP1.len()) => {
                let mut segment = vec![0; length];
                reader.read_exact(&mut segment).ok()?;
                if exif_room && segment.starts_with(b"Exif\0\0") {
                    header.exif = Some(segment.split_off(6));
                } else if header.xmp.is_none() && segment.starts_with(XMP_APP1) {
                    header.xmp = Some(segment.split_off(XMP_APP1.len()));
                }
                data
            }
            // APP13, until one holds a caption.
            0xed if header.caption.is_none() => {
                let mut segment = vec![0; length];
                reader.read_exact(&mut segment).ok()?;
                let caption = comment::iim_caption(&segment).ok().flatten();
                header.caption = caption.filter(|caption| !caption.is_empty());
                data
            }
            // COM: the first.
            0xfe if header.comment.is_none() => {
                let mut segment = vec![0; length];
                reader.read_exact(&mut segment).ok()?;
                let text = segment.split(|byte| *byte == 0).next().unwrap_or_default();
                header.comment = Some(comment::decode_text(text));
                data
            }
            // SOF0-3 and SOF9-11: the precision, height and width, read
            // whatever the size says, each from the bytes there are
            // (`ByteVector.ToUShort`).
            0xc0..=0xc3 | 0xc9..=0xcb => {
                let mut frame = Vec::with_capacity(5);
                reader.by_ref().take(5).read_to_end(&mut frame).ok()?;
                let field = |from: usize| {
                    frame
                        .get(from..frame.len().min(from + 2))
                        .unwrap_or_default()
                        .iter()
                        .fold(0, |n, &byte| (n << 8) | u16::from(byte))
                };
                header.height = field(1);
                header.width = field(3);
                i64::try_from(frame.len()).ok()?
            }
            _ => 0,
        };
        reader.seek_relative(data - read).ok()?;
        at = next;
    }
}

/// A PNG's size as TagLibSharp 2.3.0's `ReadIHDRChunk` (`Png/File.cs`) reads
/// it: the width and height of the IHDR chunk, which must come first.
/// `reader` must be at the start of the file.
///
/// Each is `None` where TagLib# throws instead, which leaves the photo alone
/// there and reads it partly here (gl-1973): a first chunk that is not a
/// 13-byte IHDR, or a size over 2^31 - 1. TagLib# also checks the chunk's
/// CRC, which this does not.
fn png_size(reader: &mut impl Read) -> (Option<i32>, Option<i32>) {
    let mut head = [0; 24];
    if reader.read_exact(&mut head).is_err() || head[8..16] != *b"\0\0\0\x0dIHDR" {
        return (None, None);
    }
    let field = |at: usize| {
        let bytes = [head[at], head[at + 1], head[at + 2], head[at + 3]];
        i32::try_from(u32::from_be_bytes(bytes)).ok()
    };
    (field(16), field(20))
}

/// [`read_exif`] for a `.tiff`, a `.cr2`, a `.webp` or an `.avif` of `len`
/// bytes. The last two are told apart by their content, so a JPEG or a PNG
/// under their names is read too. A file without an EXIF block gives the
/// defaults, and one that is none of these or whose container is broken `None`.
fn exif_tags<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<ExifTags> {
    // A peek leaves the reader at the start.
    let head = reader.fill_buf().ok()?;
    let block = if tiff_header(head) {
        return tiff_tags(reader, len);
    } else if head.starts_with(b"\xff\xd8") {
        jpeg_header(reader, len)?.exif
    } else if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        comment::png_text(reader, len)?.exif
    } else if head.starts_with(b"RIFF") {
        container::webp(reader, len)?.exif
    } else {
        container::avif(reader, len)?.exif
    };
    match block {
        Some(block) => block_tags(block),
        None => Some(ExifTags::default()),
    }
}

/// The tags of the EXIF block a JPEG segment, a PNG or a WebP chunk or an AVIF
/// item holds ([`tiff_tags`]).
fn block_tags(block: Vec<u8>) -> Option<ExifTags> {
    let len = u64::try_from(block.len()).ok()?;
    tiff_tags(&mut BufReader::new(Cursor::new(block)), len)
}

/// The tags of a TIFF of `len` bytes, or an EXIF block, which is one, that
/// `reader` is at the start of. kamadak-exif parses the copy [`primary_tiff`]
/// makes, never the TIFF itself.
fn tiff_tags<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<ExifTags> {
    let exif = exif::Reader::new()
        .read_raw(primary_tiff(reader, len)?)
        .ok()?;
    Some(tags_from(&exif))
}

/// The TIFF `LONG` field type, the type of a sub-IFD pointer.
const TIFF_LONG: u16 = 4;

/// The highest count TagLibSharp 2.3.0 takes an entry with
/// (`IFDReader.CreateIFDEntry`).
const TAGLIB_COUNT_LIMIT: u32 = 0x1000_0000;

/// Copies the [`PRIMARY_TAGS`] of a TIFF of `len` bytes into a small TIFF of
/// their own, reading damage as TagLibSharp 2.3.0's `IFDReader` does: it marks
/// the file corrupt and reads on (gl-1950). So
///
/// - an IFD past the end, or claiming more entries than there is room for, has
///   none ([`TiffWalk::entries`]), and one reached twice has none the second
///   time (GHSA-53gf-vqf6-qvp8);
/// - an entry of an unknown type or an impossible count is skipped, and one
///   whose value is past the end holds nothing ([`TiffWalk::keep`]);
/// - the chain of IFDs after the first is not followed at all: nothing in it
///   is the primary image's, and TagLib# keeps what it read before damage there.
///
/// However the file is damaged, that reads three IFDs of at most 65,535
/// entries (IFD0, its Exif and its GPS one), each once, then one value a tag,
/// the texts [`comment::TEXT_LIMIT`] bytes together. A RAW or scanned TIFF runs
/// to hundreds of megabytes, which kamadak-exif would load whole.
///
/// `None` leaves the photo alone: a header TagLib# throws on, a read error, or
/// a file that got shorter than `len`.
fn primary_tiff<R: Read + Seek>(reader: &mut BufReader<R>, len: u64) -> Option<Vec<u8>> {
    let mut walk = TiffWalk {
        reader,
        position: 0,
        len,
        text_left: comment::TEXT_LIMIT as u64,
        little_endian: false,
        kept: Vec::new(),
    };
    let header = walk.read_at(0, 8)?;
    if header.len() < 8 || !tiff_header(&header) {
        return None;
    }
    walk.little_endian = header.starts_with(b"II");
    let ifd0_at = walk.load_u32(&header[4..]);
    let ifd0 = walk.entries(ifd0_at)?;
    walk.keep(exif::Context::Tiff, &ifd0)?;

    let mut seen = HashSet::from([ifd0_at]);
    let (mut exif_at, mut gps_at) = (None, None);
    for entry in ifd0.as_chunks::<12>().0 {
        let last = match exif::Tag(exif::Context::Tiff, walk.load_u16(entry)) {
            exif::Tag::ExifIFDPointer => &mut exif_at,
            exif::Tag::GPSInfoIFDPointer => &mut gps_at,
            _ => continue,
        };
        // TagLib# reads one LONG whatever the type and count say, and so
        // misses the IFD a big-endian SHORT points at.
        let at = if walk.load_u16(&entry[2..]) == 3 {
            walk.load_u16(&entry[8..]).into()
        } else {
            walk.load_u32(&entry[8..])
        };
        *last = seen.insert(at).then_some(at);
    }
    for (ctx, at) in [(exif::Context::Exif, exif_at), (exif::Context::Gps, gps_at)] {
        if let Some(at) = at {
            let entries = walk.entries(at)?;
            walk.keep(ctx, &entries)?;
        }
    }
    walk.compact()
}

/// One kept IFD entry: its tag, field type, count and value bytes, four or
/// more.
type KeptEntry = (exif::Tag, u16, u32, Vec<u8>);

/// The state of one [`primary_tiff`] walk.
struct TiffWalk<'a, R> {
    /// The TIFF.
    reader: &'a mut BufReader<R>,
    /// Where `reader` is, so a read near the last one can stay inside its
    /// buffer.
    position: u64,
    /// The TIFF's length, which every offset is checked against.
    len: u64,
    /// How many more bytes of text the walk may read.
    text_left: u64,
    /// The TIFF's byte order.
    little_endian: bool,
    /// The [`PRIMARY_TAGS`] entries found, at most one per tag.
    kept: Vec<KeptEntry>,
}

impl<R: Read + Seek> TiffWalk<'_, R> {
    /// Moves the reader to `offset`.
    fn seek_to(&mut self, offset: u64) -> Option<()> {
        let step = i64::try_from(offset).ok()? - i64::try_from(self.position).ok()?;
        self.reader.seek_relative(step).ok()?;
        self.position = offset;
        Some(())
    }

    /// The `size` bytes at `offset`, or those there are before the TIFF's end.
    /// `None` when they cannot be read.
    fn read_at(&mut self, offset: u64, size: u64) -> Option<Vec<u8>> {
        let size = size.min(self.len.saturating_sub(offset));
        self.seek_to(offset)?;
        let mut bytes = Vec::new();
        let read = self.reader.by_ref().take(size).read_to_end(&mut bytes);
        self.position += u64::try_from(read.ok()?).ok()?;
        (self.position == offset + size).then_some(bytes)
    }

    /// The text of up to `size` bytes at `offset`, up to its first NUL as
    /// TagLib# reads one (`ReadAsciiString`), or to the TIFF's end.
    fn read_text(&mut self, offset: u64, size: u64) -> Option<Vec<u8>> {
        let size = size.min(self.len.saturating_sub(offset));
        self.seek_to(offset)?;
        let mut text = Vec::new();
        let read = self.reader.by_ref().take(size).read_until(0, &mut text);
        let read = u64::try_from(read.ok()?).ok()?;
        self.position += read;
        (read == size || text.ends_with(b"\0")).then_some(text)
    }

    /// The `u16` at the start of `bytes`, in the TIFF's byte order.
    fn load_u16(&self, bytes: &[u8]) -> u16 {
        let bytes = [bytes[0], bytes[1]];
        if self.little_endian {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    }

    /// The `u32` at the start of `bytes`, in the TIFF's byte order.
    fn load_u32(&self, bytes: &[u8]) -> u32 {
        let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if self.little_endian {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    }

    /// The entries of the IFD at `offset`, 12 bytes each: none for an IFD past
    /// the end, or claiming more than there is room for (`IFDReader.ReadIFD`).
    fn entries(&mut self, offset: u32) -> Option<Vec<u8>> {
        // An offset of 0 is no IFD.
        if offset == 0 {
            return Some(Vec::new());
        }
        let at = u64::from(offset);
        let count = self.read_at(at, 2)?;
        if count.len() < 2 {
            return Some(Vec::new());
        }
        let size = 12 * u64::from(self.load_u16(&count));
        if at + 2 + size > self.len {
            return Some(Vec::new());
        }
        self.read_at(at + 2, size)
    }

    /// Keeps the [`PRIMARY_TAGS`] of an IFD's `entries`, each tag's last one
    /// but for those `IFDReader.CreateIFDEntry` skips: a FLOAT, an unknown
    /// type and a count over [`TAGLIB_COUNT_LIMIT`]. (TagLib# does count one of
    /// the first two whose value reads as an offset past the end. That is not
    /// copied, and shows only where the same tag came before with a value.)
    ///
    /// The last one counts with nothing to read too, its value being past the
    /// end. One cut short by the end differs: TagLib# reads a JPEG's text on
    /// into the next segment, and makes a number up of what it finds. Here the
    /// text stops and the number is none.
    fn keep(&mut self, ctx: exif::Context, entries: &[u8]) -> Option<()> {
        let mut last: Vec<(exif::Tag, u16, u32, [u8; 4])> = Vec::new();
        for entry in entries.as_chunks::<12>().0 {
            let tag = exif::Tag(ctx, self.load_u16(entry));
            let kind = self.load_u16(&entry[2..]);
            let count = self.load_u32(&entry[4..]);
            let skipped = kind == 11 || field_unit_len(kind) == 0 || count > TAGLIB_COUNT_LIMIT;
            if PRIMARY_TAGS.contains(&tag) && !skipped {
                last.retain(|(earlier, ..)| *earlier != tag);
                last.push((tag, kind, count, [entry[8], entry[9], entry[10], entry[11]]));
            }
        }
        for (tag, kind, count, inline) in last {
            let unit = field_unit_len(kind);
            let size = unit * u64::from(count);
            // Only a BYTE `XMLPacket` under the cap is read (`tags_from`).
            if tag == XMP_PACKET && (kind != 1 || size > comment::TEXT_LIMIT as u64) {
                continue;
            }
            // Of an array of numbers three at most are read, a position's.
            let wanted = size.min(if unit == 1 { self.text_left } else { 3 * unit });
            let at = u64::from(self.load_u32(&inline));
            let mut value = match kind {
                _ if size <= 4 => inline[..usize::try_from(size).ok()?].to_vec(),
                2 => self.read_text(at, wanted)?,
                _ => self.read_at(at, wanted)?,
            };
            let read = u64::try_from(value.len()).ok()?;
            if size > 0 && (read == 0 || unit > 1 && read < wanted) {
                continue;
            }
            if size > 4 && unit == 1 {
                self.text_left -= read;
            }
            if kind == 2
                && let Some(end) = value.iter().position(|byte| *byte == 0)
            {
                value.truncate(end);
            }
            let count = u32::try_from(value.len()).ok()? / u32::try_from(unit).ok()?;
            value.resize(value.len().max(4), 0);
            self.kept.push((tag, kind, count, value));
        }
        Some(())
    }

    /// The kept entries as a TIFF of their own, in the file's byte order:
    /// IFD0 holding the TIFF tags and pointers to an Exif and a GPS IFD
    /// holding theirs, then the out-of-line values.
    fn compact(self) -> Option<Vec<u8>> {
        let little_endian = self.little_endian;
        let (mut ifd0, mut exif, mut gps) = (Vec::new(), Vec::new(), Vec::new());
        for (tag, kind, count, value) in self.kept {
            let rows = match tag.0 {
                exif::Context::Tiff => &mut ifd0,
                exif::Context::Exif => &mut exif,
                exif::Context::Gps => &mut gps,
                // No Interop tag is read; one listed would need its own IFD.
                _ => return None,
            };
            rows.push((tag.1, kind, count, value));
        }

        let ifd_len = |rows: usize| 2 + 12 * rows + 4;
        let pointers = usize::from(!exif.is_empty()) + usize::from(!gps.is_empty());
        let exif_at = 8 + ifd_len(ifd0.len() + pointers);
        let gps_at = exif_at
            + if exif.is_empty() {
                0
            } else {
                ifd_len(exif.len())
            };
        let mut values_at = gps_at
            + if gps.is_empty() {
                0
            } else {
                ifd_len(gps.len())
            };
        let children = [
            (exif::Tag::ExifIFDPointer.1, &exif, exif_at),
            (exif::Tag::GPSInfoIFDPointer.1, &gps, gps_at),
        ];
        for (pointer, rows, at) in children {
            if !rows.is_empty() {
                let at = u32_bytes(little_endian, u32::try_from(at).ok()?);
                ifd0.push((pointer, TIFF_LONG, 1, at.to_vec()));
            }
        }

        let mut tiff = Vec::from(if little_endian {
            b"II\x2a\x00"
        } else {
            b"MM\x00\x2a"
        });
        tiff.extend_from_slice(&u32_bytes(little_endian, 8));
        let children = [exif, gps].into_iter().filter(|rows| !rows.is_empty());
        let directories: Vec<_> = std::iter::once(ifd0).chain(children).collect();
        for rows in &directories {
            tiff.extend_from_slice(&u16_bytes(little_endian, u16::try_from(rows.len()).ok()?));
            for (tag, kind, count, value) in rows {
                tiff.extend_from_slice(&u16_bytes(little_endian, *tag));
                tiff.extend_from_slice(&u16_bytes(little_endian, *kind));
                tiff.extend_from_slice(&u32_bytes(little_endian, *count));
                if value.len() <= 4 {
                    tiff.extend_from_slice(value);
                } else {
                    tiff.extend_from_slice(&u32_bytes(
                        little_endian,
                        u32::try_from(values_at).ok()?,
                    ));
                    values_at += value.len();
                }
            }
            tiff.extend_from_slice(&u32_bytes(little_endian, 0));
        }
        // The out-of-line values, in the order their offsets were handed out.
        for (.., value) in directories.iter().flatten() {
            if value.len() > 4 {
                tiff.extend_from_slice(value);
            }
        }
        Some(tiff)
    }
}

/// `value` in the byte order `little_endian` picks.
fn u16_bytes(little_endian: bool, value: u16) -> [u8; 2] {
    if little_endian {
        value.to_le_bytes()
    } else {
        value.to_be_bytes()
    }
}

/// `value` in the byte order `little_endian` picks.
fn u32_bytes(little_endian: bool, value: u32) -> [u8; 4] {
    if little_endian {
        value.to_le_bytes()
    } else {
        value.to_be_bytes()
    }
}

/// The size of one value of TIFF field type `kind`, 0 for an unknown type.
fn field_unit_len(kind: u16) -> u64 {
    match kind {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

/// Every primary-image tag [`tags_from`] reads. [`primary_tiff`] keeps only
/// these, so no other value is ever loaded.
const PRIMARY_TAGS: [exif::Tag; 26] = [
    exif::Tag::ImageWidth,
    exif::Tag::ImageLength,
    exif::Tag::Make,
    exif::Tag::Model,
    exif::Tag::Software,
    exif::Tag::Orientation,
    exif::Tag::ImageDescription,
    exif::Tag::DateTime,
    XP_TITLE,
    RATING,
    exif::Tag::ApertureValue,
    exif::Tag::ShutterSpeedValue,
    exif::Tag::ExposureTime,
    exif::Tag::FocalLength,
    exif::Tag::PhotographicSensitivity,
    exif::Tag::UserComment,
    exif::Tag::DateTimeOriginal,
    exif::Tag::PixelXDimension,
    exif::Tag::PixelYDimension,
    exif::Tag::GPSLatitude,
    exif::Tag::GPSLatitudeRef,
    exif::Tag::GPSLongitude,
    exif::Tag::GPSLongitudeRef,
    exif::Tag::GPSAltitude,
    exif::Tag::GPSAltitudeRef,
    XMP_PACKET,
];

/// The primary image's `tag`. Every lookup [`tags_from`] makes goes through
/// here, so a tag read without being listed in [`PRIMARY_TAGS`] (and so
/// missing from every photo) fails the tests.
fn primary(exif: &exif::Exif, tag: exif::Tag) -> Option<&exif::Field> {
    debug_assert!(
        PRIMARY_TAGS.contains(&tag),
        "{tag} is read but missing from PRIMARY_TAGS"
    );
    exif.get_field(tag, exif::In::PRIMARY)
}

/// Projects an [`exif::Exif`] onto [`ExifTags`]. Pure — the seam the mapping
/// tests drive with a synthetic in-memory image.
fn tags_from(exif: &exif::Exif) -> ExifTags {
    use exif::Tag;

    let rational = |tag: Tag| -> Option<f64> {
        match primary(exif, tag)?.value {
            exif::Value::Rational(ref v) => v.first().map(exif::Rational::to_f64),
            exif::Value::SRational(ref v) => v.first().map(exif::SRational::to_f64),
            _ => None,
        }
    };
    // Read the raw bytes, never `display_value()`: that renders an ASCII field
    // quoted with every non-ASCII byte escaped (`café` → `caf\xc3\xa9`), and
    // renders an unknown BYTE field as a comma-separated list of numbers.
    let text = |tag: Tag| -> Option<String> {
        let field = primary(exif, tag)?;
        let value = match &field.value {
            exif::Value::Ascii(parts) => {
                let bytes: Vec<u8> = parts.concat();
                String::from_utf8_lossy(&bytes).into_owned()
            }
            // The Windows XP* tags are BYTE arrays holding UTF-16LE.
            exif::Value::Byte(bytes) => utf16(bytes, true),
            exif::Value::Undefined(bytes, _) => String::from_utf8_lossy(bytes).into_owned(),
            _ => return None,
        };
        let value = value.trim_end_matches('\0').trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let integer = |tag: Tag| -> Option<i32> {
        primary(exif, tag)?
            .value
            .get_uint(0)
            .and_then(|v| i32::try_from(v).ok())
    };
    // `IFDStructure.GetLongValue`, which the sizes are read with: one SHORT
    // or one LONG.
    let long = |tag: Tag| -> Option<i32> {
        let value = &primary(exif, tag)?.value;
        let count = match value {
            exif::Value::Short(values) => values.len(),
            exif::Value::Long(values) => values.len(),
            _ => 0,
        };
        if count != 1 {
            return None;
        }
        i32::try_from(value.get_uint(0)?).ok()
    };

    ExifTags {
        exif: PhotoExif {
            aperture: rational(Tag::ApertureValue),
            shutter_speed: rational(Tag::ShutterSpeedValue),
            camera_make: text(Tag::Make),
            camera_model: text(Tag::Model),
            software: text(Tag::Software),
            orientation: integer(Tag::Orientation).and_then(orientation_from),
            exposure_time: rational(Tag::ExposureTime),
            focal_length: rational(Tag::FocalLength),
            latitude: gps_degrees(exif, Tag::GPSLatitude, Tag::GPSLatitudeRef, 'S'),
            longitude: gps_degrees(exif, Tag::GPSLongitude, Tag::GPSLongitudeRef, 'W'),
            altitude: gps_altitude(exif),
            iso_speed_rating: integer(Tag::PhotographicSensitivity),
        },
        comment: ifd_comment(exif),
        // XPTitle (0x9c9b) and Rating (0x4746) are Windows' TIFF extensions —
        // TagLib# surfaces both as ImageTag.Title/Rating, kamadak-exif has no
        // named constant for either.
        // Only a real title becomes the item name. Falling back to the
        // description here would set Name == Overview for every photo that
        // carries only a description.
        title: text(XP_TITLE),
        rating: integer(RATING).map(f64::from),
        date_taken: exif_datetime(exif),
        width: long(Tag::PixelXDimension),
        height: long(Tag::PixelYDimension),
        xmp: match primary(exif, XMP_PACKET).map(|field| &field.value) {
            Some(exif::Value::Byte(packet)) if packet.len() <= comment::TEXT_LIMIT => {
                Some(packet.clone())
            }
            _ => None,
        },
        kept_fields: Vec::new(),
        ifd0_size: (long(Tag::ImageWidth), long(Tag::ImageLength)),
        partial: false,
    }
}

/// TagLib#'s `IFDTag.Comment` (TagLibSharp 2.3.0, `IFDTag.cs:162-171`): the
/// Exif IFD's `UserComment` whenever TagLib reads that entry as one, even an
/// empty one, and only otherwise the `ImageDescription` up to its first NUL.
/// Neither is trimmed.
///
/// TagLib's reader (`IFDReader.cs:382-526`) makes a `UserCommentIFDEntry` only
/// of an entry with a count over 4 that its type branches do not take first:
/// UNDEFINED, SBYTE, FLOAT, DOUBLE or an unknown type. Any other `UserComment`
/// is no comment, and the description shows through.
fn ifd_comment(exif: &exif::Exif) -> Option<String> {
    // shortcut: of the types TagLib takes, only UNDEFINED is read here; no
    // writer is known to use SBYTE, FLOAT, DOUBLE or an unknown type for one.
    if let Some(exif::Value::Undefined(bytes, _)) =
        primary(exif, exif::Tag::UserComment).map(|field| &field.value)
        && bytes.len() > 4
    {
        return Some(user_comment(bytes, exif.little_endian()));
    }
    // kamadak-exif splits an ASCII value at each NUL.
    match &primary(exif, exif::Tag::ImageDescription)?.value {
        exif::Value::Ascii(parts) => parts
            .first()
            .map(|text| String::from_utf8_lossy(text).into_owned()),
        _ => None,
    }
}

/// An EXIF `UserComment`'s text, decoded as TagLib#'s `UserCommentIFDEntry`
/// does (`UserCommentIFDEntry.cs:108-168`), branch for branch.
///
/// The character sets differ where TagLib garbles the text (owner decision,
/// gl-1613); where its text is readable this one is the same, but for the
/// limit [`unicode_comment`] notes. TagLib reads `ASCII` and the all-zero code
/// as Latin-1, turning UTF-8 `café` into `cafÃ©`: this reads UTF-8 when the
/// text is valid UTF-8, else Latin-1. TagLib reads `UNICODE` as UTF-8, which
/// is what its own writer puts there, but ExifTool and Exiv2 write UTF-16 in
/// the EXIF block's byte order (`little_endian`), which TagLib cuts to one
/// letter or none: see [`unicode_comment`].
fn user_comment(bytes: &[u8], little_endian: bool) -> String {
    fn up_to_nul(text: &[u8]) -> &[u8] {
        text.split(|byte| *byte == 0).next().unwrap_or_default()
    }
    if let Some(text) = bytes.strip_prefix(b"ASCII\0\0\0") {
        return utf8_or_latin1(up_to_nul(text));
    }
    if let Some(text) = bytes.strip_prefix(b"UNICODE\0") {
        return unicode_comment(text, little_endian);
    }
    let whole = String::from_utf8_lossy(bytes);
    let trimmed = whole.trim();
    if trimmed.is_empty() || trimmed == "\0" {
        return String::new();
    }
    // The all-zero "undefined" code, and CanonZoomBrowser's zero byte followed
    // by seven bytes of junk.
    if let [0, _, _, _, _, _, _, _, text @ ..] = bytes {
        return utf8_or_latin1(up_to_nul(text));
    }
    // Any other code (JIS among them) is read as text, the code included,
    // except a corrupt `Unicode` one.
    String::from_utf8_lossy(up_to_nul(bytes.trim_prefix(b"Unicode\0"))).into_owned()
}

/// `bytes` as UTF-8 when they are valid UTF-8, else as Latin-1, the
/// ISO-8859-1 TagLib reads them as.
fn utf8_or_latin1(bytes: &[u8]) -> String {
    std::str::from_utf8(bytes).map_or_else(
        |_| bytes.iter().copied().map(char::from).collect(),
        str::to_owned,
    )
}

/// The text after a `UNICODE` code: UTF-16 after a byte-order mark; without
/// one, UTF-8 when it is valid UTF-8 and holds no NUL (TagLib#'s writer, read
/// as TagLib reads it); otherwise UTF-16 in the EXIF block's byte order, as
/// ExifTool and Exiv2 write it.
fn unicode_comment(bytes: &[u8], little_endian: bool) -> String {
    match bytes {
        [0xff, 0xfe, rest @ ..] => utf16(rest, true),
        [0xfe, 0xff, rest @ ..] => utf16(rest, false),
        // shortcut: the owner's rule (gl-1613) misreads UTF-16 whose every byte
        // is in 0x01-0x7F (Cyrillic or CJK with no ASCII character) as UTF-8,
        // and UTF-8 padded with a NUL as UTF-16; if such files turn up, weigh
        // the bytes as ExifTool's `Decompose` (`Charset.pm`) does.
        _ => match std::str::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => text.to_owned(),
            _ => utf16(bytes, little_endian),
        },
    }
}

/// Decodes UTF-16 text in the byte order `little_endian` picks, up to its
/// first NUL.
fn utf16(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .take_while(|unit| *unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// The Windows `XPTitle` TIFF tag (`0x9c9b`).
const XP_TITLE: exif::Tag = exif::Tag(exif::Context::Tiff, 0x9c9b);
/// The Windows `Rating` TIFF tag (`0x4746`), 0–5.
const RATING: exif::Tag = exif::Tag(exif::Context::Tiff, 0x4746);
/// The TIFF `XMLPacket` tag (700), a TIFF's XMP packet.
const XMP_PACKET: exif::Tag = exif::Tag(exif::Context::Tiff, 0x02bc);

/// The TIFF orientation value as an [`ImageOrientation`]. `0` (the "None" value
/// C# maps to `null`) and anything out of range yield `None`.
fn orientation_from(value: i32) -> Option<ImageOrientation> {
    Some(match value {
        1 => ImageOrientation::TopLeft,
        2 => ImageOrientation::TopRight,
        3 => ImageOrientation::BottomRight,
        4 => ImageOrientation::BottomLeft,
        5 => ImageOrientation::LeftTop,
        6 => ImageOrientation::RightTop,
        7 => ImageOrientation::RightBottom,
        8 => ImageOrientation::LeftBottom,
        _ => return None,
    })
}

/// A GPS coordinate as signed decimal degrees: EXIF stores it as a
/// degrees/minutes/seconds triple plus a hemisphere reference letter.
fn gps_degrees(
    exif: &exif::Exif,
    tag: exif::Tag,
    ref_tag: exif::Tag,
    negative_ref: char,
) -> Option<f64> {
    let field = primary(exif, tag)?;
    let exif::Value::Rational(ref dms) = field.value else {
        return None;
    };
    let [d, m, sec] = dms.get(..3)? else {
        return None;
    };
    let degrees = d.to_f64() + m.to_f64() / 60.0 + sec.to_f64() / 3600.0;
    let hemisphere = primary(exif, ref_tag).map(|f| f.display_value().to_string());
    let negative = hemisphere
        .as_deref()
        .is_some_and(|h| h.trim().starts_with(negative_ref));
    Some(if negative { -degrees } else { degrees })
}

/// GPS altitude in metres; `GPSAltitudeRef == 1` means below sea level.
fn gps_altitude(exif: &exif::Exif) -> Option<f64> {
    let field = primary(exif, exif::Tag::GPSAltitude)?;
    let exif::Value::Rational(ref v) = field.value else {
        return None;
    };
    let metres = v.first()?.to_f64();
    let below =
        primary(exif, exif::Tag::GPSAltitudeRef).and_then(|f| f.value.get_uint(0)) == Some(1);
    Some(if below { -metres } else { metres })
}

/// The date the photo was taken: `DateTimeOriginal`, else `DateTime`. EXIF
/// stores local time with no zone, which C# also treats as local — Ferrofin
/// stamps it as UTC so the value round-trips unchanged.
fn exif_datetime(exif: &exif::Exif) -> Option<DateTime<Utc>> {
    for tag in [exif::Tag::DateTimeOriginal, exif::Tag::DateTime] {
        let Some(field) = primary(exif, tag) else {
            continue;
        };
        let raw = field.display_value().to_string();
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw.trim(), "%Y-%m-%d %H:%M:%S") {
            return Utc.from_utc_datetime(&naive).into();
        }
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw.trim(), "%Y:%m:%d %H:%M:%S") {
            return Utc.from_utc_datetime(&naive).into();
        }
    }
    None
}

/// Writes the read tags onto the item, in the order C# `FetchAsync` does.
///
/// Every assignment is unconditional except the title, which C# skips for a
/// locked `Name`, and the dimensions, which are only taken when the tags carry
/// positive ones. C# assigns the aperture and shutter speed only from a
/// one-value RATIONAL entry and keeps them otherwise; here they come from any
/// rational (gl-1984) and are `None` without one, which the scan does not take
/// as cleared.
/// Unconditional means a photo whose rating or comment tag was REMOVED has the
/// field cleared on the next refresh — the file is the only source of truth
/// for a photo, and upstream assigns both straight from the tag. It runs for
/// every file TagLib would open, one with no EXIF included; a file it would
/// fail to open never reaches here and keeps whatever it had.
///
/// A file read partly (see `read_exif`) gets what C# had assigned when it
/// threw at the size: the camera make and model, and the aperture and shutter
/// speed only where the file holds them (`PhotoProvider.cs:77-85` assigns
/// those inside an `is RationalIFDEntry` check).
fn apply_exif(item: &mut PhotoItem, tags: &ExifTags) {
    item.kept_fields.clone_from(&tags.kept_fields);
    if tags.partial {
        item.exif_partly_read = true;
        item.exif.aperture = tags.exif.aperture.or(item.exif.aperture);
        item.exif.shutter_speed = tags.exif.shutter_speed.or(item.exif.shutter_speed);
        item.exif.camera_make.clone_from(&tags.exif.camera_make);
        item.exif.camera_model.clone_from(&tags.exif.camera_model);
        return;
    }
    item.exif_was_read = true;
    item.exif = tags.exif.clone();
    if let Some(width) = tags.width.filter(|w| *w > 0) {
        item.width = width;
    }
    if let Some(height) = tags.height.filter(|h| *h > 0) {
        item.height = height;
    }
    item.community_rating = tags.rating;
    item.overview.clone_from(&tags.comment);
    if let Some(title) = tags.title.as_deref().filter(|t| !t.trim().is_empty())
        && !item.name_locked
    {
        item.name = Some(title.to_owned());
    }
    if let Some(taken) = tags.date_taken {
        item.date_taken = Some(taken);
        item.production_year = Some(taken.year());
    }
}

#[cfg(test)]
mod tests {
    //! Round-trip cases transliterated from `PhotoProvider.cs`: a zero-width
    //! photo is backfilled from the processor; a photo with positive stored
    //! dimensions is left alone; the primary image path is always set; the EXIF
    //! extension gate accepts the seven photo types and excludes everything
    //! else; and the reported update type is `ImageUpdate`.
    use super::*;
    use async_trait::async_trait;
    use chrono::TimeZone;
    use ferrofin_model::drawing::{ImageDimensions, ImageFormat};
    use ferrofin_traits::drawing::ProcessedImage;
    use ferrofin_traits::options::{ImageCollageOptions, ImageProcessingOptions};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An [`ImageProcessor`] that reports a fixed size for
    /// `get_item_image_dimensions`, counts probe calls, and can be told to fail
    /// with a given [`ServiceError`] (to exercise the swallow-vs-propagate
    /// branches). Every other trait method is an unused stub.
    struct FakeProcessor {
        size: ImageDimensions,
        calls: AtomicUsize,
        error: Option<fn() -> ServiceError>,
    }

    impl FakeProcessor {
        fn reporting(width: i32, height: i32) -> Self {
            Self {
                size: ImageDimensions::new(width, height),
                calls: AtomicUsize::new(0),
                error: None,
            }
        }

        fn failing(error: fn() -> ServiceError) -> Self {
            Self {
                size: ImageDimensions::default(),
                calls: AtomicUsize::new(0),
                error: Some(error),
            }
        }
    }

    #[async_trait]
    impl ImageProcessor for FakeProcessor {
        fn supported_input_formats(&self) -> Vec<String> {
            vec![]
        }
        fn supports_image_collage_creation(&self) -> bool {
            false
        }
        fn supported_image_output_formats(&self) -> Vec<ImageFormat> {
            vec![]
        }
        async fn get_image_dimensions(&self, _path: &str) -> Result<ImageDimensions, ServiceError> {
            Ok(self.size)
        }
        async fn get_item_image_dimensions(
            &self,
            _item_id: Uuid,
            _info: &ItemImageInfo,
        ) -> Result<ImageDimensions, ServiceError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.error {
                Some(make) => Err(make()),
                None => Ok(self.size),
            }
        }
        async fn get_image_blur_hash(&self, _path: &str) -> Result<String, ServiceError> {
            Ok(String::new())
        }
        async fn get_image_blur_hash_sized(
            &self,
            _path: &str,
            _image_dimensions: ImageDimensions,
        ) -> Result<String, ServiceError> {
            Ok(String::new())
        }
        async fn get_image_cache_tag(
            &self,
            _item_path: Option<&str>,
            _image: &ItemImageInfo,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn get_image_cache_tag_for_path(
            &self,
            _base_item_path: &str,
            _image_date_modified: DateTime<Utc>,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn process_image(
            &self,
            _options: &ImageProcessingOptions,
        ) -> Result<ProcessedImage, ServiceError> {
            Ok(ProcessedImage {
                path: String::new(),
                mime_type: None,
                date_modified: Utc::now(),
            })
        }
        async fn create_image_collage(
            &self,
            _options: &ImageCollageOptions,
            _library_name: Option<&str>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).single().expect("ts")
    }

    #[tokio::test]
    async fn zero_width_photo_gets_dims_from_processor() {
        let processor = Arc::new(FakeProcessor::reporting(4032, 3024));
        let provider = PhotoProvider::new(processor.clone());
        let mut item = PhotoItem {
            path: "/photos/beach.jpg".into(),
            width: 0,
            height: 0,
            ..Default::default()
        };

        let update = provider.fetch(&mut item).await.expect("fetch");

        assert_eq!(update, ItemUpdateType::ImageUpdate);
        assert_eq!(item.width, 4032);
        assert_eq!(item.height, 3024);
        // Primary image path was set.
        assert_eq!(
            item.image_info(ImageType::Primary).map(|i| i.path.as_str()),
            Some("/photos/beach.jpg")
        );
        assert_eq!(processor.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn positive_dims_are_left_alone_and_not_probed() {
        let processor = Arc::new(FakeProcessor::reporting(4032, 3024));
        let provider = PhotoProvider::new(processor.clone());
        let mut item = PhotoItem {
            path: "/photos/known.jpg".into(),
            width: 800,
            height: 600,
            ..Default::default()
        };

        provider.fetch(&mut item).await.expect("fetch");

        assert_eq!(item.width, 800);
        assert_eq!(item.height, 600);
        // No probe when both dimensions are already positive.
        assert_eq!(processor.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn non_positive_probe_result_leaves_dims_unchanged() {
        // Processor reports 0x0 → no positive dims to write back.
        let processor = Arc::new(FakeProcessor::reporting(0, 0));
        let provider = PhotoProvider::new(processor);
        let mut item = PhotoItem {
            path: "/photos/x.jpg".into(),
            width: 0,
            height: 0,
            ..Default::default()
        };

        provider.fetch(&mut item).await.expect("fetch");

        assert_eq!(item.width, 0);
        assert_eq!(item.height, 0);
    }

    #[tokio::test]
    async fn unsupported_format_probe_error_is_swallowed() {
        // ArgumentException analogue → swallowed, dims untouched, Ok returned.
        let processor = Arc::new(FakeProcessor::failing(|| {
            ServiceError::invalid_input("format not supported")
        }));
        let provider = PhotoProvider::new(processor);
        let mut item = PhotoItem {
            path: "/photos/weird.jpg".into(),
            width: 0,
            height: 0,
            ..Default::default()
        };

        let update = provider.fetch(&mut item).await.expect("fetch swallows");
        assert_eq!(update, ItemUpdateType::ImageUpdate);
        assert_eq!(item.width, 0);
    }

    #[tokio::test]
    async fn other_probe_error_propagates() {
        let processor = Arc::new(FakeProcessor::failing(|| ServiceError::backend("io")));
        let provider = PhotoProvider::new(processor);
        let mut item = PhotoItem {
            path: "/photos/broken.jpg".into(),
            width: 0,
            height: 0,
            ..Default::default()
        };

        let result = provider.fetch(&mut item).await;
        assert!(result.is_err());
    }

    #[test]
    fn ext_gate_accepts_photos_excludes_non_photos() {
        // The seven included extensions, case-insensitively.
        for path in [
            "/a/b.jpg",
            "/a/b.JPEG",
            "photo.png",
            "scan.tiff",
            "raw.CR2",
            "modern.webp",
            "next.avif",
        ] {
            assert!(is_exif_candidate(path), "should accept {path}");
        }
        // Everything else is excluded — including videos, docs, extensionless.
        for path in [
            "/a/movie.mp4",
            "song.mp3",
            "readme.txt",
            "archive.gif",
            "vector.svg",
            "/no/extension",
        ] {
            assert!(!is_exif_candidate(path), "should exclude {path}");
        }
    }

    #[test]
    fn name_is_embedded_information() {
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(1, 1)));
        assert_eq!(provider.name(), "Embedded Information");
    }

    /// A file on disk whose last write time is `modified`.
    fn file_modified_at(dir: &tempfile::TempDir, modified: DateTime<Utc>) -> String {
        // `.gif` stays out of the EXIF branch: these tests are about the image row.
        let path = write_temp(dir, "photo.gif", b"GIF89a");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open")
            .set_modified(modified.into())
            .expect("set mtime");
        path
    }

    #[tokio::test]
    async fn fetch_dates_a_new_primary_image_by_the_files_last_write_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let modified = ts(1_700_000_000);
        let path = file_modified_at(&dir, modified);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(10, 20)));
        let mut item = PhotoItem {
            path: path.clone(),
            ..Default::default()
        };

        provider.fetch(&mut item).await.expect("fetch");

        let image = item.image_info(ImageType::Primary).expect("primary");
        assert_eq!(image.path, path);
        assert_eq!(image.date_modified, modified);
        assert_eq!((image.width, image.height), (0, 0));
    }

    /// `BaseItem.SetImagePath`: "reset these values". The blurhash is not one
    /// of them: it stands until the image pass measures the file.
    #[tokio::test]
    async fn fetch_resets_the_size_of_an_existing_primary_image() {
        let dir = tempfile::tempdir().expect("tempdir");
        let modified = ts(1_700_000_000);
        let path = file_modified_at(&dir, modified);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(10, 20)));
        let mut item = PhotoItem {
            path: path.clone(),
            images: vec![ItemImageInfo {
                path: "/moved/from/here.gif".to_owned(),
                image_type: ImageType::Primary,
                date_modified: ts(1_000),
                width: 6000,
                height: 4000,
                blur_hash: Some("stale".to_owned()),
            }],
            ..Default::default()
        };

        provider.fetch(&mut item).await.expect("fetch");

        let [image] = item.images.as_slice() else {
            panic!(
                "the existing row is updated, not added to: {:?}",
                item.images
            );
        };
        assert_eq!(image.path, path);
        assert_eq!(image.date_modified, modified);
        assert_eq!((image.width, image.height), (0, 0));
        assert_eq!(image.blur_hash.as_deref(), Some("stale"));
    }

    /// A minimal but real JPEG carrying an EXIF APP1 segment built from
    /// `entries` — `(tag, type, count, value-or-offset)` little-endian IFD0
    /// rows plus the raw bytes any of them point at — and a 1x1 frame header.
    ///
    /// Hand-assembled rather than pulled from a fixture file so the expected
    /// values are visible in the test and no binary lands in the repo.
    fn jpeg_with_exif(
        entries: &[(u16, u16, u32, [u8; 4])],
        extra: &[u8],
        extra_base: u32,
    ) -> Vec<u8> {
        let tiff = raw_tiff(entries, 0, extra);
        assert_eq!(
            tiff.len() - extra.len(),
            usize::try_from(extra_base).unwrap(),
            "extra_base must be where the out-of-line bytes actually start"
        );

        let mut app1 = Vec::from(b"Exif\x00\x00".as_slice());
        app1.extend_from_slice(&tiff);

        let mut jpeg = Vec::from(b"\xff\xd8".as_slice()); // SOI
        jpeg.extend_from_slice(b"\xff\xe1");
        jpeg.extend_from_slice(&u16::try_from(app1.len() + 2).unwrap().to_be_bytes());
        jpeg.extend_from_slice(&app1);
        jpeg.extend_from_slice(SOF_1X1);
        jpeg.extend_from_slice(EOI);
        jpeg
    }

    /// Writes `bytes` to a temp file with `name` and returns the path.
    fn write_temp(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("write");
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn fetch_reads_camera_make_model_and_orientation_from_a_real_file() {
        // IFD0 with Make ("ACME\0", 5 ASCII bytes, out of line), Model ("X1\0"
        // inline) and Orientation = 6 (RightTop).
        let entries = [
            (0x010f, 2u16, 5u32, 50u32.to_le_bytes()), // Make -> offset 50
            (0x0110, 2, 3, *b"X1\0\0"),                // Model, inline
            (0x0112, 3, 1, 6u32.to_le_bytes()),        // Orientation = 6
        ];
        let jpeg = jpeg_with_exif(&entries, b"ACME\0", 50);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, "photo.jpg", &jpeg);

        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path: path.clone(),
            width: 100,
            height: 100,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");

        assert_eq!(item.exif.camera_make.as_deref(), Some("ACME"));
        assert_eq!(item.exif.camera_model.as_deref(), Some("X1"));
        assert_eq!(item.exif.orientation, Some(ImageOrientation::RightTop));
        // The Primary image path is still set, as before.
        assert_eq!(
            item.image_info(ImageType::Primary).map(|i| i.path.as_str()),
            Some(path.as_str())
        );
    }

    #[tokio::test]
    async fn a_file_without_exif_leaves_every_field_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        // SOI and nothing else: TagLib throws, so the photo is left alone.
        let path = write_temp(&dir, "empty.jpg", b"\xff\xd8");
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(4, 3)));
        let mut item = PhotoItem {
            path,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(!item.exif_was_read);
        assert_eq!(item.exif, PhotoExif::default());
        // The always-on dimension backfill still runs.
        assert_eq!((item.width, item.height), (4, 3));
    }

    #[tokio::test]
    async fn a_non_candidate_extension_is_never_opened_for_exif() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A real EXIF payload, but under an extension the gate excludes.
        let entries = [(0x010f, 2u16, 5u32, 26u32.to_le_bytes())];
        let jpeg = jpeg_with_exif(&entries, b"ACME\0", 26);
        let path = write_temp(&dir, "photo.heic", &jpeg);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(1, 1)));
        let mut item = PhotoItem {
            path,
            width: 1,
            height: 1,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert_eq!(item.exif.camera_make, None);
    }

    #[tokio::test]
    async fn text_fields_decode_utf8_and_utf16_rather_than_debug_rendering() {
        // Two real hazards: an ASCII field holding UTF-8 bytes (`display_value`
        // escapes them), and the Windows XPTitle BYTE array holding UTF-16LE
        // (`display_value` renders it as a list of numbers).
        let make = "café".as_bytes();
        let xp_title: Vec<u8> = "Sunset"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .chain([0, 0])
            .collect();
        let entries = [
            (0x010f, 2u16, u32::try_from(make.len()).unwrap(), 0u32),
            (0x9c9b, 1, u32::try_from(xp_title.len()).unwrap(), 0),
        ];
        let base = 8 + 2 + entries.len() * 12 + 4;
        let mut extra = Vec::new();
        extra.extend_from_slice(make);
        let xp_offset = base + extra.len();
        extra.extend_from_slice(&xp_title);
        let entries = [
            (
                0x010f,
                2u16,
                u32::try_from(make.len()).unwrap(),
                u32::try_from(base).unwrap().to_le_bytes(),
            ),
            (
                0x9c9b,
                1,
                u32::try_from(xp_title.len()).unwrap(),
                u32::try_from(xp_offset).unwrap().to_le_bytes(),
            ),
        ];
        let jpeg = jpeg_with_exif(&entries, &extra, u32::try_from(base).unwrap());

        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, "photo.jpg", &jpeg);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 1,
            height: 1,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");

        assert_eq!(
            item.exif.camera_make.as_deref(),
            Some("café"),
            "a UTF-8 ASCII field must not come back escaped"
        );
        assert_eq!(
            item.name.as_deref(),
            Some("Sunset"),
            "XPTitle is UTF-16LE, not a list of byte values"
        );
    }

    #[tokio::test]
    async fn a_description_only_photo_keeps_its_filename_derived_name() {
        // ImageDescription is a comment, not a title: it must fill Overview
        // without overwriting the name.
        let description = b"On the pier";
        let entries = [(
            0x010e,
            2u16,
            u32::try_from(description.len()).unwrap(),
            50u32.to_le_bytes(),
        )];
        let jpeg = jpeg_with_exif(&entries, description, 26);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, "photo.jpg", &jpeg);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 1,
            height: 1,
            name: Some("DSC_0001".into()),
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert_eq!(item.name.as_deref(), Some("DSC_0001"));
    }

    #[test]
    fn orientation_zero_and_out_of_range_are_none() {
        // C# maps TagLib's `ImageOrientation.None` to a null Orientation.
        assert_eq!(orientation_from(0), None);
        assert_eq!(orientation_from(9), None);
        assert_eq!(orientation_from(1), Some(ImageOrientation::TopLeft));
        assert_eq!(orientation_from(8), Some(ImageOrientation::LeftBottom));
    }

    #[test]
    fn apply_exif_writes_title_rating_comment_and_date() {
        let tags = ExifTags {
            title: Some("Sunset".into()),
            comment: Some("On the pier".into()),
            rating: Some(4.0),
            date_taken: Some(ts(1_600_000_000)),
            width: Some(4032),
            height: Some(3024),
            ..ExifTags::default()
        };
        let mut item = PhotoItem::default();
        apply_exif(&mut item, &tags);
        assert_eq!(item.name.as_deref(), Some("Sunset"));
        assert_eq!(item.overview.as_deref(), Some("On the pier"));
        assert_eq!(item.community_rating, Some(4.0));
        assert_eq!(item.date_taken, Some(ts(1_600_000_000)));
        assert_eq!(item.production_year, Some(2020));
        assert_eq!((item.width, item.height), (4032, 3024));
    }

    #[test]
    fn a_locked_name_keeps_its_value() {
        // C# skips the EXIF title when MetadataField.Name is locked.
        let tags = ExifTags {
            title: Some("Sunset".into()),
            ..ExifTags::default()
        };
        let mut item = PhotoItem {
            name: Some("Curated name".into()),
            name_locked: true,
            ..Default::default()
        };
        apply_exif(&mut item, &tags);
        assert_eq!(item.name.as_deref(), Some("Curated name"));
    }

    #[test]
    fn zero_dimensions_in_the_tags_do_not_overwrite_known_ones() {
        let tags = ExifTags {
            width: Some(0),
            height: Some(0),
            ..ExifTags::default()
        };
        let mut item = PhotoItem {
            width: 800,
            height: 600,
            ..Default::default()
        };
        apply_exif(&mut item, &tags);
        assert_eq!((item.width, item.height), (800, 600));
    }

    /// One IFD row for [`tiff_file`]: tag, type, count and the value's bytes,
    /// placed out of line when over four bytes, as TIFF does.
    type Row = (u16, u16, u32, Vec<u8>);

    /// A TIFF laid out the way libtiff and ffmpeg write one: the header, then
    /// `image` bytes of pixel data, then the values and IFDs, so IFD0 comes
    /// last. IFD0 holds `ifd0` plus pointers to an Exif IFD (`exif`, which
    /// points on to an Interop IFD) and a GPS IFD (`gps`); IFD1 holds `ifd1`.
    fn tiff_file(
        little_endian: bool,
        image: usize,
        ifd0: &[Row],
        exif: &[Row],
        gps: &[Row],
        ifd1: &[Row],
    ) -> Vec<u8> {
        let pointer = |tag: u16, at: u32| (tag, 4, 1, u32_bytes(little_endian, at).to_vec());
        let mut file = Vec::from(if little_endian {
            b"II\x2a\x00"
        } else {
            b"MM\x00\x2a"
        });
        file.extend_from_slice(&[0; 4]); // IFD0's offset, patched below
        file.resize(file.len() + image, 0x5a);

        let interop = append_ifd(
            &mut file,
            little_endian,
            &[(0x0001, 2, 4, b"R98\0".to_vec())],
            0,
        );
        let exif = [exif, &[pointer(0xa005, interop)]].concat();
        let exif = append_ifd(&mut file, little_endian, &exif, 0);
        let gps = append_ifd(&mut file, little_endian, gps, 0);
        let ifd1 = append_ifd(&mut file, little_endian, ifd1, 0);
        let ifd0 = [ifd0, &[pointer(0x8769, exif), pointer(0x8825, gps)]].concat();
        let ifd0 = append_ifd(&mut file, little_endian, &ifd0, ifd1);
        file[4..8].copy_from_slice(&u32_bytes(little_endian, ifd0));
        file
    }

    /// Appends `rows`' out-of-line values and then their IFD, chained to
    /// `next`, and returns the IFD's offset.
    fn append_ifd(file: &mut Vec<u8>, little_endian: bool, rows: &[Row], next: u32) -> u32 {
        let mut fields = Vec::new();
        for (tag, kind, count, value) in rows {
            let inline = if value.len() <= 4 {
                let mut inline = value.clone();
                inline.resize(4, 0);
                inline
            } else {
                let at = u32::try_from(file.len()).unwrap();
                file.extend_from_slice(value);
                u32_bytes(little_endian, at).to_vec()
            };
            fields.extend_from_slice(&u16_bytes(little_endian, *tag));
            fields.extend_from_slice(&u16_bytes(little_endian, *kind));
            fields.extend_from_slice(&u32_bytes(little_endian, *count));
            fields.extend_from_slice(&inline);
        }
        let at = u32::try_from(file.len()).unwrap();
        file.extend_from_slice(&u16_bytes(
            little_endian,
            u16::try_from(rows.len()).unwrap(),
        ));
        file.extend_from_slice(&fields);
        file.extend_from_slice(&u32_bytes(little_endian, next));
        at
    }

    /// RATIONAL (or SRATIONAL) values in the file's byte order.
    fn rationals(little_endian: bool, values: &[(u32, u32)]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|&(n, d)| [u32_bytes(little_endian, n), u32_bytes(little_endian, d)])
            .flatten()
            .collect()
    }

    /// A camera file carrying every tag [`tags_from`] reads, beside the bulky
    /// ones it does not (an ICC profile, Photoshop's layers, a maker note,
    /// strip offsets) and an IFD1 thumbnail with its own make, after `image`
    /// bytes of pixel data.
    fn camera_tiff(little_endian: bool, image: usize) -> Vec<u8> {
        let short = |v: u16| u16_bytes(little_endian, v).to_vec();
        let long = |v: u32| u32_bytes(little_endian, v).to_vec();
        let xp_title: Vec<u8> = "Harbour"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        let ifd0: Vec<Row> = vec![
            (0x0100, 3, 1, short(6000)),         // ImageWidth, a SHORT
            (0x0101, 4, 1, long(4000)),          // ImageLength, a LONG
            (0x010f, 2, 6, b"Wrong\0".to_vec()), // a duplicate: the last Make wins
            (0x010f, 2, 6, b"Canon\0".to_vec()),
            (0x0110, 2, 13, b"Canon EOS R5\0".to_vec()),
            (0x0111, 4, 64, vec![0x11; 256]), // StripOffsets, not read
            (0x0112, 3, 1, short(6)),
            (0x010e, 2, 14, b"A description\0".to_vec()),
            (0x0131, 2, 15, b"Firmware 1.8.1\0".to_vec()),
            (0x0132, 2, 20, b"2024:05:06 07:08:09\0".to_vec()),
            (0x4746, 3, 1, short(4)),
            (0x8773, 7, 200_000, vec![0x22; 200_000]), // ICC profile, not read
            (0x935c, 7, 2 << 20, vec![0x44; 2 << 20]), // Photoshop layers, not read
            (0x9c9b, 1, u32::try_from(xp_title.len()).unwrap(), xp_title),
        ];
        let exif: Vec<Row> = vec![
            (0x829a, 5, 1, rationals(little_endian, &[(1, 250)])),
            (0x8827, 3, 1, short(100)), // a duplicate: the last ISO wins
            (0x8827, 3, 1, short(400)),
            (0x9003, 2, 20, b"2023:01:02 03:04:05\0".to_vec()),
            (0x9201, 10, 1, rationals(little_endian, &[(8, 1)])),
            (0x9202, 5, 1, rationals(little_endian, &[(4, 1)])),
            (0x920a, 5, 1, rationals(little_endian, &[(50, 1)])),
            (0x927c, 7, 100_000, vec![0x33; 100_000]), // MakerNote, not read
            (0x9286, 7, 13, b"ASCII\0\0\0Hello".to_vec()),
            (0xa002, 4, 1, long(8192)),
            (0xa003, 4, 1, long(5464)),
        ];
        let gps: Vec<Row> = vec![
            (0x0001, 2, 2, b"S\0".to_vec()),
            (
                0x0002,
                5,
                3,
                rationals(little_endian, &[(33, 1), (52, 1), (12, 1)]),
            ),
            (0x0003, 2, 2, b"W\0".to_vec()),
            (
                0x0004,
                5,
                3,
                rationals(little_endian, &[(151, 1), (12, 1), (36, 1)]),
            ),
            (0x0005, 1, 1, vec![1]),
            (0x0006, 5, 1, rationals(little_endian, &[(12, 1)])),
        ];
        let ifd1: Vec<Row> = vec![(0x010f, 2, 6, b"Thumb\0".to_vec()), (0x0201, 4, 1, long(8))];
        tiff_file(little_endian, image, &ifd0, &exif, &gps, &ifd1)
    }

    /// The tags kamadak-exif's own reader finds when it loads the whole file:
    /// what the walk must reproduce of an undamaged one.
    fn whole_file_tags(file: &[u8]) -> ExifTags {
        let exif = exif::Reader::new().read_from_container(&mut Cursor::new(file));
        tags_from(&exif.expect("an undamaged file"))
    }

    /// A reader that counts the bytes read from it.
    struct Metered<'a> {
        inner: Cursor<&'a [u8]>,
        read: usize,
    }

    impl<'a> Metered<'a> {
        fn over(file: &'a [u8]) -> BufReader<Self> {
            let inner = Cursor::new(file);
            BufReader::new(Self { inner, read: 0 })
        }
    }

    impl Read for Metered<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let read = self.inner.read(buf)?;
            self.read += read;
            Ok(read)
        }
    }

    impl Seek for Metered<'_> {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    /// [`exif_tags`] over `file`, with the number of bytes it read.
    pub(super) fn streamed_tags(file: &[u8]) -> (Option<ExifTags>, usize) {
        let mut reader = Metered::over(file);
        let tags = exif_tags(&mut reader, u64::try_from(file.len()).unwrap());
        (tags, reader.get_ref().read)
    }

    #[test]
    fn a_tiff_is_read_through_its_ifds_not_loaded_whole() {
        // gl-1276: a 10 MiB TIFF with IFD0 after the pixel data, as libtiff
        // writes it, read for a few kilobytes of tags.
        let file = camera_tiff(true, 8 << 20);
        let (tags, read) = streamed_tags(&file);

        let tags = tags.expect("a readable TIFF");
        assert_eq!(tags, whole_file_tags(&file));
        assert_eq!(tags.exif.camera_make.as_deref(), Some("Canon"));
        assert_eq!(tags.exif.camera_model.as_deref(), Some("Canon EOS R5"));
        assert_eq!(tags.exif.exposure_time, Some(1.0 / 250.0));
        assert_eq!(tags.exif.iso_speed_rating, Some(400));
        assert_eq!(tags.exif.altitude, Some(-12.0));
        assert!(tags.exif.latitude.is_some_and(|lat| lat < 0.0));
        assert_eq!(tags.title.as_deref(), Some("Harbour"));
        assert_eq!(tags.comment.as_deref(), Some("Hello"));
        assert_eq!(tags.rating, Some(4.0));
        assert_eq!((tags.width, tags.height), (Some(8192), Some(5464)));
        assert_eq!(tags.ifd0_size, (Some(6000), Some(4000)));
        // The IFDs and the values read (in 8 KiB buffer fills, about 64 KiB),
        // not the pixel data, the 2 MiB of layers, the ICC profile or the
        // maker note.
        assert!(read < 128 << 10, "read {read} of {} bytes", file.len());
    }

    /// A big-endian TIFF whose Exif pointer is a SHORT, which kamadak-exif
    /// follows like a LONG: header, IFD0 at 8, the Exif IFD at 26 holding
    /// ExposureTime 1/250 at 44.
    const SHORT_EXIF_POINTER: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\
        \x00\x01\x87\x69\x00\x03\x00\x00\x00\x01\x00\x1a\x00\x00\x00\x00\x00\x00\
        \x00\x01\x82\x9a\x00\x05\x00\x00\x00\x01\x00\x00\x00\x2c\x00\x00\x00\x00\
        \x00\x00\x00\x01\x00\x00\x00\xfa";

    /// IFD0 points at two Exif IFDs, holding ISO 100 and then ISO 400.
    const TWO_EXIF_IFDS: &[u8] = b"MM\x00\x2a\x00\x00\x00\x08\
        \x00\x02\x87\x69\x00\x04\x00\x00\x00\x01\x00\x00\x00\x26\
        \x87\x69\x00\x04\x00\x00\x00\x01\x00\x00\x00\x38\x00\x00\x00\x00\
        \x00\x01\x88\x27\x00\x03\x00\x00\x00\x01\x00\x64\x00\x00\x00\x00\x00\x00\
        \x00\x01\x88\x27\x00\x03\x00\x00\x00\x01\x01\x90\x00\x00\x00\x00\x00\x00";

    /// IFD0's Exif IFD holds ISO 400; IFD1 (a thumbnail) has an Exif IFD of
    /// its own holding ISO 100, which is not the primary image's.
    const EXIF_IFD_UNDER_IFD1: &[u8] = b"II\x2a\x00\x08\x00\x00\x00\
        \x01\x00\x69\x87\x04\x00\x01\x00\x00\x00\x1a\x00\x00\x00\x2c\x00\x00\x00\
        \x01\x00\x27\x88\x03\x00\x01\x00\x00\x00\x90\x01\x00\x00\x00\x00\x00\x00\
        \x01\x00\x69\x87\x04\x00\x01\x00\x00\x00\x3e\x00\x00\x00\x00\x00\x00\x00\
        \x01\x00\x27\x88\x03\x00\x01\x00\x00\x00\x64\x00\x00\x00\x00\x00\x00\x00";

    /// The little-endian start of a TIFF whose IFD0 holds Make "AB" inline,
    /// up to IFD0's next-IFD offset.
    const MAKE_AB: &[u8] =
        b"II\x2a\x00\x08\x00\x00\x00\x01\x00\x0f\x01\x02\x00\x03\x00\x00\x00AB\x00\x00";

    /// Nine chained IFDs, one more than kamadak-exif reads, IFD0 holding
    /// Make "AB".
    fn nine_ifds() -> Vec<u8> {
        let mut file = MAKE_AB.to_vec();
        for _ in 1..9 {
            // The next IFD starts straight after this offset: no entries.
            let next = u32::try_from(file.len() + 4).unwrap();
            file.extend_from_slice(&next.to_le_bytes());
            file.extend_from_slice(&[0, 0]);
        }
        file.extend_from_slice(&0u32.to_le_bytes());
        file
    }

    #[rstest::rstest]
    #[case::little_endian_camera_file(camera_tiff(true, 4096))]
    #[case::big_endian_camera_file(camera_tiff(false, 4096))]
    #[case::exif_pointer_typed_short(SHORT_EXIF_POINTER.to_vec())]
    #[case::two_exif_ifds(TWO_EXIF_IFDS.to_vec())]
    #[case::exif_ifd_under_ifd1(EXIF_IFD_UNDER_IFD1.to_vec())]
    // Make of a type the parser does not know, Model with no characters.
    #[case::read_tags_of_odd_types(tiff_file(
        true,
        0,
        &[
            (0x010f, 13, 5, vec![1, 2, 3, 4]),
            (0x0110, 2, 0, Vec::new()),
            (0x0131, 2, 3, b"V1\0".to_vec()),
        ],
        &[],
        &[],
        &[],
    ))]
    #[case::a_byte_xmp_packet(tiff_with_xmp(1, "xmp"))]
    #[case::an_undefined_xmp_packet(tiff_with_xmp(7, "xmp"))]
    // The second entry of a tag wins, one the walk does not keep included.
    #[case::a_byte_then_an_undefined_xmp_packet(tiff_file(
        true,
        0,
        &[image_description_row(), xmp_row(1, "first"), xmp_row(7, "second")],
        &[],
        &[],
        &[],
    ))]
    #[case::an_undefined_then_a_byte_xmp_packet(tiff_file(
        true,
        0,
        &[image_description_row(), xmp_row(7, "first"), xmp_row(1, "second")],
        &[],
        &[],
        &[],
    ))]
    #[case::an_xmp_packet_over_the_limit(tiff_with_big_xmp())]
    fn a_streamed_read_finds_what_the_whole_file_read_finds(#[case] file: Vec<u8>) {
        let whole = whole_file_tags(&file);
        assert_eq!(streamed_tags(&file).0.as_ref(), Some(&whole));
        assert_eq!(block_tags(file), Some(whole));
    }

    /// A little-endian TIFF whose IFD0, at 8, holds `rows`, each with its four
    /// inline bytes, and chains to `next`; `extra` follows it, at
    /// `14 + 12 * rows.len()`.
    fn raw_tiff(rows: &[(u16, u16, u32, [u8; 4])], next: u32, extra: &[u8]) -> Vec<u8> {
        let mut tiff = b"II\x2a\x00\x08\x00\x00\x00".to_vec();
        tiff.extend_from_slice(&u16::try_from(rows.len()).unwrap().to_le_bytes());
        for (tag, kind, count, value) in rows {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&kind.to_le_bytes());
            tiff.extend_from_slice(&count.to_le_bytes());
            tiff.extend_from_slice(value);
        }
        tiff.extend_from_slice(&next.to_le_bytes());
        tiff.extend_from_slice(extra);
        tiff
    }

    /// A Make of "AB".
    const AB: (u16, u16, u32, [u8; 4]) = (0x010f, 2, 3, *b"AB\0\0");
    /// An IFD holding ISO 400.
    const ISO_IFD: &[u8] =
        b"\x01\x00\x27\x88\x03\x00\x01\x00\x00\x00\x90\x01\x00\x00\x00\x00\x00\x00";

    /// A pointer to the Exif IFD at `at`.
    fn exif_at(at: u8) -> (u16, u16, u32, [u8; 4]) {
        (0x8769, 4, 1, [at, 0, 0, 0])
    }

    /// Make "AB", then `row`, then an Exif IFD holding ISO 400, then `extra`,
    /// at 68.
    fn beside(row: (u16, u16, u32, [u8; 4]), extra: &[u8]) -> Vec<u8> {
        raw_tiff(&[AB, row, exif_at(50)], 0, &[ISO_IFD, extra].concat())
    }

    /// gl-1950: the camera make and the ISO read off a damaged EXIF block, in
    /// every container alike: what a stock Jellyfin 12.4 stored for a JPEG or
    /// TIFF of the shape, but for the values marked. Kept bounded, an
    /// IFD reached twice is read once (GHSA-53gf-vqf6-qvp8).
    #[rstest::rstest]
    #[case::undamaged(raw_tiff(&[AB, exif_at(38)], 0, ISO_IFD), Some("AB"), Some(400))]
    #[case::ifd0_chains_to_itself(raw_tiff(&[AB, exif_at(38)], 8, ISO_IFD), Some("AB"), Some(400))]
    #[case::ifd1_past_the_end(raw_tiff(&[AB, exif_at(38)], 0xffff, ISO_IFD), Some("AB"), Some(400))]
    #[case::nine_ifds(nine_ifds(), Some("AB"), None)]
    #[case::the_exif_ifd_twice(raw_tiff(&[AB, exif_at(50), exif_at(50)], 0, ISO_IFD), Some("AB"), None)]
    #[case::the_exif_ifd_is_ifd0(raw_tiff(&[AB, exif_at(8)], 0, &[]), Some("AB"), None)]
    #[case::the_gps_ifd_is_the_exif_ifd(raw_tiff(&[AB, exif_at(50), (0x8825, 4, 1, [50, 0, 0, 0])], 0, ISO_IFD), Some("AB"), Some(400))]
    #[case::the_exif_ifd_past_the_end(raw_tiff(&[AB, exif_at(0xff)], 0, &[]), Some("AB"), None)]
    #[case::the_exif_ifd_overruns(raw_tiff(&[AB, exif_at(38)], 0, &[&[0xff, 0xff], &ISO_IFD[2..]].concat()), Some("AB"), None)]
    #[case::the_exif_ifd_chains_on(raw_tiff(&[AB, exif_at(38)], 0, &[&ISO_IFD[..14], &[8, 0, 0, 0]].concat()), Some("AB"), Some(400))]
    #[case::an_exif_pointer_of_two(raw_tiff(&[AB, (0x8769, 4, 2, [38, 0, 0, 0])], 0, ISO_IFD), Some("AB"), Some(400))]
    #[case::ifd0_past_the_end(b"II\x2a\x00\xff\x00\x00\x00".to_vec(), None, None)]
    #[case::ifd0_overruns([b"II\x2a\x00\x08\x00\x00\x00\xff\xff".as_slice(), &[0; 40]].concat(), None, None)]
    #[case::no_ifd0(b"II\x2a\x00\x00\x00\x00\x00".to_vec(), None, None)]
    #[case::an_unread_value_past_the_end(beside((0x8773, 7, 1000, [0xff; 4]), &[]), Some("AB"), Some(400))]
    #[case::a_make_past_the_end(beside((0x010f, 2, 9, [0xff, 0, 0, 0]), &[]), None, Some(400))]
    #[case::a_make_of_an_impossible_count(beside((0x010f, 2, 0x1000_0001, [68, 0, 0, 0]), b"Other\0"), Some("AB"), Some(400))]
    #[case::a_make_of_a_huge_count(beside((0x010f, 2, 0x1000_0000, [68, 0, 0, 0]), b"Other\0..."), Some("Other"), Some(400))]
    #[case::a_make_of_type_0(beside((0x010f, 0, 1, [68, 0, 0, 0]), &[]), Some("AB"), Some(400))]
    #[case::a_make_of_type_99(beside((0x010f, 99, 9, [68, 0, 0, 0]), &[]), Some("AB"), Some(400))]
    #[case::a_make_that_ends_at_a_nul(beside((0x010f, 2, 9, [68, 0, 0, 0]), b"Oth\0er co"), Some("Oth"), Some(400))]
    // Jellyfin adds what follows the block in a JPEG: "Oth\u{fffd}\u{fffd}".
    #[case::a_make_cut_short(beside((0x010f, 2, 9, [68, 0, 0, 0]), b"Oth"), Some("Oth"), Some(400))]
    // Jellyfin leaves the whole photo alone.
    #[case::a_double(beside((0x829a, 12, 1, [68, 0, 0, 0]), &[0; 8]), Some("AB"), Some(400))]
    #[case::a_big_endian_make_past_the_end(
        b"MM\x00\x2a\x00\x00\x00\x08\x00\x02\x01\x0f\x00\x02\x00\x00\x00\x09\x00\x00\xff\x00\x87\x69\x00\x04\x00\x00\x00\x01\x00\x00\x00\x26\x00\x00\x00\x00\x00\x01\x88\x27\x00\x03\x00\x00\x00\x01\x01\x90\x00\x00\x00\x00\x00\x00".to_vec(),
        None,
        Some(400)
    )]
    fn a_damaged_exif_block_reads_as_taglib_reads_it(
        #[case] tiff: Vec<u8>,
        #[case] make: Option<&str>,
        #[case] iso: Option<i32>,
    ) {
        let jpeg = [
            SOI,
            &segment(0xe1, &[b"Exif\0\0", tiff.as_slice()].concat()),
            SOF_1X1,
            EOI,
        ]
        .concat();
        let jpeg = jpeg_tags(&mut BufReader::new(Cursor::new(&jpeg)), jpeg.len() as u64);
        let [webp, avif, png] = [webp_with_exif, avif_with_exif, png_with_exif]
            .map(|container| streamed_tags(&container(&tiff)).0);
        for tags in [
            streamed_tags(&tiff).0,
            webp,
            avif,
            png,
            block_tags(tiff),
            jpeg,
        ] {
            let exif = tags.expect("opened").exif;
            assert_eq!(
                (exif.camera_make.as_deref(), exif.iso_speed_rating),
                (make, iso)
            );
        }
    }

    /// gl-1950: a position cut short by the end of the file is none, where
    /// Jellyfin makes one up of the bytes it finds.
    #[test]
    fn a_position_cut_short_is_none() {
        let mut gps = b"\x02\x00\x01\x00\x02\x00\x02\x00\x00\x00N\0\0\0".to_vec();
        gps.extend_from_slice(b"\x02\x00\x05\x00\x03\x00\x00\x00\x38\x00\x00\x00\x00\x00\x00\x00");
        gps.extend_from_slice(b"\x33\x00\x00\x00\x01\x00\x00\x00\x1e\x00\x00\x00\x01\x00\x00\x00");
        let tiff = raw_tiff(&[(0x8825, 4, 1, [26, 0, 0, 0])], 0, &gps);
        assert_eq!(block_tags(tiff).expect("opened").exif, PhotoExif::default());
    }

    #[tokio::test]
    async fn fetch_reads_a_tiff_whose_ifds_follow_the_pixel_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, "photo.TIFF", &camera_tiff(true, 1 << 20));
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            ..Default::default()
        };

        provider.fetch(&mut item).await.expect("fetch");

        assert!(item.exif_was_read);
        assert_eq!(item.exif.camera_make.as_deref(), Some("Canon"));
        assert_eq!(item.exif.orientation, Some(ImageOrientation::RightTop));
        // IFD0's size, not the Exif IFD's (gl-1951).
        assert_eq!((item.width, item.height), (6000, 4000));
        assert_eq!(item.name.as_deref(), Some("Harbour"));
        assert_eq!(item.production_year, Some(2023));
    }

    /// A little-endian TIFF whose IFD0 holds `makes` ASCII Make entries of
    /// `size` bytes, the n-th pointing at `at(n)` in the `area` bytes after
    /// the IFD (`at` counts from the area's start).
    fn many_makes(makes: u16, size: u32, area: usize, at: impl Fn(u16) -> u32) -> Vec<u8> {
        let area_at = 8 + 2 + 12 * u32::from(makes) + 4;
        let mut file = b"II\x2a\x00\x08\x00\x00\x00".to_vec();
        file.extend_from_slice(&makes.to_le_bytes());
        for n in 0..makes {
            file.extend_from_slice(&0x010fu16.to_le_bytes());
            file.extend_from_slice(&2u16.to_le_bytes());
            file.extend_from_slice(&size.to_le_bytes());
            file.extend_from_slice(&(area_at + at(n)).to_le_bytes());
        }
        file.extend_from_slice(&0u32.to_le_bytes());
        file.resize(file.len() + area, b'A');
        file
    }

    /// gl-1950: damage never makes the walk read an IFD twice, or more than one
    /// value of a tag, or more text than the limit.
    #[rstest::rstest]
    #[case::one_long_text_many_times(many_makes(2000, 100_000, 100_000, |_| 0), 24_014 + 100_000)]
    #[case::texts_far_apart(many_makes(20_000, 5, 70_000, |n| (u32::from(n) % 2) << 16), 240_014 + 5)]
    #[case::a_huge_count(many_makes(1, 0x1000_0000, comment::TEXT_LIMIT + 100_000, |_| 0), 26 + comment::TEXT_LIMIT)]
    #[case::the_chain_loops(raw_tiff(&[AB], 8, &vec![0; 100_000]), 26)]
    #[case::one_ifd_many_times(raw_tiff(&[[AB].as_slice(), &vec![exif_at(8); 9_000]].concat(), 0, &[]), 108_026)]
    #[case::two_texts_over_the_limit_together(
        raw_tiff(&[0x010f, 0x0110].map(|tag| (tag, 2, 10 << 20, [38, 0, 0, 0])), 0, &vec![b'A'; 10 << 20]),
        38 + comment::TEXT_LIMIT
    )]
    fn a_damaged_tiff_is_read_once(#[case] file: Vec<u8>, #[case] once: usize) {
        let (tags, read) = streamed_tags(&file);
        assert!(tags.is_some_and(|tags| tags.exif.camera_make.is_some()));
        // Three buffers of 8 KiB: the header's, the IFD's and the value's.
        assert!(
            read <= once + 3 * 8192,
            "read {read} of {} bytes",
            file.len()
        );
    }

    /// A reader whose reads fail from `fail_at` on, as a dying disk or a
    /// dropped mount does.
    struct FailingReader {
        inner: Cursor<Vec<u8>>,
        fail_at: u64,
    }

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let left = self.fail_at.saturating_sub(self.inner.position());
            if left == 0 {
                return Err(std::io::Error::other("injected read error"));
            }
            let len = buf.len().min(usize::try_from(left).unwrap());
            self.inner.read(&mut buf[..len])
        }
    }

    impl Seek for FailingReader {
        fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn a_read_error_during_the_walk_leaves_the_photo_alone() {
        // IFD0 sits after the pixel data, past the point reads start failing.
        let file = camera_tiff(true, 64 << 10);
        let len = u64::try_from(file.len()).unwrap();
        let mut reader = BufReader::new(FailingReader {
            inner: Cursor::new(file),
            fail_at: 32 << 10,
        });
        assert_eq!(exif_tags(&mut reader, len), None);
    }

    /// A one-pixel JPEG holding `ifd0`'s entries and, when `exif` has any, an
    /// Exif IFD with them (see [`exif_segment`]). It has the frame header every
    /// image has, which TagLib needs for the dimensions upstream reads before
    /// the comment.
    fn jpeg_with_tags(ifd0: &[(u16, u16, &[u8])], exif: &[(u16, u16, &[u8])]) -> Vec<u8> {
        [SOI, &exif_segment(ifd0, exif), SOF_1X1, EOI].concat()
    }

    /// A JPEG's start of image.
    const SOI: &[u8] = b"\xff\xd8";
    /// SOF0: 8-bit, 1x1, one component.
    const SOF_1X1: &[u8] = b"\xff\xc0\x00\x0b\x08\x00\x01\x00\x01\x01\x01\x11\x00";
    /// A JPEG's end of image.
    const EOI: &[u8] = b"\xff\xd9";
    /// An Exif segment of 14 data bytes whose TIFF magic is 43, not 42.
    const BROKEN_EXIF: &[u8] = b"\xff\xe1\x00\x10Exif\0\0II\x2b\x00\x08\x00\x00\x00";
    /// A start of scan and the first bytes of its entropy-coded data.
    const SCAN: &[u8] = b"\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\x55\xaa\x55\xaa\x55\xaa\x55\xaa";

    /// An APP1 Exif segment holding `ifd0`'s entries and, when `exif` has any,
    /// an Exif IFD with them; values over four bytes go out of line. Empty when
    /// both are.
    fn exif_segment(ifd0: &[(u16, u16, &[u8])], exif: &[(u16, u16, &[u8])]) -> Vec<u8> {
        /// Writes one IFD's entries at `at`, their long values from `data_at`.
        fn ifd(entries: &[(u16, u16, &[u8])], at: u32, out: &mut Vec<u8>, data: &mut Vec<u8>) {
            let count = u32::try_from(entries.len()).unwrap();
            let data_at = at + 2 + 12 * count + 4;
            out.extend_from_slice(&u16::try_from(count).unwrap().to_le_bytes());
            for (tag, kind, value) in entries {
                out.extend_from_slice(&tag.to_le_bytes());
                out.extend_from_slice(&kind.to_le_bytes());
                // The count is of values: a LONG is 4 bytes, the rest here 1.
                let unit = if *kind == 4 { 4 } else { 1 };
                out.extend_from_slice(&u32::try_from(value.len() / unit).unwrap().to_le_bytes());
                if value.len() <= 4 {
                    let mut inline = [0u8; 4];
                    inline[..value.len()].copy_from_slice(value);
                    out.extend_from_slice(&inline);
                } else {
                    let offset = data_at + u32::try_from(data.len()).unwrap();
                    out.extend_from_slice(&offset.to_le_bytes());
                    data.extend_from_slice(value);
                }
            }
            out.extend_from_slice(&0u32.to_le_bytes()); // no next IFD
        }

        let mut segment = Vec::new();
        if !(ifd0.is_empty() && exif.is_empty()) {
            let mut entries = ifd0.to_vec();
            // IFD0 at 8, then its out-of-line values, then the Exif IFD and its.
            let mut tiff = Vec::from(b"II\x2a\x00\x08\x00\x00\x00".as_slice());
            let pointer;
            if !exif.is_empty() {
                let ifd0_len = 2 + 12 * (entries.len() + 1) + 4;
                let ifd0_data: usize = ifd0.iter().map(|e| e.2.len()).filter(|n| *n > 4).sum();
                pointer = u32::try_from(8 + ifd0_len + ifd0_data)
                    .unwrap()
                    .to_le_bytes();
                entries.push((0x8769, 4, &pointer));
            }
            let (mut out, mut data) = (Vec::new(), Vec::new());
            ifd(&entries, 8, &mut out, &mut data);
            tiff.extend_from_slice(&out);
            tiff.extend_from_slice(&data);
            if !exif.is_empty() {
                let (mut out, mut data) = (Vec::new(), Vec::new());
                ifd(
                    exif,
                    u32::try_from(tiff.len()).unwrap(),
                    &mut out,
                    &mut data,
                );
                tiff.extend_from_slice(&out);
                tiff.extend_from_slice(&data);
            }
            let mut app1 = Vec::from(b"Exif\0\0".as_slice());
            app1.extend_from_slice(&tiff);
            segment.extend_from_slice(b"\xff\xe1");
            segment.extend_from_slice(&u16::try_from(app1.len() + 2).unwrap().to_be_bytes());
            segment.extend_from_slice(&app1);
        }
        segment
    }

    /// gl-1611: the comment TagLib#'s `IFDTag.Comment` reads. Each case has the
    /// tags of a JPEG a stock Jellyfin 12.4 (TagLibSharp 2.3.0) scanned, and
    /// `expected` is the `Overview` it stored, which is this comment, or "" for
    /// `None`, except the cases marked as the owner's gl-1613 divergence.
    #[rstest::rstest]
    #[case::no_exif(&[], &[], None)]
    #[case::an_empty_comment(&[], &[(0x9286, 7, b"ASCII\0\0\0".as_slice())], Some(""))]
    #[case::padding_is_kept(&[], &[(0x9286, 7, b"ASCII\0\0\0  both ends  ".as_slice())], Some("  both ends  "))]
    #[case::spaces_alone_are_kept(&[], &[(0x9286, 7, b"ASCII\0\0\0   ".as_slice())], Some("   "))]
    #[case::the_text_ends_at_a_nul(&[], &[(0x9286, 7, b"ASCII\0\0\0mid\0dle".as_slice())], Some("mid"))]
    #[case::trailing_nuls(&[], &[(0x9286, 7, b"ASCII\0\0\0nul padded\0\0\0".as_slice())], Some("nul padded"))]
    #[case::a_description_alone(&[(0x010e, 2, b"  padded desc  \0".as_slice())], &[], Some("  padded desc  "))]
    #[case::an_empty_comment_hides_the_description(
        &[(0x010e, 2, b"the description\0".as_slice())],
        &[(0x9286, 7, b"ASCII\0\0\0".as_slice())],
        Some("")
    )]
    #[case::undefined_zeros_hide_the_description(
        &[(0x010e, 2, b"canon desc\0".as_slice())],
        &[(0x9286, 7, [0u8; 40].as_slice())],
        Some("")
    )]
    #[case::spaces_without_a_code_hide_the_description(
        &[(0x010e, 2, b"spaces desc\0".as_slice())],
        &[(0x9286, 7, b"        ".as_slice())],
        Some("")
    )]
    #[case::a_byte_comment_is_no_comment(
        &[(0x010e, 2, b"canon desc\0".as_slice())],
        &[(0x9286, 1, [0u8; 40].as_slice())],
        Some("canon desc")
    )]
    #[case::an_ascii_comment_is_no_comment(
        &[(0x010e, 2, b"typed desc\0".as_slice())],
        &[(0x9286, 2, b"ascii typed\0".as_slice())],
        Some("typed desc")
    )]
    #[case::a_four_byte_comment_is_no_comment(
        &[(0x010e, 2, b"short desc\0".as_slice())],
        &[(0x9286, 7, b"ab\0\0".as_slice())],
        Some("short desc")
    )]
    #[case::the_undefined_code(&[], &[(0x9286, 7, b"\0\0\0\0\0\0\0\0undefined text".as_slice())], Some("undefined text"))]
    #[case::the_jis_code_is_read_as_text(&[], &[(0x9286, 7, b"JIS\0\0\0\0\0jis text".as_slice())], Some("JIS"))]
    #[case::a_corrupt_unicode_code(&[], &[(0x9286, 7, b"Unicode\0bad code\0x".as_slice())], Some("bad code"))]
    #[case::an_empty_unicode_comment_hides_the_description(
        &[(0x010e, 2, b"the description\0".as_slice())],
        &[(0x9286, 7, b"UNICODE\0".as_slice())],
        Some("")
    )]
    // TagLib#'s own writer puts UTF-8 under UNICODE, which TagLib reads back.
    #[case::utf8_unicode_text(&[], &[(0x9286, 7, b"UNICODE\0caf\xc3\xa9 Hi".as_slice())], Some("caf\u{e9} Hi"))]
    // Not upstream's values, which are '', 'c' and 'cafÃ©': TagLib cuts UTF-16
    // at its first zero byte and reads ASCII-coded UTF-8 as Latin-1. Ferrofin
    // reads the text (owner decision, gl-1613).
    #[case::unicode_text_is_utf16(&[], &[(0x9286, 7, b"UNICODE\0\xff\xfeH\0i\0".as_slice())], Some("Hi"))]
    #[case::exiv2_utf16_in_a_little_endian_block(
        &[],
        &[(0x9286, 7, b"UNICODE\0c\0a\0f\0\xe9\0 \0H\0i\0".as_slice())],
        Some("caf\u{e9} Hi")
    )]
    #[case::utf8_ascii_text(&[], &[(0x9286, 7, b"ASCII\0\0\0caf\xc3\xa9".as_slice())], Some("caf\u{e9}"))]
    fn the_comment_is_taglibs(
        #[case] ifd0: &[(u16, u16, &[u8])],
        #[case] exif: &[(u16, u16, &[u8])],
        #[case] expected: Option<&str>,
    ) {
        let (read, _) = streamed_tags(&jpeg_with_tags(ifd0, exif));
        assert_eq!(read.and_then(|tags| tags.comment).as_deref(), expected);
    }

    /// `text` under the `UNICODE` code, as UTF-16 in the byte order
    /// `little_endian` picks, with no byte-order mark.
    fn unicode(text: &str, little_endian: bool) -> Vec<u8> {
        let units = text.encode_utf16();
        let bytes: Vec<u8> = if little_endian {
            units.flat_map(u16::to_le_bytes).collect()
        } else {
            units.flat_map(u16::to_be_bytes).collect()
        };
        [b"UNICODE\0".as_slice(), &bytes].concat()
    }

    /// gl-1613, the owner's rule: TagLib#'s reading wherever its text is
    /// readable, else UTF-8 under `ASCII` and the all-zero code, and UTF-16 in
    /// the EXIF block's byte order under `UNICODE`.
    #[rstest::rstest]
    // TagLib's Latin-1, the same as Jellyfin's.
    #[case::ascii_latin1(b"ASCII\0\0\0caf\xe9\0junk".to_vec(), true, "caf\u{e9}")]
    #[case::the_undefined_code_latin1(b"\0\0\0\0\0\0\0\0caf\xe9".to_vec(), false, "caf\u{e9}")]
    // UTF-8, which TagLib turns into 'cafÃ©'.
    #[case::ascii_utf8(b"ASCII\0\0\0caf\xc3\xa9".to_vec(), false, "caf\u{e9}")]
    #[case::the_undefined_code_utf8(b"\0junk\0\0\0caf\xc3\xa9\0x".to_vec(), true, "caf\u{e9}")]
    // TagLib's UTF-8 under UNICODE, in either block.
    #[case::unicode_utf8_little_endian_block(b"UNICODE\0caf\xc3\xa9".to_vec(), true, "caf\u{e9}")]
    #[case::unicode_utf8_big_endian_block(b"UNICODE\0caf\xc3\xa9".to_vec(), false, "caf\u{e9}")]
    #[case::unicode_empty(b"UNICODE\0".to_vec(), true, "")]
    #[case::unicode_nul_padding(b"UNICODE\0\0\0\0\0".to_vec(), false, "")]
    // UTF-16 in the block's byte order, as ExifTool and Exiv2 write it.
    #[case::utf16_little_endian_block(unicode("caf\u{e9} Hi", true), true, "caf\u{e9} Hi")]
    #[case::utf16_big_endian_block(unicode("caf\u{e9} Hi", false), false, "caf\u{e9} Hi")]
    #[case::utf16_ascii_little_endian_block(unicode("Hi", true), true, "Hi")]
    #[case::utf16_ascii_big_endian_block(unicode("Hi", false), false, "Hi")]
    #[case::utf16_ends_at_a_nul(unicode("Hi\0x", true), true, "Hi")]
    // A byte-order mark decides over the block's order.
    #[case::little_endian_bom(b"UNICODE\0\xff\xfeH\0i\0".to_vec(), false, "Hi")]
    #[case::big_endian_bom(b"UNICODE\0\xfe\xff\0H\0i".to_vec(), true, "Hi")]
    // Any other code is still read as UTF-8, the code included.
    #[case::the_jis_code(b"JIS\0\0\0\0\0jis".to_vec(), true, "JIS")]
    // UTF-16's edges: a pair of surrogates, and an odd last byte, dropped.
    #[case::utf16_surrogate_pair(unicode("\u{1f600} ok", true), true, "\u{1f600} ok")]
    #[case::utf16_odd_byte([unicode("Hi", false), vec![0x41]].concat(), false, "Hi")]
    // The rule's known limit (the `shortcut:` in `unicode_comment`): UTF-8
    // padded with a NUL is read as UTF-16.
    #[case::utf8_padded_with_a_nul(b"UNICODE\0Hi\0".to_vec(), true, "\u{6948}")]
    fn a_user_comment_reads_taglibs_text_else_the_writers(
        #[case] bytes: Vec<u8>,
        #[case] little_endian: bool,
        #[case] expected: &str,
    ) {
        assert_eq!(user_comment(&bytes, little_endian), expected);
    }

    /// gl-1613: the byte order a `UNICODE` comment's UTF-16 is read in is the
    /// file's, through the IFD walk a TIFF takes.
    #[rstest::rstest]
    #[case::little_endian(true)]
    #[case::big_endian(false)]
    fn a_tiffs_unicode_comment_is_read_in_its_byte_order(#[case] little_endian: bool) {
        let comment = unicode("caf\u{e9} Hi", little_endian);
        let count = u32::try_from(comment.len()).unwrap();
        let file = tiff_file(
            little_endian,
            0,
            &[],
            &[(0x9286, 7, count, comment)],
            &[],
            &[],
        );
        let (read, _) = streamed_tags(&file);
        assert_eq!(
            read.and_then(|tags| tags.comment).as_deref(),
            Some("caf\u{e9} Hi")
        );
    }

    /// A PNG of one pixel with no EXIF: its signature, IHDR and IEND. The CRCs
    /// are right, as TagLib checks the IHDR's.
    fn png_without_exif() -> Vec<u8> {
        let mut png = Vec::from(b"\x89PNG\r\n\x1a\n".as_slice());
        png.extend_from_slice(b"\0\0\0\x0dIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\x90\x77\x53\xde");
        png.extend_from_slice(b"\0\0\0\0IEND\xae\x42\x60\x82");
        png
    }

    /// A one-pixel TIFF with no comment. TagLib needs its dimensions.
    fn tiff_without_a_comment() -> Vec<u8> {
        let one = vec![1, 0, 0, 0];
        let dimensions = [(0x0100, 3, 1, one.clone()), (0x0101, 3, 1, one)];
        tiff_file(true, 0, &dimensions, &[], &[], &[])
    }

    /// A one-pixel Canon CR2 with no comment: a TIFF whose header goes on with
    /// "CR", version 2.0 and the RAW IFD's offset. TagLib takes a CR2's
    /// dimensions from the Exif IFD.
    fn cr2_without_a_comment() -> Vec<u8> {
        let one = vec![1, 0, 0, 0];
        let dimensions = [(0xa002, 4, 1, one.clone()), (0xa003, 4, 1, one)];
        let mut cr2 = tiff_file(true, 8, &[], &dimensions, &[], &[]);
        cr2[8..16].copy_from_slice(b"CR\x02\x00\0\0\0\0");
        cr2
    }

    /// gl-1611: what a photo's `Overview` becomes, measured against a stock
    /// Jellyfin 12.4 for each shape. A file TagLib opens stores its comment, ""
    /// when it holds none (TagLib's combined comment is never null). A file it
    /// cannot open is left alone: a WebP or an AVIF, which it has no reader
    /// for, a file that does not start as its extension's format does, and a
    /// broken one.
    #[rstest::rstest]
    #[case::a_jpeg_without_exif("photo.jpg", jpeg_with_tags(&[], &[]), Some(""))]
    #[case::an_empty_comment(
        "photo.JPEG",
        jpeg_with_tags(&[], &[(0x9286, 7, b"ASCII\0\0\0".as_slice())]),
        Some("")
    )]
    #[case::a_png_without_exif("photo.png", png_without_exif(), Some(""))]
    #[case::a_tiff_without_a_comment("photo.tiff", tiff_without_a_comment(), Some(""))]
    #[case::a_cr2_without_a_comment("photo.cr2", cr2_without_a_comment(), Some(""))]
    #[case::a_webp_without_exif("photo.webp", jpeg_with_tags(&[], &[]), None)]
    #[case::an_avif_with_an_empty_comment(
        "photo.avif",
        jpeg_with_tags(&[], &[(0x9286, 7, b"ASCII\0\0\0".as_slice())]),
        None
    )]
    // Not upstream's value, which is NULL: Ferrofin reads a WebP's EXIF, an
    // accepted divergence (gl-1614).
    #[case::a_webp_with_a_comment(
        "photo.webp",
        jpeg_with_tags(&[], &[(0x9286, 7, b"ASCII\0\0\0hi".as_slice())]),
        Some("hi")
    )]
    #[case::an_empty_file("photo.jpg", Vec::new(), Some("stale"))]
    #[case::not_an_image("photo.jpg", b"<html>not an image</html>".to_vec(), Some("stale"))]
    #[case::a_png_named_jpg("photo.jpg", png_without_exif(), Some("stale"))]
    #[case::a_jpeg_named_png("photo.png", jpeg_with_tags(&[], &[]), Some("stale"))]
    #[case::a_png_named_tiff("photo.tiff", png_without_exif(), Some("stale"))]
    #[case::a_tiff_named_png("photo.png", tiff_without_a_comment(), Some("stale"))]
    // gl-1950: TagLib reads on after damage where it can.
    #[case::a_png_with_a_broken_exif("photo.png", png_with_exif(b"XX broken"), Some(""))]
    #[case::a_png_with_more_after_its_end(
        "photo.png",
        [&png_without_exif(), b"more".as_slice()].concat(),
        Some("")
    )]
    #[case::a_png_cut_short("photo.png", png_with_exif(&[0; 40])[..60].to_vec(), Some("stale"))]
    #[case::a_tiff_of_an_unknown_byte_order(
        "photo.tiff",
        [b"XX".as_slice(), &tiff_without_a_comment()[2..]].concat(),
        Some("stale")
    )]
    #[case::a_tiff_named_cr2("photo.cr2", tiff_without_a_comment(), Some("stale"))]
    #[case::a_broken_exif_block(
        "photo.jpg",
        b"\xff\xd8\xff\xe1\x00\x1cExif\0\0\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\xff\xd9".to_vec(),
        Some("stale")
    )]
    #[case::cut_inside_a_segment("photo.jpg", b"\xff\xd8\xff\xe0\x00\x10JFIF".to_vec(), Some("stale"))]
    // gl-1615: TagLib stops at the scan, and needs a frame header.
    #[case::cut_short_in_its_scan_data("photo.jpg", [SOI, SOF_1X1, SCAN].concat(), Some(""))]
    #[case::no_frame_header("photo.jpg", [SOI, EOI].concat(), Some("stale"))]
    #[tokio::test]
    async fn the_overview_is_taglibs_comment(
        #[case] name: &str,
        #[case] bytes: Vec<u8>,
        #[case] expected: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, name, &bytes);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 1,
            height: 1,
            overview: Some("stale".into()),
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert_eq!(item.exif_was_read, expected != Some("stale"));
        assert_eq!(item.overview.as_deref(), expected);
    }

    /// An APP1 Exif segment whose Exif IFD holds the ASCII comment `text`.
    fn comment_segment(text: &str) -> Vec<u8> {
        exif_segment(
            &[],
            &[(
                0x9286,
                7,
                [b"ASCII\0\0\0", text.as_bytes()].concat().as_slice(),
            )],
        )
    }

    /// `segment`, an APP1 Exif one, with `order` as its TIFF's byte order.
    fn with_byte_order(order: [u8; 2], mut segment: Vec<u8>) -> Vec<u8> {
        // After the marker, the length and "Exif\0\0".
        segment[10..12].copy_from_slice(&order);
        segment
    }

    /// gl-1615: what TagLibSharp 2.3.0's JPEG reader (`Jpeg/File.cs`,
    /// `ReadMetadata`) makes of each shape: `None` where it throws or finds no
    /// frame size (which `PhotoProvider` throws at, after the camera fields:
    /// gl-1951), else the comment it reads. Each was read in its source and
    /// measured on a stock Jellyfin 12.4, whose stored `Overview` is NULL for
    /// `None` and the comment, or "", otherwise.
    #[rstest::rstest]
    // TagLib wants a marker between segments.
    #[case::a_stray_byte_between_segments([SOI, SOF_1X1, b"\0", EOI].concat(), None)]
    #[case::a_size_under_two([SOI, b"\xff\xfe\x00\x01", SOF_1X1, EOI].concat(), None)]
    #[case::a_segment_reaching_the_end_of_the_file([SOI, SOF_1X1].concat(), None)]
    #[case::a_zero_width_frame(
        [SOI, b"\xff\xc0\x00\x0b\x08\x00\x01\x00\x00\x01\x01\x11\x00", EOI].concat(),
        None
    )]
    #[case::the_last_frame_header_counts(
        [SOI, SOF_1X1, b"\xff\xc2\x00\x0b\x08\x00\x00\x00\x01\x01\x01\x11\x00", EOI].concat(),
        None
    )]
    // TagLib stops at the scan.
    #[case::an_exif_segment_after_the_scan(
        [SOI, SOF_1X1, SCAN, comment_segment("hi").as_slice(), EOI].concat(),
        Some("")
    )]
    // An APP1 of under 14 bytes is no Exif to TagLib, which reads the next.
    #[case::a_short_exif_segment_before_a_full_one(
        [SOI, b"\xff\xe1\x00\x0eExif\0\0II\x2a\x00\x08\x00", comment_segment("hi").as_slice(), SOF_1X1, EOI].concat(),
        Some("hi")
    )]
    #[case::exif_without_a_frame_header([SOI, comment_segment("hi").as_slice(), EOI].concat(), None)]
    // TagLib throws on a TIFF magic other than 42.
    #[case::a_broken_exif_block([SOI, BROKEN_EXIF, SOF_1X1, EOI].concat(), None)]
    // It reads any byte order but "MM" as little-endian, the magic too.
    #[case::an_unknown_byte_order(
        [SOI, &with_byte_order(*b"XX", comment_segment("hi")), SOF_1X1, EOI].concat(),
        Some("hi")
    )]
    #[case::an_unknown_byte_order_and_a_big_endian_magic(
        [SOI, b"\xff\xe1\x00\x16Exif\0\0XX\x00\x2a\x00\x00\x00\x08\x00\x00\x00\x00\x00\x00", SOF_1X1, EOI].concat(),
        None
    )]
    // TagLib reads the first Exif segment only.
    #[case::a_second_exif_segment_is_not_read(
        [SOI, comment_segment("hi").as_slice(), BROKEN_EXIF, SOF_1X1, EOI].concat(),
        Some("hi")
    )]
    #[case::a_big_endian_exif_segment(
        [SOI, b"\xff\xe1\x00\x16Exif\0\0MM\x00\x2a\x00\x00\x00\x08\x00\x00\x00\x00\x00\x00", SOF_1X1, EOI].concat(),
        Some("")
    )]
    // A frame header of 2 data bytes: TagLib reads its 5 bytes on into the
    // APP2 segment after it (255 high, 57856 wide), then goes back to it.
    #[case::a_frame_header_shorter_than_its_fields(
        [SOI, b"\xff\xc0\x00\x04\x08\x00\xff\xe2\x00\x03\x01", EOI].concat(),
        Some("")
    )]
    fn the_jpeg_walk_is_taglibs(#[case] file: Vec<u8>, #[case] expected: Option<&str>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, "photo.jpg", &file);
        assert_eq!(
            read_exif(&path).and_then(|tags| tags.comment).as_deref(),
            expected
        );
    }

    #[test]
    fn the_jpeg_walk_never_reads_the_scan_data() {
        let scan = vec![0x55; 1 << 20];
        let file = [
            SOI,
            comment_segment("hi").as_slice(),
            SOF_1X1,
            SCAN,
            &scan,
            EOI,
        ]
        .concat();
        let mut reader = Metered::over(&file);
        let tags = jpeg_tags(&mut reader, u64::try_from(file.len()).unwrap());
        assert_eq!(tags.and_then(|tags| tags.comment).as_deref(), Some("hi"));
        // One buffer's fill holds the header segments; the megabyte of scan
        // data after them is never read.
        let capacity = reader.capacity();
        assert!(
            reader.get_ref().read <= capacity,
            "read {}",
            reader.get_ref().read
        );
    }

    /// A JPEG's size is its frame header's, as TagLib#'s `Properties` are,
    /// over whatever the row held: what a stock Jellyfin 12.4 stored for each.
    #[rstest::rstest]
    #[case::not_the_exif_size(
        jpeg_with_tags(
            &[],
            &[(0xa002, 4, &4032u32.to_le_bytes()), (0xa003, 4, &3024u32.to_le_bytes())],
        ),
        (1, 1)
    )]
    #[case::without_exif([SOI, SOF_1X1, EOI].concat(), (1, 1))]
    #[case::a_frame_header_shorter_than_its_fields(
        [SOI, b"\xff\xc0\x00\x04\x08\x00\xff\xe2\x00\x03\x01", EOI].concat(),
        (57856, 255)
    )]
    #[tokio::test]
    async fn a_jpegs_size_is_its_frame_headers(#[case] file: Vec<u8>, #[case] size: (i32, i32)) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, "photo.jpg", &file);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 640,
            height: 480,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert_eq!((item.width, item.height), size);
    }

    /// An EXIF block with a camera make and a comment.
    pub(super) fn camera_exif() -> Vec<u8> {
        let comment = b"ASCII\0\0\0caption".to_vec();
        let count = u32::try_from(comment.len()).unwrap();
        tiff_file(
            true,
            0,
            &[(0x010f, 2, 5, b"ACME\0".to_vec())],
            &[(0x9286, 7, count, comment)],
            &[],
            &[],
        )
    }

    /// [`png_without_exif`] with `exif` in an `eXIf` chunk before its IEND.
    /// The chunk's CRC is not computed: Ferrofin does not check it.
    fn png_with_exif(exif: &[u8]) -> Vec<u8> {
        let png = png_without_exif();
        // IEND is 12 bytes: its length, type and CRC.
        let (head, iend) = png.split_at(png.len() - 12);
        let mut out = head.to_vec();
        out.extend_from_slice(&u32::try_from(exif.len()).unwrap().to_be_bytes());
        out.extend_from_slice(b"eXIf");
        out.extend_from_slice(exif);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(iend);
        out
    }

    /// gl-1614: Ferrofin reads the EXIF a WebP, an AVIF or a PNG's `eXIf` chunk holds,
    /// which Jellyfin 12.4's TagLib# never reads (an accepted divergence).
    #[rstest::rstest]
    #[case::webp("photo.webp", webp_with_exif(&camera_exif()))]
    #[case::avif("photo.avif", avif_with_exif(&camera_exif()))]
    #[case::png("photo.png", png_with_exif(&camera_exif()))]
    #[tokio::test]
    async fn a_webp_avif_or_png_keeps_the_exif_it_holds(
        #[case] name: &str,
        #[case] bytes: Vec<u8>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, name, &bytes);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 1,
            height: 1,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(item.exif_was_read);
        assert_eq!(item.exif.camera_make.as_deref(), Some("ACME"));
        assert_eq!(item.overview.as_deref(), Some("caption"));
    }

    use super::comment::tests::{chunk, raw_profile, zlib};
    use super::container::tests::{avif_with_exif, webp_with_exif};

    /// A JPEG segment of `marker` holding `data`.
    fn segment(marker: u8, data: &[u8]) -> Vec<u8> {
        let size = u16::try_from(data.len() + 2).unwrap().to_be_bytes();
        [&[0xff, marker], size.as_slice(), data].concat()
    }

    /// An XMP packet whose one `rdf:Description` holds `props`.
    fn xmp_packet(props: &str) -> String {
        format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
             <rdf:Description rdf:about=\"\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\">{props}\
             </rdf:Description></rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>"
        )
    }

    /// An XMP `rdf:Alt` property `name` whose `x-default` item is `text`.
    fn xmp_alt(name: &str, text: &str) -> String {
        format!(
            "<{name}><rdf:Alt><rdf:li xml:lang=\"x-default\">{text}</rdf:li></rdf:Alt></{name}>"
        )
    }

    /// The APP1 segment of an XMP packet whose `dc:description` is `text`.
    fn xmp_app1(text: &str) -> Vec<u8> {
        let packet = xmp_packet(&xmp_alt("dc:description", text));
        segment(
            0xe1,
            &[b"http://ns.adobe.com/xap/1.0/\0", packet.as_bytes()].concat(),
        )
    }

    /// An APP13 segment whose IPTC-IIM caption is `caption`.
    fn iptc_app13(caption: &[u8]) -> Vec<u8> {
        let size = u16::try_from(caption.len()).unwrap().to_be_bytes();
        let iim = [b"\x1c\x02\x78".as_slice(), size.as_slice(), caption].concat();
        let length = u32::try_from(iim.len()).unwrap().to_be_bytes();
        let data = [
            b"Photoshop 3.0\x008BIM\x04\x04\0\0".as_slice(),
            length.as_slice(),
            &iim,
        ];
        segment(0xed, &data.concat())
    }

    /// A one-pixel JPEG holding `segments` after its start of image.
    fn jpeg_of(segments: &[Vec<u8>]) -> Vec<u8> {
        [SOI, &segments.concat(), SOF_1X1, EOI].concat()
    }

    /// [`png_without_exif`] with `chunks` (type, data) before its IEND.
    fn png_of(chunks: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        let png = png_without_exif();
        let (head, iend) = png.split_at(png.len() - 12);
        let mut out = head.to_vec();
        for (kind, data) in chunks {
            out.extend(chunk(kind, data));
        }
        out.extend_from_slice(iend);
        out
    }

    /// A one-pixel TIFF-based file of IFD0 tag 700 (`XMLPacket`) typed `kind`
    /// holding an XMP packet whose `dc:description` is `xmp`, and an
    /// `ImageDescription`.
    fn tiff_with_xmp(kind: u16, xmp: &str) -> Vec<u8> {
        let one = vec![1, 0, 0, 0];
        let ifd0 = [
            (0x0100, 3, 1, one.clone()),
            (0x0101, 3, 1, one),
            image_description_row(),
            xmp_row(kind, xmp),
        ];
        tiff_file(true, 0, &ifd0, &[], &[], &[])
    }

    /// [`tiff_with_xmp`] with a BYTE packet one byte over the cap.
    fn tiff_with_big_xmp() -> Vec<u8> {
        let one = vec![1, 0, 0, 0];
        let (tag, kind, _, mut packet) = xmp_row(1, "too big");
        packet.resize(comment::TEXT_LIMIT + 1, b' ');
        let count = u32::try_from(packet.len()).unwrap();
        let ifd0 = [
            (0x0100, 3, 1, one.clone()),
            (0x0101, 3, 1, one),
            image_description_row(),
            (tag, kind, count, packet),
        ];
        tiff_file(true, 0, &ifd0, &[], &[], &[])
    }

    #[test]
    fn an_xmp_packet_over_the_limit_is_not_loaded() {
        let (tags, read) = streamed_tags(&tiff_with_big_xmp());
        assert_eq!(tags.and_then(|tags| tags.xmp), None);
        assert!(read < 128 << 10, "read {read} bytes");
    }

    /// An IFD0 `ImageDescription` row of "tiff image description".
    fn image_description_row() -> Row {
        (0x010e, 2, 23, b"tiff image description\0".to_vec())
    }

    /// An IFD0 tag 700 row typed `kind` holding an XMP packet whose
    /// `dc:description` is `xmp`.
    fn xmp_row(kind: u16, xmp: &str) -> Row {
        let packet = xmp_packet(&xmp_alt("dc:description", xmp)).into_bytes();
        (0x02bc, kind, u32::try_from(packet.len()).unwrap(), packet)
    }

    /// [`cr2_without_a_comment`] with an `ImageDescription` and a BYTE tag 700
    /// XMP packet in IFD0.
    fn cr2_with_xmp() -> Vec<u8> {
        let one = vec![1, 0, 0, 0];
        let dimensions = [(0xa002, 4, 1, one.clone()), (0xa003, 4, 1, one)];
        let ifd0 = [image_description_row(), xmp_row(1, "cr2 xmp description")];
        let mut cr2 = tiff_file(true, 8, &ifd0, &dimensions, &[], &[]);
        cr2[8..16].copy_from_slice(b"CR\x02\x00\0\0\0\0");
        cr2
    }

    /// gl-1612: TagLib#'s combined comment (`CombinedImageTag.Comment`), the
    /// first non-empty one of the XMP tag (an IPTC-IIM caption filling in
    /// for it), the EXIF IFD and the others (a JPEG's COM segment, a PNG's
    /// text keywords). Each case is a photo a stock Jellyfin 12.4 scanned, and
    /// `expected` the `Overview` it stored, but where a case says otherwise.
    #[rstest::rstest]
    #[case::jpeg_xmp("photo.jpg", jpeg_of(&[xmp_app1("xmp description")]), "xmp description")]
    #[case::jpeg_com("photo.jpg", jpeg_of(&[segment(0xfe, b"a jpeg comment")]), "a jpeg comment")]
    #[case::jpeg_xmp_before_exif(
        "photo.jpg",
        jpeg_of(&[comment_segment("exif comment"), xmp_app1("xmp description")]),
        "xmp description"
    )]
    #[case::jpeg_exif_before_com(
        "photo.jpg",
        jpeg_of(&[comment_segment("exif comment"), segment(0xfe, b"com text")]),
        "exif comment"
    )]
    #[case::jpeg_iptc("photo.jpg", jpeg_of(&[iptc_app13(b"iptc caption")]), "iptc caption")]
    #[case::jpeg_iptc_fills_in_for_the_xmp(
        "photo.jpg",
        jpeg_of(&[
            segment(0xe1, &[b"http://ns.adobe.com/xap/1.0/\0".as_slice(), xmp_packet(&xmp_alt("dc:title", "a title")).as_bytes()].concat()),
            iptc_app13(b"iptc caption"),
        ]),
        "iptc caption"
    )]
    #[case::jpeg_xmp_before_the_exif_segment(
        "photo.jpg",
        jpeg_of(&[xmp_app1("xmp description"), comment_segment("exif comment")]),
        "xmp description"
    )]
    #[case::jpeg_the_first_xmp(
        "photo.jpg",
        jpeg_of(&[xmp_app1(""), xmp_app1("second xmp"), segment(0xfe, b"com text")]),
        "com text"
    )]
    #[case::jpeg_the_first_caption_that_holds_one(
        "photo.jpg",
        jpeg_of(&[iptc_app13(b""), iptc_app13(b"second caption")]),
        "second caption"
    )]
    #[case::jpeg_the_first_com(
        "photo.jpg",
        jpeg_of(&[segment(0xfe, b"first comment"), segment(0xfe, b"second comment")]),
        "first comment"
    )]
    #[case::jpeg_an_empty_xmp_description(
        "photo.jpg",
        jpeg_of(&[xmp_app1(""), segment(0xfe, b"com text")]),
        "com text"
    )]
    // Jellyfin reads the caption as Latin-1, "cafÃ© caption", and the COM as
    // UTF-8, "caf\u{fffd} comment": the rule of the EXIF comment (gl-1613).
    #[case::jpeg_a_utf8_iptc_caption("photo.jpg", jpeg_of(&[iptc_app13("caf\u{e9} caption".as_bytes())]), "caf\u{e9} caption")]
    #[case::jpeg_a_latin1_com("photo.jpg", jpeg_of(&[segment(0xfe, b"caf\xe9 comment")]), "caf\u{e9} comment")]
    #[case::png_comment("photo.png", png_of(&[(b"tEXt", b"Comment\0png comment".to_vec())]), "png comment")]
    #[case::png_description_first(
        "photo.png",
        png_of(&[(b"tEXt", b"Comment\0png comment".to_vec()), (b"tEXt", b"Description\0png description".to_vec())]),
        "png description"
    )]
    #[case::png_compressed_comment(
        "photo.png",
        png_of(&[(b"zTXt", [b"Comment\0\0".as_slice(), &zlib(b"compressed comment")].concat())]),
        "compressed comment"
    )]
    // Jellyfin keeps the flags, language and translated keyword before the
    // text, "\0\0\0\0itxt comment": not ported.
    #[case::png_itxt_comment("photo.png", png_of(&[(b"iTXt", b"Comment\0\0\0\0\0itxt comment".to_vec())]), "itxt comment")]
    #[case::png_xmp_first(
        "photo.png",
        png_of(&[
            (b"tEXt", b"Comment\0png comment".to_vec()),
            (b"iTXt", [b"XML:com.adobe.xmp\0\0\0\0\0".as_slice(), xmp_packet(&xmp_alt("dc:description", "png xmp description")).as_bytes()].concat()),
        ]),
        "png xmp description"
    )]
    #[case::png_raw_profile_xmp(
        "photo.png",
        png_of(&[(b"zTXt", [b"Raw profile type xmp\0\0".as_slice(), &zlib(&raw_profile(xmp_packet(&xmp_alt("dc:description", "raw profile xmp")).as_bytes()))].concat())]),
        "raw profile xmp"
    )]
    #[case::tiff_xmp_first(
        "photo.tiff",
        tiff_with_xmp(1, "tiff xmp description"),
        "tiff xmp description"
    )]
    #[case::tiff_undefined_xmp_is_unread(
        "photo.tiff",
        tiff_with_xmp(7, "tiff xmp description"),
        "tiff image description"
    )]
    // Source-read, not measured: a CR2's combined tag allows the IFD tag only.
    #[case::cr2_reads_no_xmp("photo.cr2", cr2_with_xmp(), "tiff image description")]
    // Not upstream's: a packet over the cap is not read (gl-1974).
    #[case::tiff_xmp_over_the_limit_is_unread(
        "photo.tiff",
        tiff_with_big_xmp(),
        "tiff image description"
    )]
    #[tokio::test]
    async fn the_overview_is_the_first_comment_of_every_tag(
        #[case] name: &str,
        #[case] bytes: Vec<u8>,
        #[case] expected: &str,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, name, &bytes);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 1,
            height: 1,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(item.exif_was_read);
        assert_eq!(item.overview.as_deref(), Some(expected));
    }

    /// gl-1973, until the owner decides: Jellyfin 12.4 leaves both photos
    /// alone (`Overview` and `CameraMake` NULL), as TagLib# throws on the
    /// malformed XMP packet and on the compressed iTXt chunk. Ferrofin reads
    /// such a block as holding no comment and the rest of the file as before.
    #[rstest::rstest]
    #[case::a_malformed_xmp_packet(
        "photo.jpg",
        jpeg_of(&[
            exif_segment(
                &[(0x010f, 2, b"ExifMake\0".as_slice())],
                &[(0x9286, 7, b"ASCII\0\0\0exif comment".as_slice())],
            ),
            segment(0xe1, b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF"),
        ]),
        "exif comment",
        Some("ExifMake")
    )]
    #[case::a_compressed_itxt_chunk(
        "photo.png",
        png_of(&[(b"iTXt", [b"Comment\0\x01\0\0\0".as_slice(), &zlib(b"compressed itxt")].concat())]),
        "",
        None
    )]
    #[tokio::test]
    async fn a_block_taglib_refuses_is_read_as_no_comment(
        #[case] name: &str,
        #[case] bytes: Vec<u8>,
        #[case] overview: &str,
        #[case] camera_make: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, name, &bytes);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 1,
            height: 1,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(item.exif_was_read);
        assert_eq!(item.overview.as_deref(), Some(overview));
        assert_eq!(item.exif.camera_make.as_deref(), camera_make);
    }

    /// A little-endian SHORT row of `value`.
    fn short_row(tag: u16, value: u16) -> Row {
        (tag, 3, 1, value.to_le_bytes().to_vec())
    }

    /// A little-endian LONG row of `value`.
    fn long_row(tag: u16, value: u32) -> Row {
        (tag, 4, 1, value.to_le_bytes().to_vec())
    }

    /// A PNG whose IHDR says `width` by `height`, holding `chunks` (type,
    /// data) before its IEND, every CRC right.
    fn png_sized(width: u32, height: u32, chunks: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        let ihdr = [
            &width.to_be_bytes()[..],
            &height.to_be_bytes(),
            &[8, 2, 0, 0, 0],
        ]
        .concat();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(chunk(b"IHDR", &ihdr));
        for (kind, data) in chunks {
            png.extend(chunk(kind, data));
        }
        png.extend(chunk(b"IEND", b""));
        png
    }

    /// A little-endian CR2 of `ifd0` and an Exif IFD of `exif` (see
    /// [`cr2_without_a_comment`]).
    fn cr2(ifd0: &[Row], exif: &[Row]) -> Vec<u8> {
        let mut cr2 = tiff_file(true, 8, ifd0, exif, &[], &[]);
        cr2[8..16].copy_from_slice(b"CR\x02\x00\0\0\0\0");
        cr2
    }

    /// An EXIF block whose `PixelXDimension` and `PixelYDimension` say
    /// `width` by `height`.
    fn exif_sized(width: u32, height: u32) -> Vec<u8> {
        let size = [long_row(0xa002, width), long_row(0xa003, height)];
        tiff_file(true, 0, &[], &size, &[], &[])
    }

    /// gl-1951: a photo's size is its container's, as TagLib#'s `Properties`
    /// are (each reader's `ExtractProperties`), whatever its EXIF and its row
    /// say: a PNG's IHDR, a TIFF's IFD0 `ImageWidth` and `ImageLength`, a
    /// CR2's Exif IFD `PixelXDimension` and `PixelYDimension`.
    #[rstest::rstest]
    #[case::a_png_not_its_exif_size("photo.png", png_sized(3, 2, &[(b"eXIf", exif_sized(4032, 3024))]))]
    #[case::a_png_without_exif("photo.png", png_sized(3, 2, &[]))]
    #[case::a_tiff_not_its_exif_size(
        "photo.tiff",
        tiff_file(
            true,
            0,
            &[short_row(0x0100, 3), long_row(0x0101, 2)],
            &[long_row(0xa002, 4032), long_row(0xa003, 3024)],
            &[],
            &[],
        )
    )]
    #[case::a_tiff_without_an_exif_size(
        "photo.tiff",
        tiff_file(true, 0, &[long_row(0x0100, 3), short_row(0x0101, 2)], &[], &[], &[])
    )]
    #[case::a_cr2_not_its_preview_size(
        "photo.cr2",
        cr2(
            &[long_row(0x0100, 160), long_row(0x0101, 120)],
            &[long_row(0xa002, 3), long_row(0xa003, 2)],
        )
    )]
    #[tokio::test]
    async fn a_photos_size_is_its_containers(#[case] name: &str, #[case] bytes: Vec<u8>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, name, &bytes);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            width: 640,
            height: 480,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(item.exif_was_read);
        assert_eq!((item.width, item.height), (3, 2));
    }

    /// The EXIF of a photo without a size: IFD0's Make "ACME", Software and
    /// Rating, and the Exif IFD's RATIONAL shutter speed of 8 and comment; no
    /// aperture, no model.
    fn camera_rows() -> (Vec<Row>, Vec<Row>) {
        let ifd0 = vec![
            (0x010f, 2, 5, b"ACME\0".to_vec()),
            (0x0131, 2, 10, b"Darktable\0".to_vec()),
            short_row(0x4746, 5),
        ];
        let exif = vec![
            (0x9201, 5, 1, rationals(true, &[(8, 1)])),
            (0x9286, 7, 10, b"ASCII\0\0\0hi".to_vec()),
        ];
        (ifd0, exif)
    }

    /// [`camera_rows`] as an EXIF block (or a TIFF) with `ifd0_extra` in IFD0.
    fn camera_without_a_size(ifd0_extra: &[Row]) -> Vec<u8> {
        let (ifd0, exif) = camera_rows();
        tiff_file(true, 0, &[ifd0_extra, &ifd0].concat(), &exif, &[], &[])
    }

    /// gl-1951: TagLib# opens a photo without a positive size, but its
    /// `Properties` are null, so `PhotoProvider` throws at
    /// `Properties.PhotoWidth` (`PhotoProvider.cs:95`) after assigning the
    /// aperture and shutter speed the EXIF holds (`:77-85`) and the camera
    /// make and model (`:92-93`), and leaves everything else. A stock Jellyfin
    /// 12.4 rescanned a JPEG, a TIFF and a CR2 that way. The size is
    /// then the image processor's (`:152-166`).
    #[rstest::rstest]
    #[case::a_jpeg_without_a_frame_header(
        "photo.jpg",
        [SOI, &segment(0xe1, &[b"Exif\0\0".as_slice(), &camera_without_a_size(&[])].concat()), EOI].concat()
    )]
    #[case::a_jpeg_with_a_zero_width_frame(
        "photo.jpg",
        [
            SOI,
            &segment(0xe1, &[b"Exif\0\0".as_slice(), &camera_without_a_size(&[])].concat()),
            b"\xff\xc0\x00\x0b\x08\x00\x01\x00\x00\x01\x01\x11\x00",
            EOI,
        ]
        .concat()
    )]
    // Its camera tags are its eXIf chunk's, an accepted divergence (gl-1614).
    #[case::a_png_of_no_size("photo.png", png_sized(0, 0, &[(b"eXIf", camera_without_a_size(&[]))]))]
    // Not upstream's: TagLib# throws at a first chunk that is not IHDR, which
    // leaves the photo alone whole; Ferrofin reads it as size-less (gl-1973).
    #[case::a_png_without_an_ihdr_first(
        "photo.png",
        [
            b"\x89PNG\r\n\x1a\n".as_slice(),
            &chunk(b"eXIf", &camera_without_a_size(&[])),
            &chunk(b"IEND", b""),
        ]
        .concat()
    )]
    #[case::a_png_of_no_height("photo.png", png_sized(3, 0, &[(b"eXIf", camera_without_a_size(&[]))]))]
    #[case::a_tiff_without_a_size("photo.tiff", camera_without_a_size(&[]))]
    #[case::a_tiff_of_no_width(
        "photo.tiff",
        camera_without_a_size(&[long_row(0x0100, 0), long_row(0x0101, 2)])
    )]
    #[case::a_tiff_without_a_height("photo.tiff", camera_without_a_size(&[long_row(0x0100, 3)]))]
    // `GetLongValue` reads one SHORT or one LONG, never an array.
    #[case::a_tiff_whose_width_is_two_values(
        "photo.tiff",
        camera_without_a_size(&[(0x0100, 4, 2, [3u32.to_le_bytes(), 3u32.to_le_bytes()].concat()), long_row(0x0101, 2)])
    )]
    #[case::a_tiff_whose_width_is_a_byte(
        "photo.tiff",
        camera_without_a_size(&[(0x0100, 1, 1, vec![3]), long_row(0x0101, 2)])
    )]
    // Its IFD0 size is its preview's.
    #[case::a_cr2_without_a_size("photo.cr2", {
        let (ifd0, exif) = camera_rows();
        cr2(&[&[long_row(0x0100, 160), long_row(0x0101, 120)], ifd0.as_slice()].concat(), &exif)
    })]
    #[tokio::test]
    async fn a_photo_without_a_size_is_read_up_to_its_camera(
        #[case] name: &str,
        #[case] bytes: Vec<u8>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, name, &bytes);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(4, 3)));
        let mut item = PhotoItem {
            path,
            name: Some("kept".into()),
            overview: Some("stale".into()),
            community_rating: Some(3.0),
            exif: PhotoExif {
                aperture: Some(1.4),
                camera_model: Some("stale".into()),
                software: Some("stale".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(!item.exif_was_read);
        assert!(item.exif_partly_read);
        let exif = PhotoExif {
            aperture: Some(1.4),
            shutter_speed: Some(8.0),
            camera_make: Some("ACME".into()),
            camera_model: None,
            software: Some("stale".into()),
            ..Default::default()
        };
        assert_eq!(item.exif, exif);
        assert_eq!(item.name.as_deref(), Some("kept"));
        assert_eq!(item.overview.as_deref(), Some("stale"));
        assert_eq!(item.community_rating, Some(3.0));
        assert_eq!((item.width, item.height), (4, 3));
    }

    /// A partly read photo takes the aperture its EXIF holds over the item's.
    #[tokio::test]
    async fn a_photo_without_a_size_takes_the_aperture_it_holds() {
        let (ifd0, mut exif) = camera_rows();
        exif.push((0x9202, 5, 1, rationals(true, &[(28, 10)])));
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(
            &dir,
            "photo.tiff",
            &tiff_file(true, 0, &ifd0, &exif, &[], &[]),
        );
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(0, 0)));
        let mut item = PhotoItem {
            path,
            exif: PhotoExif {
                aperture: Some(1.4),
                ..Default::default()
            },
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(item.exif_partly_read);
        assert_eq!(item.exif.aperture, Some(2.8));
    }

    /// gl-1986: the fields Jellyfin reads from the packet first are named, so
    /// that a stored one is not cleared; a CR2's packet is not read there.
    #[rstest::rstest]
    #[case::jpeg("photo.jpg", [SOI, &segment(0xe1, &[XMP_APP1, &rated_packet()].concat()), SOF_1X1, EOI].concat(), &["CameraMake", "CommunityRating"])]
    #[case::tiff("photo.tiff", tiff_file(true, 0, &[short_row(0x0100, 3), short_row(0x0101, 2), rated_row()], &[], &[], &[]), &["CameraMake", "CommunityRating"])]
    #[case::a_tiff_without_a_size("photo.tiff", tiff_file(true, 0, &[rated_row()], &[], &[], &[]), &["CameraMake", "CommunityRating"])]
    #[case::png("photo.png", png_sized(3, 2, &[(b"iTXt", [b"XML:com.adobe.xmp\0\0\0\0\0".as_slice(), &rated_packet()].concat())]), &["CameraMake", "CommunityRating"])]
    #[case::a_png_without_a_size("photo.png", png_sized(0, 0, &[]), &[])]
    #[case::cr2("photo.cr2", cr2(&[rated_row()], &[long_row(0xa002, 3), long_row(0xa003, 2)]), &[])]
    #[case::no_packet("photo.jpg", [SOI, SOF_1X1, EOI].concat(), &[])]
    #[tokio::test]
    async fn the_fields_an_xmp_packet_names_are_told(
        #[case] name: &str,
        #[case] bytes: Vec<u8>,
        #[case] fields: &[&str],
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, name, &bytes);
        let provider = PhotoProvider::new(Arc::new(FakeProcessor::reporting(1, 1)));
        let mut item = PhotoItem {
            path,
            ..Default::default()
        };
        provider.fetch(&mut item).await.expect("fetch");
        assert!(item.exif_was_read || item.exif_partly_read);
        assert_eq!(item.kept_fields, fields);
    }

    /// gl-1986: Jellyfin 12.4 stores a PNG's `Software` text; its `eXIf`
    /// chunk's, which only Ferrofin reads (gl-1614), stands before it.
    #[rstest::rstest]
    #[case::its_text(&[(b"tEXt".as_slice(), b"Software\0shot 1.0".to_vec())], Some("shot 1.0"))]
    #[case::an_empty_text(&[(b"tEXt".as_slice(), b"Software\0".to_vec())], None)]
    #[case::its_exif_first(
        &[(b"tEXt".as_slice(), b"Software\0shot 1.0".to_vec()), (b"eXIf".as_slice(), tiff_file(true, 0, &[(0x0131, 2, 3, b"FW\0".to_vec())], &[], &[], &[]))],
        Some("FW")
    )]
    fn a_pngs_software_is_its_exifs_else_its_texts(
        #[case] chunks: &[(&[u8], Vec<u8>)],
        #[case] software: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_temp(&dir, "photo.png", &png_sized(3, 2, chunks));
        let tags = read_exif(&path).expect("opened");
        assert_eq!(tags.exif.software.as_deref(), software);
    }

    /// An XMP packet with a rating and a camera make.
    fn rated_packet() -> Vec<u8> {
        let props = "<xmp:Rating xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\">5</xmp:Rating>\
                     <tiff:Make xmlns:tiff=\"http://ns.adobe.com/tiff/1.0/\">ACME</tiff:Make>";
        xmp_packet(props).into_bytes()
    }

    /// [`rated_packet`] as IFD0's `XMLPacket`.
    fn rated_row() -> Row {
        let packet = rated_packet();
        (0x02bc, 1, u32::try_from(packet.len()).unwrap(), packet)
    }

    /// gl-1951: TagLibSharp 2.3.0's `ReadIHDRChunk` size, `None` for each
    /// field where TagLib# throws instead (gl-1973).
    #[rstest::rstest]
    #[case::the_ihdr_size(png_sized(3, 2, &[]), (Some(3), Some(2)))]
    #[case::a_zero_size(png_sized(0, 0, &[]), (Some(0), Some(0)))]
    #[case::a_width_over_2_31(png_sized(1 << 31, 2, &[]), (None, Some(2)))]
    #[case::cut_inside_the_ihdr(png_sized(3, 2, &[])[..20].to_vec(), (None, None))]
    #[case::an_ihdr_of_another_length(
        [b"\x89PNG\r\n\x1a\n".as_slice(), &chunk(b"IHDR", &[0, 0, 0, 3, 0, 0, 0, 2, 8, 2, 0, 0])].concat(),
        (None, None)
    )]
    #[case::another_chunk_first(
        [b"\x89PNG\r\n\x1a\n".as_slice(), &chunk(b"tEXt", b"Comment\0a comment"), &png_sized(3, 2, &[])[8..]].concat(),
        (None, None)
    )]
    fn a_pngs_size_is_its_first_chunks_ihdr(
        #[case] file: Vec<u8>,
        #[case] size: (Option<i32>, Option<i32>),
    ) {
        assert_eq!(png_size(&mut file.as_slice()), size);
    }
}
