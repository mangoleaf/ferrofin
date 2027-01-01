//! `ImageController` — item, by-name, and user image serving (read side).
//!
//! Ports the *read* surface of Jellyfin's `ImageController`: resolve an item (or
//! a by-name genre/studio/person/artist, or a user profile), find the requested
//! [`ItemImageInfo`] by type (and optional index), and serve its file. The image
//! rows come from `LibraryManager::get_item_images` /
//! `UserManager::get_profile_image`, both backed by real `ferrofin-db` reads.
//!
//! ## Port scope — processed serving
//!
//! Every image request runs through the wired
//! [`ImageProcessor`](ferrofin_traits::drawing::ImageProcessor) (the real
//! `image`-crate encoder at the composition root): the `maxWidth`/`maxHeight`/
//! `width`/`height`/`fillWidth`/`fillHeight`/`format`/`quality`/`blur`/
//! `backgroundColor`/`foregroundLayer` parameters resize, composite and
//! format-convert the bytes, and the positional-parameter URL lifts its
//! `format`/`maxWidth`/`maxHeight` path segments into the same transform. Every
//! request reaches the processor, as `GetImageResult` calls `ProcessImage` on
//! every request; the processor serves the **stored original** when nothing
//! needs changing (`HasDefaultOptions`), and only an unwired processor skips it.
//! When the request names no `format`, the output format is negotiated from the
//! client's `Accept` header exactly as C# `GetClientSupportedFormats` does.
//!
//! TODO(overlays, gl-806): the `percentPlayed`/`unplayedCount` parameters bind
//! and are validated, but their overlays are not drawn — see the TODO on
//! `get_item_image_parametrized` for the port path.
//!
//! A missing item (or by-name item, or user), or an item with no image of the
//! requested type/index, or an image whose file is remote/absent, is a `404` —
//! exactly the contract's not-found outcome. So is a Live TV item's row that is
//! neither a URL nor a file in the internal metadata directory
//! (`live_tv_image_is_servable`). `HEAD` shares each handler with `GET` (the
//! file service is `HEAD`-aware).
//!
//! ## Write side
//!
//! The item-image *write* routes are ported too:
//! `POST`/`DELETE /Items/{itemId}/Images/{imageType}[/{imageIndex}]`. The upload
//! body is base64-encoded image bytes with the MIME type in the `Content-Type`
//! header (Jellyfin's `[AcceptsImageFile]`), decoded via the shared
//! `image_upload` helpers and handed to
//! `ProviderManager::save_image`/`ProviderManager::delete_image`. The
//! provider manager writes the file into the item's metadata folder (the image
//! saver moves it beside the media when the library saves artwork there),
//! records the image row and saves the item; a delete removes the rows, then
//! their local files.

use std::borrow::Cow;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::handler::Handler;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::drawing::ImageFormat;
use ferrofin_model::dto::ImageInfo;
use ferrofin_model::entities::ImageType;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::{
    ImageProcessingOptions, ItemImageInfo, ItemImagesToServe, live_tv_image_is_internal,
};
use ferrofin_traits::page_rules::{
    Badge, badges_of, carries_badges, hide_image, is_badged_image, is_hidden_image,
    is_outdated_image,
};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use uuid::Uuid;

use crate::auth::{AuthenticatedIdentity, RequireAdmin, RequireAuth};
use crate::error::{ApiError, ProblemStatus};
use crate::extract::{
    DotnetGuid, Path, ProblemDetails, Query, RequiredRouteString, RouteParameter, TextBody,
    upload_body_limit,
};
use crate::handlers::image_upload::{decode_base64, try_get_image_extension_from_content_type};
use crate::handlers::items::resolve_user;
use crate::handlers::run_detached;
use crate::handlers::users::UserIdQuery;
use crate::query::{invalid_value, undefined_value};
use crate::state::AppState;

/// Binds a `{imageType}` path segment: `[FromRoute, Required] ImageType`, which
/// MVC hands to `EnumTypeModelBinder` as it does the route `{format}`
/// ([`parse_image_format`]). A member name in any case, a defined number
/// (`0` is `Primary`) or a comma list (ORed: `Primary,Art` is `Art`) binds;
/// an unparseable value or one no member has is the binder's `400`.
fn parse_image_type(raw: &str) -> Result<ImageType, ProblemDetails> {
    use ferrofin_model::json::enums::JsonEnum as _;
    let member = |name: &str| {
        ImageType::members()
            .iter()
            .find(|(member, _)| member.eq_ignore_ascii_case(name))
            .map(|&(_, value)| value)
    };
    match dotnet_enum_parse(raw, member).map(ImageType::from_json_value) {
        Some(ImageType::Unrecognized(_)) => Err(undefined_value("imageType", raw)),
        None => Err(invalid_value("imageType", raw)),
        Some(image_type) => Ok(image_type),
    }
}

/// Port of .NET `Enum.Parse(type, value, ignoreCase: true)` for an `int`-backed
/// enum, whose member names `member` maps to their C# values: each
/// comma-separated part, trimmed, is a member name in any case or an integer,
/// and the parts are bitwise-ORed (see [`bind_image_format`], where every rule
/// was measured). `None` when a part is neither, which is a parse failure;
/// the result may name no member, which the caller decides about.
fn dotnet_enum_parse(text: &str, member: impl Fn(&str) -> Option<i32>) -> Option<i32> {
    let mut combined: i32 = 0;
    for part in text.split(',') {
        let part = part.trim();
        combined |= member(part).or_else(|| part.parse::<i32>().ok())?;
    }
    Some(combined)
}

/// The query parameters accepted by the item and by-name image routes.
///
/// Every field is optional and mirrors Jellyfin's `GetImage*` signature; the
/// size, format, quality and compositing fields drive the
/// [`ImageProcessor`](ferrofin_traits::drawing::ImageProcessor) transform.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageQuery {
    /// Optional explicit image index (query-string form of the route segment),
    /// read by [`Self::query_image_index`] on the routes that declare it.
    #[serde(default)]
    image_index: Option<String>,
    /// The requested output format (`jpg`/`png`/`webp`/…); the original's format
    /// is kept when omitted.
    #[serde(default)]
    format: Option<String>,
    /// Scale so neither dimension exceeds these (aspect-preserving).
    #[serde(default)]
    max_width: Option<i32>,
    #[serde(default)]
    max_height: Option<i32>,
    /// Scale to an exact width/height (aspect-preserving on the given axis).
    #[serde(default)]
    width: Option<i32>,
    #[serde(default)]
    height: Option<i32>,
    /// Scale to fill an exact box (may crop).
    #[serde(default)]
    fill_width: Option<i32>,
    #[serde(default)]
    fill_height: Option<i32>,
    /// JPEG/WebP quality (1–100); 100 when omitted, as `GetImageInternal`.
    #[serde(default)]
    quality: Option<i32>,
    /// Gaussian blur radius.
    #[serde(default)]
    blur: Option<i32>,
    /// A colour the image is drawn over (`SKColor.Parse`), for transparent images.
    #[serde(default)]
    background_color: Option<String>,
    /// A black layer drawn over the image, its opacity `1 - value`.
    #[serde(default)]
    foreground_layer: Option<String>,
    /// Bound as `GetItemImage` declares it, so a malformed value is a `400`; the
    /// overlay is not drawn (gl-806), so a valid one has no effect.
    #[serde(default)]
    #[allow(dead_code)]
    percent_played: Option<f64>,
    /// Bound and dropped like `percent_played` (gl-806).
    #[serde(default)]
    #[allow(dead_code)]
    unplayed_count: Option<i32>,
    /// The image's cache tag (`md5(path+dateModified)`): purely a cache key —
    /// when present the URL is content-addressed, so the response is served
    /// with Jellyfin's immutable caching contract (`Cache-Control`/`ETag`).
    #[serde(default)]
    tag: Option<String>,
    /// Set by the splashscreen route, never bound: `GetSplashscreen` passes
    /// `GetImageResult` no response headers, so it sends no DLNA headers.
    #[serde(skip)]
    without_dlna_headers: bool,
}

impl ImageQuery {
    /// A query naming only a cache `tag` and an output `format`, as the
    /// splashscreen and user-image routes take. Its quality is the fixed 90 of
    /// `GetSplashscreen` and `GetUserImage`.
    pub(crate) fn tagged(tag: Option<String>, format: Option<String>) -> Self {
        Self {
            format,
            tag,
            quality: Some(90),
            ..Self::default()
        }
    }

    /// `[FromQuery] int? imageIndex`, which only the actions with no index in
    /// their route declare: `0` when absent or blank, a `400` when malformed.
    /// The indexed routes never read it, as their actions do not bind it.
    /// It binds as the query binder binds an `int?` (blank is absent, hex
    /// forms are read), only later.
    fn query_image_index(&self) -> Result<i32, ProblemDetails> {
        let Some(raw) = self.image_index.as_deref() else {
            return Ok(0);
        };
        <Option<i32> as serde::Deserialize>::deserialize(crate::query::value::Value::nullable(raw))
            .map(|index| index.unwrap_or(0))
            .map_err(|_| invalid_value("imageIndex", raw))
    }

    /// The splashscreen's query: [`tagged`](Self::tagged), without the DLNA
    /// headers `GetImageInternal` adds to every other image route.
    pub(crate) fn splashscreen(tag: Option<String>, format: Option<String>) -> Self {
        Self {
            without_dlna_headers: true,
            ..Self::tagged(tag, format)
        }
    }
}

/// The formats the *client* said it can decode, in Jellyfin's preference order.
///
/// Port of `ImageController.GetClientSupportedFormats` (v10.11.8
/// `Jellyfin.Api/Controllers/ImageController.cs`): the `Accept` header is
/// comma-split with any `;q=…` parameters stripped, the `?Accept=` query value is
/// consulted as well, and WebP is offered **only** when it is advertised
/// explicitly — `SupportsFormat(…, Webp, acceptAll: false)` means a bare `*/*`
/// does *not* enable it. Gif is the opposite (`acceptAll: true`), so `*/*` does.
///
/// This is what stops Ferrofin handing WebP to a client that never said it could
/// decode WebP (older Android TV / Roku / Kodi image loaders send `Accept: */*`).
fn client_supported_formats(
    headers: &axum::http::HeaderMap,
    accept_param: Option<&str>,
) -> Vec<ImageFormat> {
    let accept = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    // `GetCommaSeparatedValues(Accept)` then "remove charsets etc. (anything
    // after semi-colon)".
    let accept_types: Vec<&str> = accept
        .split(',')
        .map(|t| t.split(';').next().unwrap_or(t).trim())
        .filter(|t| !t.is_empty())
        .collect();

    let mut supports_webp = supports_format(&accept_types, accept_param, ImageFormat::Webp, false);
    if !supports_webp {
        // The C# crosswalk/android WebView quirk: those clients decode WebP
        // without ever advertising it.
        let user_agent = headers
            .get(axum::http::header::USER_AGENT)
            .and_then(crate::auth::header_text)
            .unwrap_or_default()
            .to_ascii_lowercase();
        supports_webp = user_agent.contains("crosswalk") && user_agent.contains("android");
    }

    let mut formats = Vec::with_capacity(4);
    if supports_webp {
        formats.push(ImageFormat::Webp);
    }
    formats.push(ImageFormat::Jpg);
    formats.push(ImageFormat::Png);
    if supports_format(&accept_types, accept_param, ImageFormat::Gif, true) {
        formats.push(ImageFormat::Gif);
    }
    formats
}

/// Port of `ImageController.SupportsFormat`: the format's MIME type is listed in
/// `Accept`, or — `accept_all` only — `*/*` is, or the `?Accept=` query value
/// names the format.
///
/// The MIME comparison is ordinal (C# `IReadOnlyCollection<string>.Contains`),
/// the `?Accept=` comparison is case-insensitive against the lowercased enum
/// member name — note the asymmetry: `Jpg`'s MIME type is `image/jpeg` but its
/// `?Accept=` spelling is `jpg`.
fn supports_format(
    accept_types: &[&str],
    accept_param: Option<&str>,
    format: ImageFormat,
    accept_all: bool,
) -> bool {
    accept_types.contains(&format.mime_type())
        || (accept_all && accept_types.contains(&"*/*"))
        || accept_param.is_some_and(|p| p.eq_ignore_ascii_case(image_format_name(format)))
}

/// The lowercase enum-member spelling of an [`ImageFormat`] — C#
/// `format.ToString().ToLowerInvariant()`, used both by `SupportsFormat` for the
/// `?Accept=` comparison and as the canonical route-segment spelling.
fn image_format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Bmp => "bmp",
        ImageFormat::Gif => "gif",
        ImageFormat::Jpg => "jpg",
        ImageFormat::Png => "png",
        ImageFormat::Webp => "webp",
        ImageFormat::Svg => "svg",
    }
}

/// The `?Accept=` query value, if present.
///
/// Port of `Request.Query[HeaderNames.Accept]`: ASP.NET's query collection is
/// case-insensitive, so any casing of the key matches. The value is compared
/// against bare ASCII format names, so it is taken verbatim (no unescaping).
fn accept_query_param(uri: &axum::http::Uri) -> Option<&str> {
    uri.query()?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        key.eq_ignore_ascii_case("accept").then_some(value)
    })
}

/// The C# integer discriminant of an [`ImageFormat`] — the ordinal ASP.NET's
/// enum binder accepts on the wire and the value `Enum.Parse` ORs together.
fn image_format_ordinal(format: ImageFormat) -> i32 {
    match format {
        ImageFormat::Bmp => 0,
        ImageFormat::Gif => 1,
        ImageFormat::Jpg => 2,
        ImageFormat::Png => 3,
        ImageFormat::Webp => 4,
        ImageFormat::Svg => 5,
    }
}

/// The outcome of .NET's `Enum.Parse(typeof(ImageFormat), value, ignoreCase: true)`.
///
/// The three arms are distinct because the two request arms of the image routes
/// treat them differently — see [`parse_image_format`] (route) and
/// [`bind_query_image_format`] (query).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageFormatBinding {
    /// Parsed, and the result names a declared member.
    Defined(ImageFormat),
    /// Parsed, but the result names no declared member (`(ImageFormat)6`).
    /// `Enum.Parse` happily produces these: any integer is accepted, and a
    /// comma-separated list is bitwise-ORed even on a non-`[Flags]` enum.
    Undefined,
    /// Did not parse at all: neither a member name nor an integer.
    Unparseable,
}

/// Port of `Enum.Parse(typeof(ImageFormat), value, ignoreCase: true)`.
///
/// .NET's enum parser is looser than it looks, and every rule here was measured
/// against a live 10.11.8 (`?format=` on `/Items/{id}/Images/Primary`):
///
/// * leading/trailing whitespace is trimmed (`" 3 "` binds `Png`);
/// * an integer is accepted with a sign and leading zeros (`"+3"`, `"03"`) and
///   is **not** range-checked here (`"-1"`, `"6"` parse fine);
/// * a comma-separated list is parsed part-by-part and bitwise-ORed, even
///   though `ImageFormat` is not `[Flags]` — `"Jpg,Png"` is `2 | 3 == 3`
///   (`Png`), and 10.11.8 really does answer `image/png` for it;
/// * a value that overflows the enum's `Int32` backing store throws inside
///   `Enum.Parse`, i.e. it is a *parse failure*, not an undefined value.
fn bind_image_format(format: &str) -> ImageFormatBinding {
    let Some(combined) = dotnet_enum_parse(format, |part| {
        image_format_member(part).map(image_format_ordinal)
    }) else {
        return ImageFormatBinding::Unparseable;
    };
    ImageFormat::try_from(combined)
        .map_or(ImageFormatBinding::Undefined, ImageFormatBinding::Defined)
}

/// One `ImageFormat` **member name**, matched case-insensitively as
/// `Enum.Parse(..., ignoreCase: true)` does.
fn image_format_member(name: &str) -> Option<ImageFormat> {
    match name.to_ascii_lowercase().as_str() {
        "bmp" => Some(ImageFormat::Bmp),
        "gif" => Some(ImageFormat::Gif),
        "jpg" => Some(ImageFormat::Jpg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::Webp),
        "svg" => Some(ImageFormat::Svg),
        _ => None,
    }
}

/// Binds the **route** `{format}` segment: `[FromRoute, Required] ImageFormat`,
/// which MVC hands to `EnumTypeModelBinder` with
/// `SuppressBindingUndefinedValueToEnumType` left at its default — so an
/// undefined value is a model-binding error just like an unparseable one.
///
/// Measured on 10.11.8: `jpeg`, `bogus`, `-1`, `6` and a value that overflows
/// `Int32` are all `400` (`{"errors":{"format":["The value '-1' is invalid."]}}`),
/// while `jpg`, `JPG`, `5` and `Jpg,Png` bind.
fn parse_image_format(format: &str) -> Result<ImageFormat, ProblemDetails> {
    match bind_image_format(format) {
        ImageFormatBinding::Defined(f) => Ok(f),
        ImageFormatBinding::Undefined => Err(undefined_value("format", format)),
        ImageFormatBinding::Unparseable => Err(invalid_value("format", format)),
    }
}

/// Binds the **query** `?format=` value: `[FromQuery] ImageFormat?`, which is a
/// *nullable* enum and therefore does **not** get `EnumTypeModelBinder`'s
/// undefined-value check. The two arms consequently diverge, and 10.11.8 was
/// measured on every case below:
///
/// * unparseable (`bogus`, `jpeg`, `3.0`, an `Int32` overflow) — the conversion
///   fails, the nullable parameter stays `null`, and the request proceeds with
///   the format **negotiated** from `Accept`: `200`, not `400`;
/// * defined (`png`, `3`, `Jpg,Png`) — that format is used;
/// * undefined (`-1`, `6`, `99`, `Jpg,Png,Webp` = `7`) — the value binds, and
///   then `ImageFormatExtensions.GetMimeType` throws
///   `InvalidEnumArgumentException`. That derives from `ArgumentException`,
///   which `ExceptionMiddleware.GetStatusCode` maps to `400`.
///
/// # Errors
///
/// [`ServiceError::InvalidInput`] for an undefined enum value, mirroring that throw.
fn bind_query_image_format(format: Option<&str>) -> Result<Option<ImageFormat>, ServiceError> {
    let Some(raw) = format else {
        return Ok(None);
    };
    match bind_image_format(raw) {
        ImageFormatBinding::Defined(f) => Ok(Some(f)),
        ImageFormatBinding::Unparseable => Ok(None),
        ImageFormatBinding::Undefined => Err(ServiceError::invalid_input(format!(
            "The value of argument 'format' ({raw}) is invalid for Enum type 'ImageFormat'."
        ))),
    }
}

/// Selects the image of `image_type` at `index` (default `0`) from an item's
/// image rows, mirroring `BaseItem.GetImageInfo(type, index)`.
///
/// Images of a type keep their stored order; the `index`-th one of the requested
/// type is chosen. `None` when the item has no such image.
fn select_image(
    images: &[ItemImageInfo],
    image_type: ImageType,
    index: i32,
) -> Option<&ItemImageInfo> {
    // `GetImages(type).ElementAtOrDefault(index)`: a negative index is no image.
    let index = usize::try_from(index).ok()?;
    images
        .iter()
        .filter(|i| i.image_type == image_type)
        .nth(index)
}

/// Whether a Live TV channel's or programme's `image` may be served: a URL, or
/// a file [`live_tv_image_is_internal`] accepts. A row in the metadata directory
/// whose file is gone stays listed with no size, as upstream lists it, and can
/// be deleted in the image editor.
async fn live_tv_image_is_servable(state: &AppState, image: &ItemImageInfo) -> bool {
    if !image.is_local_file() {
        return true;
    }
    let root = state.config.application_paths().internal_metadata_path();
    live_tv_image_is_internal(&image.path, std::path::Path::new(&root)).await
}

/// `image` with a local path: itself when local, else its downloaded copy
/// (`ImageController.ConvertImageToLocal`), or a `404` when that fails.
async fn local_image<'a>(
    state: &AppState,
    image: &'a ItemImageInfo,
) -> Result<Cow<'a, ItemImageInfo>, ApiError> {
    if image.is_local_file() {
        return Ok(Cow::Borrowed(image));
    }
    let path = state
        .providers
        .cached_remote_image(&image.path)
        .await
        .map_err(|err| {
            ServiceError::not_found(format!(
                "remote image {:?} is unavailable: {err}",
                image.image_type
            ))
        })?;
    Ok(Cow::Owned(ItemImageInfo {
        path,
        ..image.clone()
    }))
}

/// Serves one [`ItemImageInfo`]'s file, or a `404` when it cannot be served.
///
/// This is the shared tail of every image route once an image row is resolved.
/// A remote (`http(s)`) row is served from its local copy, downloaded on first
/// request: `ImageController`'s `if (!imageInfo.IsLocalFile) imageInfo =
/// ConvertImageToLocal(...)`, through [`ProviderManager::cached_remote_image`]
/// (which says why the row itself stays remote). One that cannot be
/// downloaded is a `404` (upstream's exception is a `500`).
///
/// `auto_orient` is `ImageProcessor.ProcessImage`'s photo flag: the image is
/// turned upright from its EXIF orientation, so a photo is re-encoded even when
/// nothing else is asked for, as upstream re-encodes it.
///
/// A request whose tag says the image is [hidden](is_hidden_image) from the user
/// gets a blurred one, or a `404` when it cannot be drawn: never the original.
/// One whose tag says that badges are on it gets those the item has now.
///
/// [`ProviderManager::cached_remote_image`]: ferrofin_traits::providers::ProviderManager::cached_remote_image
pub(crate) async fn serve_image_file(
    state: &AppState,
    item_id: Uuid,
    image: &ItemImageInfo,
    index: i32,
    auto_orient: bool,
    query: &ImageQuery,
    request: Request,
) -> Result<Response, ApiError> {
    if image.path.is_empty() {
        return Err(
            ServiceError::not_found(format!("no file for image {:?}", image.image_type)).into(),
        );
    }
    let local = local_image(state, image).await?;
    let image: &ItemImageInfo = &local;

    // `GetImageResult` runs every request through `ProcessImage`, which serves
    // the original file when nothing needs changing (`HasDefaultOptions`) and
    // re-encodes a quality under 90 or a format the client cannot take.
    let mut serve_path = image.path.clone();
    let mut content_type: Option<String> = None;
    let mut date_modified = image.date_modified;
    let hidden = query.tag.as_deref().is_some_and(is_hidden_image);
    let badges = asked_badges(state, item_id, image, query.tag.as_deref()).await?;
    let outdated = (query.tag.as_deref()).is_some_and(|tag| is_outdated_image(tag, &badges));
    if let Some(processor) = state.image_processor.as_ref() {
        let options = ImageProcessingOptions {
            item_id,
            image: image.clone(),
            image_index: index,
            width: query.width,
            height: query.height,
            max_width: query.max_width,
            max_height: query.max_height,
            fill_width: query.fill_width,
            fill_height: query.fill_height,
            blur: query.blur,
            background_color: query.background_color.clone(),
            foreground_layer: query.foreground_layer.clone(),
            quality: query.quality.unwrap_or(100),
            // C# `GetOutputFormats(format)`: an explicit `format` wins outright,
            // otherwise the list is derived from what the *client* advertised.
            supported_output_formats: bind_query_image_format(query.format.as_deref())?
                .map_or_else(
                    || {
                        client_supported_formats(
                            request.headers(),
                            accept_query_param(request.uri()),
                        )
                    },
                    |f| vec![f],
                ),
            auto_orient,
            hidden,
            badges,
            ..Default::default()
        };
        let processed = processor.process_image(&options).await?;
        serve_path = processed.path;
        content_type = processed.mime_type;
        date_modified = processed.date_modified;
    }
    if hidden && serve_path == image.path {
        return Err(ServiceError::not_found(format!(
            "image {:?} cannot be drawn blurred",
            image.image_type
        ))
        .into());
    }
    let headers = ImageHeaders {
        dlna: !query.without_dlna_headers,
        date_modified,
    };

    // ── Jellyfin's image caching contract (C# `GetImageResult`) ─────────────
    // Posters are requested with `?tag=md5(path+dateModified)` — a content
    // hash, so a tagged URL is immutable. Jellyfin answers `Cache-Control:
    // public, max-age=31536000, immutable` + `ETag: "<tag>"`, which is what
    // lets clients (Android TV image loaders especially) paint a library grid
    // from their local disk cache with zero network. Without these headers
    // every library visit re-fetches every poster — visible slow pop-in.
    // `Request.Headers[CacheControl].Contains("no-cache")`: one header value
    // that is exactly `no-cache` (`no-cache, max-age=0` is not, measured on 12.4).
    let no_cache = outdated
        || request
            .headers()
            .get_all(axum::http::header::CACHE_CONTROL)
            .iter()
            .any(|v| v == "no-cache");
    let tag = query.tag.as_deref().filter(|t| !t.is_empty());

    // `GetImageResult`'s own validation, after `ProcessImage` as upstream's,
    // and skipped under `no-cache`.
    if !no_cache && is_fresh(request.headers(), tag, headers.date_modified) {
        return Ok(not_modified(content_type.as_deref(), tag, &headers));
    }

    // Image validators belong to the tag-based contract above. ServeFile's
    // metadata ETag is a different identity and must not decide these requests.
    // `GetImageResult` answers with `PhysicalFile`, whose range processing is
    // off: a `Range` is ignored and no `Accept-Ranges` is sent. It also
    // ignores an `If-Modified-Since` in the future (measured on 12.4).
    let mut request = request;
    let request_headers = request.headers_mut();
    request_headers.remove(axum::http::header::IF_MATCH);
    request_headers.remove(axum::http::header::IF_NONE_MATCH);
    request_headers.remove(axum::http::header::RANGE);
    if request_headers
        .get(axum::http::header::IF_MODIFIED_SINCE)
        .and_then(|v| httpdate::parse_http_date(v.to_str().ok()?).ok())
        .is_some_and(|since| since > std::time::SystemTime::now())
    {
        request_headers.remove(axum::http::header::IF_MODIFIED_SINCE);
    }
    let Ok(response) = ServeFile::new(&serve_path).oneshot(request).await;
    let mut response = response.map(Body::new);
    // The processor may have converted the format, so trust its MIME over the
    // extension `ServeFile` guessed.
    if let Some(mime) = content_type
        && let Ok(value) = axum::http::HeaderValue::from_str(&mime)
    {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, value);
    }
    response.headers_mut().remove(axum::http::header::ETAG);
    response
        .headers_mut()
        .remove(axum::http::header::ACCEPT_RANGES);
    served_file_last_modified(response.headers_mut(), &serve_path).await;
    append_image_cache_headers(response.headers_mut(), no_cache, tag, &headers);
    Ok(response)
}

/// The badges to draw on `image` of an item, when its `tag` asks for them.
async fn asked_badges(
    state: &AppState,
    item_id: Uuid,
    image: &ItemImageInfo,
    tag: Option<&str>,
) -> Result<Vec<Badge>, ServiceError> {
    match &state.page_rules {
        Some(rules) if carries_badges(image.image_type) && tag.is_some_and(is_badged_image) => {
            Ok(badges_of(&rules.in_effect().await?, item_id))
        }
        _ => Ok(Vec::new()),
    }
}

/// `GetImageResult`'s two `304` checks: an `If-None-Match` naming the tag,
/// quoted or not, then an `If-Modified-Since` at or after `ProcessImage`'s
/// date. Upstream reads the header as local time (`DateTime.TryParse`); it is
/// compared in UTC here.
fn is_fresh(
    request: &axum::http::HeaderMap,
    tag: Option<&str>,
    date_modified: chrono::DateTime<chrono::Utc>,
) -> bool {
    let header = |name| {
        request
            .get(name)
            .and_then(|v: &axum::http::HeaderValue| v.to_str().ok())
    };
    if let Some(tag) = tag
        && let Some(if_none_match) = header(axum::http::header::IF_NONE_MATCH)
        && (if_none_match == format!("\"{tag}\"") || if_none_match == tag)
    {
        return true;
    }
    header(axum::http::header::IF_MODIFIED_SINCE)
        .and_then(|since| httpdate::parse_http_date(since).ok())
        .is_some_and(|since| date_modified <= chrono::DateTime::<chrono::Utc>::from(since))
}

/// The empty `304` [`is_fresh`] allows. `GetImageResult` sets the content type
/// and `Last-Modified` before it answers, so the `304` carries them beside the
/// caching headers.
fn not_modified(content_type: Option<&str>, tag: Option<&str>, headers: &ImageHeaders) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = axum::http::StatusCode::NOT_MODIFIED;
    if let Some(value) = content_type.and_then(|mime| axum::http::HeaderValue::from_str(mime).ok())
    {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, value);
    }
    append_image_cache_headers(response.headers_mut(), false, tag, headers);
    response
}

/// `PhysicalFile`'s `Last-Modified`, the served file's, on a `ServeFile` answer
/// that has none (its `412`).
async fn served_file_last_modified(headers: &mut axum::http::HeaderMap, path: &str) {
    if headers.contains_key(axum::http::header::LAST_MODIFIED) {
        return;
    }
    if let Ok(modified) = tokio::fs::metadata(path)
        .await
        .and_then(|meta| meta.modified())
        && let Ok(value) = axum::http::HeaderValue::from_str(&httpdate::fmt_http_date(modified))
    {
        headers.insert(axum::http::header::LAST_MODIFIED, value);
    }
}

/// What [`append_image_cache_headers`] needs beyond the request.
struct ImageHeaders {
    /// Whether to send `GetImageInternal`'s two DLNA headers.
    dlna: bool,
    /// `ProcessImage`'s date: the original's, or the cached encode's write time.
    date_modified: chrono::DateTime<chrono::Utc>,
}

/// Appends the caching/metadata headers of C# `GetImageResult` to an image
/// response: `Cache-Control` (immutable year-long for tagged, content-addressed
/// URLs; `public` otherwise; `no-cache` mirrored back when the client sent it),
/// `ETag` from the tag, plus `Age`, `Vary: Accept` and, when nothing set one
/// yet (the `304` of [`not_modified`]), `ProcessImage`'s date as `Last-Modified`.
fn append_image_cache_headers(
    headers: &mut axum::http::HeaderMap,
    no_cache: bool,
    tag: Option<&str>,
    meta: &ImageHeaders,
) {
    use axum::http::HeaderValue;
    use axum::http::header;

    // C# `GetImageInternal` builds these two into `responseHeaders` and
    // `GetImageResult` appends them before the caching branch, so they are on
    // every image response — cached, uncached and `304` alike, except the
    // splashscreen's, which passes none. HTTP header names are
    // case-insensitive; Jellyfin spells them `transferMode.dlna.org` /
    // `realTimeInfo.dlna.org`.
    if meta.dlna {
        headers.insert(
            axum::http::HeaderName::from_static("transfermode.dlna.org"),
            HeaderValue::from_static("Interactive"),
        );
        headers.insert(
            axum::http::HeaderName::from_static("realtimeinfo.dlna.org"),
            HeaderValue::from_static("DLNA.ORG_TLAG=*"),
        );
    }

    // `Age`, `Vary` and the disposition come before the caching branch, so
    // `no-cache` answers carry them too (measured on 12.4).
    let age_secs = (chrono::Utc::now() - meta.date_modified)
        .num_seconds()
        .max(0);
    if let Ok(value) = HeaderValue::from_str(&age_secs.to_string()) {
        headers.insert(header::AGE, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Accept"));
    // C# sends `attachment` on image responses; harmless to image loaders
    // (they ignore disposition) and kept for header parity.
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment"),
    );
    if !headers.contains_key(header::LAST_MODIFIED)
        && let Ok(value) = HeaderValue::from_str(
            &meta
                .date_modified
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string(),
        )
    {
        headers.insert(header::LAST_MODIFIED, value);
    }

    if no_cache {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
        headers.insert(
            header::PRAGMA,
            HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
        return;
    }

    // 31536000 = 365 days, the C# `TimeSpan.FromDays(365)` for tagged URLs —
    // safe because the tag is a content hash: a changed image gets a new URL.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if tag.is_some() {
            "public, max-age=31536000, immutable"
        } else {
            "public"
        }),
    );
    if let Some(tag) = tag
        && let Ok(value) = HeaderValue::from_str(&format!("\"{tag}\""))
    {
        headers.insert(header::ETAG, value);
    }
}

/// Resolves an item's images, selects the requested one, and serves it.
///
/// The shared body of the item and by-name image routes: `item_id` is the
/// resolved item (real item id or by-name item id), `image_type`/`index` select
/// the image, and a missing item image is a `404`.
///
/// User-addressed handlers authorize before calling this helper. Once authorized,
/// image rows are read first and the item only on a miss, whose `404` names it as
/// `GetImageInternal`'s does, unless the caller has the row (`item`). An image row cannot outlive its item — the
/// `BaseItemImageInfos.ItemId` foreign key cascades and the runtime pools run
/// with `foreign_keys = ON` — so a matched row already proves the item exists,
/// and the served path pays one query instead of two.
async fn serve_item_image(
    state: &AppState,
    item_id: Uuid,
    image_type: ImageType,
    index: i32,
    query: &ImageQuery,
    request: Request,
    item: Option<BaseItemEntity>,
) -> Result<Response, ApiError> {
    // Chapter thumbnails live on the chapter rows, not in the item's image
    // rows (port of `BaseItem.GetImageInfo(ImageType.Chapter, index)`).
    let chapter_image = if image_type == ImageType::Chapter {
        state.library.get_chapter_image(item_id, index).await?
    } else {
        None
    };
    let ItemImagesToServe {
        images,
        auto_orient,
        live_tv,
    } = if chapter_image.is_some() {
        ItemImagesToServe::default()
    } else {
        state.library.get_item_images_to_serve(item_id).await?
    };
    let image = chapter_image
        .as_ref()
        .or_else(|| select_image(&images, image_type, index));
    if let Some(image) = image
        && (!live_tv || live_tv_image_is_servable(state, image).await)
    {
        return serve_image_file(state, item_id, image, index, auto_orient, query, request).await;
    }
    let item = match item {
        Some(item) => item,
        None => state
            .library
            .get_item_by_id(item_id)
            .await?
            .ok_or(ApiError::Problem(ProblemStatus::NotFound))?,
    };
    Err(ApiError::NotFound(format!(
        "{} does not have an image of type {image_type:?}",
        item.name.unwrap_or_default()
    )))
}

/// Resolve authenticated item access even on image-cache hits. Anonymous
/// image requests retain the existing public lookup and authentication policy.
/// A nil id is `GetItemById`'s throw for either. Returns the row it read.
async fn authorize_image_item(
    state: &AppState,
    id: Uuid,
    auth: Result<AuthenticatedIdentity, ApiError>,
) -> Result<Option<BaseItemEntity>, ApiError> {
    super::user_library::reject_nil_item_id(id)?;
    match auth.ok().and_then(|auth| auth.0.user) {
        Some(user) => require_item(state, id, Some(&user)).await.map(Some),
        None => Ok(None),
    }
}

/// `GET`/`HEAD /Items/{itemId}/Images/{imageType}` — serve an item's image.
///
/// Port of `ImageController.GetItemImage`. A missing item or image is a `404`.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/Images/{imageType}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("imageType" = String, Path, description = "The image type"),
    ),
    responses(
        (status = 200, description = "Image stream returned"),
        (status = 404, description = "Item or image not found"),
    ),
    tag = "ferrofin"
)]
async fn get_item_image(
    State(state): State<AppState>,
    auth: Result<AuthenticatedIdentity, ApiError>,
    Path((DotnetGuid(item_id), image_type)): Path<(DotnetGuid, String)>,
    Query(query): Query<ImageQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let image_type = parse_image_type(&image_type)?;
    let index = query.query_image_index()?;
    let item = authorize_image_item(&state, item_id, auth).await?;
    serve_item_image(&state, item_id, image_type, index, &query, request, item).await
}

/// `GET`/`HEAD /Items/{itemId}/Images/{imageType}/{imageIndex}` — indexed variant.
///
/// Port of `ImageController.GetItemImageByIndex`: the index is the route's, and
/// the query's `imageIndex` is not read.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/Images/{imageType}/{imageIndex}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("imageType" = String, Path, description = "The image type"),
        ("imageIndex" = i32, Path, description = "The image index"),
    ),
    responses(
        (status = 200, description = "Image stream returned"),
        (status = 404, description = "Item or image not found"),
    ),
    tag = "ferrofin"
)]
async fn get_item_image_by_index(
    State(state): State<AppState>,
    auth: Result<AuthenticatedIdentity, ApiError>,
    Path((DotnetGuid(item_id), image_type, image_index)): Path<(DotnetGuid, String, String)>,
    Query(query): Query<ImageQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let image_index: i32 = crate::query::bind_route_number(&image_index, "imageIndex")?;
    let image_type = parse_image_type(&image_type)?;
    let item = authorize_image_item(&state, item_id, auth).await?;
    serve_item_image(
        &state,
        item_id,
        image_type,
        image_index,
        &query,
        request,
        item,
    )
    .await
}

/// `GET`/`HEAD` for the fully-parametrized item-image alias
/// `/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}`.
///
/// Port of Jellyfin's positional-parameter image URL (used by some clients that
/// bake the transform into the path). Every segment binds exactly as C#
/// `GetItemImage2`/`HeadItemImage2` binds it — `[FromRoute, Required] int
/// imageIndex`, `ImageFormat format`, `int maxWidth`, `int maxHeight`, `double
/// percentPlayed`, `int unplayedCount` — so an unbindable value is a
/// model-binding failure (`400`), never a silent fallback to an unrequested
/// format, and a blank `tag` is the binder's `400` too ([`ImageTag`]). The
/// route's `format`, `maxWidth`, `maxHeight` and `tag` are passed on as given, as
/// `GetImageInternal` receives them: a `0` size is a size, which
/// `HasDefaultOptions` counts, and a tag of `0` is a tag. The transforms the path
/// does not carry come from the query string ([`PositionalImageQuery`]), the only
/// query members `GetItemImage2` declares, so a same-named query parameter of a
/// route member is never read.
///
/// TODO(overlays): `percentPlayed`/`unplayedCount` bind and are validated, but
/// the overlays themselves are not drawn yet — Jellyfin renders them in
/// `Jellyfin.Drawing.Skia/PercentPlayedDrawer.cs` and `UnplayedCountIndicator.cs`.
/// Porting them needs a compositing pass in `ferrofin-drawing` and, for the
/// unplayed-count badge, a text rasteriser plus a bundled font (a new workspace
/// dependency, so an owner call). Until then the two values are deliberately not
/// forwarded into [`ImageProcessingOptions`], so the cache key and the served
/// bytes stay honest about what was actually drawn.
#[allow(clippy::type_complexity)]
async fn get_item_image_parametrized(
    State(state): State<AppState>,
    auth: Result<AuthenticatedIdentity, ApiError>,
    Path((
        DotnetGuid(item_id),
        image_type,
        image_index,
        _,
        format,
        max_width,
        max_height,
        percent_played,
        unplayed_count,
    )): Path<(
        DotnetGuid,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
    )>,
    RequiredRouteString(tag, _): RequiredRouteString<ImageTag>,
    Query(transforms): Query<PositionalImageQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let image_type = parse_image_type(&image_type)?;
    let image_index: i32 = crate::query::bind_route_number(&image_index, "imageIndex")?;
    let format = parse_image_format(&format)?;
    let max_width: i32 = crate::query::bind_route_number(&max_width, "maxWidth")?;
    let max_height: i32 = crate::query::bind_route_number(&max_height, "maxHeight")?;
    // Bound and validated for parity with the C# route parameters; see the
    // overlay TODO on this handler for why they are not forwarded yet.
    let _percent_played: f64 = crate::query::bind_route_number(&percent_played, "percentPlayed")?;
    let _unplayed_count: i32 = crate::query::bind_route_number(&unplayed_count, "unplayedCount")?;
    let query = ImageQuery {
        format: Some(image_format_name(format).to_owned()),
        max_width: Some(max_width),
        max_height: Some(max_height),
        tag: Some(tag),
        width: transforms.width,
        height: transforms.height,
        quality: transforms.quality,
        fill_width: transforms.fill_width,
        fill_height: transforms.fill_height,
        blur: transforms.blur,
        background_color: transforms.background_color,
        foreground_layer: transforms.foreground_layer,
        ..ImageQuery::default()
    };
    let item = authorize_image_item(&state, item_id, auth).await?;
    serve_item_image(
        &state,
        item_id,
        image_type,
        image_index,
        &query,
        request,
        item,
    )
    .await
}

/// `{tag}`, the `[FromRoute, Required] string` of `GetItemImage2`: a blank one
/// is the binder's `400` (measured on 12.4); any other is a tag, `0` included.
struct ImageTag;

impl RouteParameter for ImageTag {
    const NAME: &'static str = "tag";
}

/// The query members `GetItemImage2` declares: the transforms its route does
/// not carry, as [`ImageQuery`] binds them. The action's other members are
/// route members, so a same-named query parameter, even a malformed one, is not
/// read (measured on 12.4).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PositionalImageQuery {
    width: Option<i32>,
    height: Option<i32>,
    quality: Option<i32>,
    fill_width: Option<i32>,
    fill_height: Option<i32>,
    blur: Option<i32>,
    background_color: Option<String>,
    foreground_layer: Option<String>,
}

/// `GET /Items/{itemId}/Images` — the item's image infos.
///
/// Port of `ImageController.GetItemImageInfos`: brings the item's images up to
/// date first (`UpdateImagesAsync`, not forced, through
/// [`ProviderManager::update_outdated_images`](ferrofin_traits::providers::ProviderManager::update_outdated_images)),
/// then projects each image row it read into an [`ImageInfo`] DTO. Multi-image
/// types carry a per-type index (mirroring C#'s `AllowsMultipleImages`
/// grouping); single-image types carry `None`. A missing item is a `404`.
#[utoipa::path(
    get,
    path = "/Items/{itemId}/Images",
    params(("itemId" = String, Path, description = "The item id")),
    responses(
        (status = 400, description = "A nil item id"),
        (status = 200, description = "Item images returned"),
        (status = 404, description = "Item not found"),
    ),
    tag = "ferrofin"
)]
async fn get_item_image_infos(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Path(DotnetGuid(item_id)): Path<DotnetGuid>,
) -> Result<axum::Json<Vec<ImageInfo>>, ApiError> {
    super::user_library::reject_nil_item_id(item_id)?;
    let item = state
        .library
        .get_item_by_id_for_user(item_id, auth.user.as_deref())
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    let mut images = state.library.get_item_images(item_id).await?;
    // `UpdateImagesAsync` (not forced) first, unless there is nothing to list.
    // The list keeps the rows read before it, each as measured, so a row whose
    // file is gone is listed this once.
    if !images.is_empty() && state.providers.update_outdated_images(item_id).await? {
        let mut updated = state.library.get_item_images(item_id).await?;
        for image in &mut images {
            if let Some(at) = updated
                .iter()
                .position(|row| row.image_type == image.image_type && row.path == image.path)
            {
                *image = updated.remove(at);
            }
        }
    }
    let mut hidden = Vec::new();
    if is_live_tv_item(&item) {
        for image in &images {
            if !live_tv_image_is_servable(&state, image).await {
                hidden.push(image);
            }
        }
    }
    let mut infos = project_image_infos(
        &images,
        &hidden,
        state.image_processor.as_deref(),
        item.path.as_deref(),
    )
    .await;
    let hidden = crate::hidden::hidden_items(&state, auth.user.as_deref(), &[item_id]).await?;
    if let Some((_, hidden)) = hidden.get(&item_id) {
        for info in &mut infos {
            if hidden.title {
                // Pictures beside a video are called like it.
                info.path = None;
            }
            if hidden.images
                && let Some(tag) = &mut info.image_tag
            {
                hide_image(tag);
            }
        }
    }
    Ok(axum::Json(infos))
}

/// Whether `item` is a Live TV channel or programme.
fn is_live_tv_item(item: &BaseItemEntity) -> bool {
    matches!(
        BaseItemKind::from_stored_type_name(&item.type_),
        Some(BaseItemKind::LiveTvChannel | BaseItemKind::LiveTvProgram)
    )
}

/// Projects an item's image rows into the [`ImageInfo`] list the API returns.
///
/// Single-instance types (everything except Backdrop/Chapter) get a `None`
/// index; multi-instance types are numbered from `0` in stored order, matching
/// Jellyfin's `GetItemImageInfos` two-pass grouping. Width/height of `0` (the
/// "unknown" sentinel) are nulled out, as in `GetImageInfo`. `item_path` is
/// the item's path as the library read it (expanded), which every tag hashes.
/// `hidden` rows are left out but keep their place in the numbering, so an
/// index stays the one the image routes and the item's tags use.
async fn project_image_infos(
    images: &[ItemImageInfo],
    hidden: &[&ItemImageInfo],
    processor: Option<&dyn ferrofin_traits::drawing::ImageProcessor>,
    item_path: Option<&str>,
) -> Vec<ImageInfo> {
    let mut list = Vec::with_capacity(images.len());
    for image in images {
        if !ferrofin_traits::library::image_type_allows_multiple(image.image_type)
            && !hidden.contains(&image)
        {
            list.push(image_info_dto(image, None, processor, item_path).await);
        }
    }
    for multi_type in [ImageType::Backdrop, ImageType::Chapter] {
        for (index, image) in images
            .iter()
            .filter(|i| i.image_type == multi_type)
            .enumerate()
        {
            if hidden.contains(&image) {
                continue;
            }
            list.push(
                image_info_dto(
                    image,
                    Some(i32::try_from(index).unwrap_or(0)),
                    processor,
                    item_path,
                )
                .await,
            );
        }
    }
    list
}

/// Builds one [`ImageInfo`] DTO from an image row and its optional index.
///
/// When an [`ImageProcessor`](ferrofin_traits::drawing::ImageProcessor) is present
/// the cache tag (`GetImageCacheTag(item, info)`: md5 of the ITEM's path +
/// the image's mtime ticks) is computed exactly as `DtoService` does for
/// `ImageTags`; processor failures are tolerated (logged-and-skipped in C#)
/// and a `None` tag is emitted.
async fn image_info_dto(
    image: &ItemImageInfo,
    image_index: Option<i32>,
    processor: Option<&dyn ferrofin_traits::drawing::ImageProcessor>,
    item_path: Option<&str>,
) -> ImageInfo {
    let (width, height) = if image.width > 0 && image.height > 0 {
        (Some(image.width), Some(image.height))
    } else {
        (None, None)
    };
    // Size is the on-disk file length, stat'd at projection time (Jellyfin's GetImageInfo does the
    // same: `length = fileInfo.Length` for local files). Remote/missing files report 0.
    //
    // The stat goes through `tokio::fs` (i.e. the blocking pool), never `std::fs` inline: this
    // runs once per image row inside `GET /Items/{itemId}/Images`, and on network-backed media
    // (NFS/SMB) a cold stat can park the calling worker thread for seconds.
    let size = if image.is_local_file() {
        tokio::fs::metadata(&image.path)
            .await
            .ok()
            .and_then(|m| i64::try_from(m.len()).ok())
            .unwrap_or(0)
    } else {
        0
    };
    let image_tag = match processor {
        Some(processor) => processor
            .get_image_cache_tag(item_path, image)
            .await
            .ok()
            .flatten(),
        None => None,
    };
    ImageInfo {
        image_type: image.image_type,
        image_index,
        image_tag,
        path: Some(image.path.clone()),
        blur_hash: image.blur_hash.clone(),
        height,
        width,
        size,
    }
}

/// Serves a by-name item's image after resolving it by kind + name.
///
/// The shared body of the Genres/Studios/Persons/Artists/`MusicGenres` image
/// routes. A missing by-name item is a `404`.
async fn serve_named_image(
    state: &AppState,
    kind: BaseItemKind,
    name: &str,
    image_type: ImageType,
    index: i32,
    query: &ImageQuery,
    request: Request,
) -> Result<Response, ApiError> {
    let item = state
        .library
        .get_named_item(kind, name)
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    let item_id = Uuid::parse_str(&item.id)
        .map_err(|e| ServiceError::backend(format!("bad by-name id: {e}")))?;
    serve_item_image(
        state,
        item_id,
        image_type,
        index,
        query,
        request,
        Some(item),
    )
    .await
}

/// `{name}`, the `[FromRoute, Required] string` of the by-name image routes,
/// registered as `{name}` (Persons, Studios).
struct ImageName;

impl RouteParameter for ImageName {
    const NAME: &'static str = "name";
}

/// [`ImageName`] on the Genres and `MusicGenres` routes, registered as
/// `{genreName}`.
struct GenreImageName;

impl RouteParameter for GenreImageName {
    const NAME: &'static str = "name";
    const ROUTE_NAME: &'static str = "genreName";
}

/// [`ImageName`] on the Artists route, registered as `{itemId}`.
struct ArtistImageName;

impl RouteParameter for ArtistImageName {
    const NAME: &'static str = "name";
    const ROUTE_NAME: &'static str = "itemId";
}

/// Builds a `GET`/`HEAD` handler pair for a by-name image controller of `kind`,
/// binding the name through the `$name` [`RouteParameter`].
///
/// Each by-name controller (Genres, Studios, Persons, Artists, `MusicGenres`) has
/// the same two routes — `…/{name}/Images/{imageType}` and the `/{imageIndex}`
/// variant — differing only in the resolved [`BaseItemKind`]. This macro emits
/// both handlers so the six controllers reuse one code path instead of copying
/// it, matching the shared `GetImageInternal` fan-in in C#.
macro_rules! by_name_image_handlers {
    ($kind:expr, $name:ty, $base:ident, $indexed:ident) => {
        // The Artists controller exposes only the indexed route, so its `$base`
        // handler is generated-but-unused; the others use both. One `allow`
        // keeps the shared macro simple rather than forking it per controller.
        #[allow(dead_code)]
        async fn $base(
            State(state): State<AppState>,
            RequiredRouteString(name, _): RequiredRouteString<$name>,
            Path((_, image_type)): Path<(String, String)>,
            Query(query): Query<ImageQuery>,
            request: Request,
        ) -> Result<Response, ApiError> {
            let image_type = parse_image_type(&image_type)?;
            let index = query.query_image_index()?;
            serve_named_image(&state, $kind, &name, image_type, index, &query, request).await
        }

        async fn $indexed(
            State(state): State<AppState>,
            RequiredRouteString(name, _): RequiredRouteString<$name>,
            Path((_, image_type, image_index)): Path<(String, String, String)>,
            Query(query): Query<ImageQuery>,
            request: Request,
        ) -> Result<Response, ApiError> {
            let image_index: i32 = crate::query::bind_route_number(&image_index, "imageIndex")?;
            let image_type = parse_image_type(&image_type)?;
            serve_named_image(
                &state,
                $kind,
                &name,
                image_type,
                image_index,
                &query,
                request,
            )
            .await
        }
    };
}

by_name_image_handlers!(
    BaseItemKind::Genre,
    GenreImageName,
    get_genre_image,
    get_genre_image_by_index
);
by_name_image_handlers!(
    BaseItemKind::MusicGenre,
    GenreImageName,
    get_music_genre_image,
    get_music_genre_image_by_index
);
by_name_image_handlers!(
    BaseItemKind::Studio,
    ImageName,
    get_studio_image,
    get_studio_image_by_index
);
by_name_image_handlers!(
    BaseItemKind::Person,
    ImageName,
    get_person_image,
    get_person_image_by_index
);
by_name_image_handlers!(
    BaseItemKind::MusicArtist,
    ArtistImageName,
    get_artist_image,
    get_artist_image_by_index
);

/// The whole query `GetUserImage` binds: `[FromQuery] Guid? userId`, `string?
/// tag` and `ImageFormat? format`. A size or a quality in the URL is not a
/// member, so it has no effect and a malformed one is not a `400`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserImageQuery {
    /// The target user; defaults to the caller.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    user_id: Option<Uuid>,
    /// The image's cache tag, as [`ImageQuery::tag`].
    #[serde(default)]
    tag: Option<String>,
    /// The requested output format, as [`ImageQuery::format`].
    #[serde(default)]
    format: Option<String>,
}

/// The query members `GetUserImageLegacy` and `GetUserImageByIndexLegacy` share.
///
/// Both pass `tag` and `format` on to `GetUserImage` and drop the rest, but
/// ASP.NET binds what an action declares: a malformed number here is
/// `[ApiController]`'s `400`, and a valid one has no effect. `backgroundColor`
/// and `foregroundLayer` are strings, which cannot fail to bind, so they are
/// left out.
#[allow(dead_code)] // Only the binder reads the dropped members.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LegacyUserImageQuery {
    tag: Option<String>,
    format: Option<String>,
    max_width: Option<i32>,
    max_height: Option<i32>,
    percent_played: Option<f64>,
    unplayed_count: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
    quality: Option<i32>,
    fill_width: Option<i32>,
    fill_height: Option<i32>,
    blur: Option<i32>,
}

impl LegacyUserImageQuery {
    /// What the action passes on to `GetUserImage`, with the route's `userId`.
    fn for_user(self, user_id: Uuid) -> UserImageQuery {
        UserImageQuery {
            user_id: Some(user_id),
            tag: self.tag,
            format: self.format,
        }
    }
}

/// `[FromQuery] int? imageIndex` as the action's only query member: what
/// `DeleteItemImage` declares, and what `GetUserImageLegacy` binds and drops. The
/// indexed forms take it from the route, so there `?imageIndex=x` is not read.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ImageIndexQuery {
    image_index: Option<i32>,
}

/// `DeleteUserImageLegacy`'s `[FromQuery] int? index = null`, bound and dropped.
/// It is the only query member of the four legacy upload and delete forms.
#[allow(dead_code)] // Only the binder reads it.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LegacyDeleteIndexQuery {
    index: Option<i32>,
}

/// `GET`/`HEAD /UserImage` — serve a user's profile image.
///
/// Port of `ImageController.GetUserImage`. The user is the `userId` query
/// parameter or the authenticated caller; a nil effective user is a `400`, a
/// user with no profile image (or an unresolvable/remote path) is a `404`.
/// Upstream passes `GetImageInternal` no sizes and a quality of 90, which is
/// [`ImageQuery::tagged`], and `GetImageResult` calls `ProcessImage` on every
/// request, which re-encodes a source format the client's output formats do not
/// list.
#[utoipa::path(
    get,
    path = "/UserImage",
    params(("userId" = Option<String>, Query, description = "The user id")),
    responses(
        (status = 200, description = "Image stream returned"),
        (status = 400, description = "User id not provided"),
        (status = 404, description = "User or image not found"),
    ),
    tag = "ferrofin"
)]
async fn get_user_image(
    State(state): State<AppState>,
    auth: Result<AuthenticatedIdentity, ApiError>,
    Query(query): Query<UserImageQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    // Jellyfin exposes profile images on the unauthenticated login screen.
    // An explicit id is public; without one, use the authenticated caller.
    let user_id = query
        .user_id
        .or_else(|| auth.ok().map(|AuthenticatedIdentity(info)| info.user_id()))
        .filter(|id| !id.is_nil())
        .ok_or_else(|| ApiError::BadRequest("UserId is required if unauthenticated".to_owned()))?;
    state
        .users
        .get_user_by_id(user_id)
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    let image = state
        .users
        .get_profile_image(user_id)
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))?;
    let query = ImageQuery::tagged(query.tag, query.format);
    serve_image_file(&state, user_id, &image, 0, false, &query, request).await
}

/// `POST /UserImage` — upload a user's profile image.
///
/// Port of `ImageController.PostUserImage`. Resolves the target user with
/// [`resolve_user`] (the `userId` query parameter or the caller; a nil effective
/// user is `GetUserById(Guid.Empty)`'s `400`, an id with no account the action's
/// `404`), applies `AssertCanUpdateUser` (`403`), validates the `Content-Type`
/// with `TryGetImageExtensionFromContentType` (an image type `ToExtension` knows,
/// else `400 Incorrect ContentType.`), base64-decodes the body, and stores it via
/// [`UserManager::save_profile_image`], which writes
/// `{config}/users/{Username}/profile{ext}` (a username escaping that directory is
/// a `400`), replaces any prior image row and persists the user. Returns `204`.
#[utoipa::path(
    post,
    path = "/UserImage",
    params(("userId" = Option<String>, Query, description = "The user id")),
    responses(
        (status = 204, description = "Image updated"),
        (status = 400, description = "Incorrect content type or user id not provided"),
        (status = 404, description = "User not found"),
    ),
    tag = "ferrofin"
)]
async fn post_user_image(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<UserIdQuery>,
    headers: axum::http::HeaderMap,
    TextBody(body): TextBody,
) -> Result<StatusCode, ApiError> {
    let user = resolve_user(&state, &auth, query.user_id).await?;
    super::users::assert_can_update_user(
        &state,
        &auth,
        &user,
        "User is not allowed to update the image.",
    )
    .await?;
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let image = try_get_image_extension_from_content_type(content_type)
        .ok_or_else(|| ApiError::BadRequest("Incorrect ContentType.".to_owned()))?;
    let bytes = decode_base64(body.trim())
        .ok_or_else(|| ServiceError::invalid_input("image data is not valid base64"))?;
    state
        .users
        .save_profile_image(&user, &bytes, &image.mime_type, image.extension)
        .await
        .map_err(|error| match error {
            // `BadRequest("Invalid user.")`: a name that leaves the directory.
            ServiceError::InvalidInput(reason) => ApiError::BadRequest(reason),
            error => error.into(),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /UserImage` — clear a user's profile image.
///
/// Port of `ImageController.DeleteUserImage`. Resolves the target user with
/// [`resolve_user`] (the `userId` query parameter or the caller; a nil effective
/// user is a `400`, an id with no account a `404`), applies `AssertCanUpdateUser`
/// (`403`), and deletes its profile-image file and
/// row via [`UserManager::clear_profile_image`]; a user with no image is still a `204`
/// (idempotent, as in C#).
#[utoipa::path(
    delete,
    path = "/UserImage",
    params(("userId" = Option<String>, Query, description = "The user id")),
    responses(
        (status = 204, description = "Image deleted"),
        (status = 400, description = "User id not provided"),
        (status = 404, description = "User not found"),
    ),
    tag = "ferrofin"
)]
async fn delete_user_image(
    State(state): State<AppState>,
    RequireAuth(auth): RequireAuth,
    Query(query): Query<UserIdQuery>,
) -> Result<axum::http::StatusCode, ApiError> {
    let user = resolve_user(&state, &auth, query.user_id).await?;
    super::users::assert_can_update_user(
        &state,
        &auth,
        &user,
        "User is not allowed to delete the image.",
    )
    .await?;
    state.users.clear_profile_image(&user).await?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// `GET`/`HEAD /Users/{userId}/Images/{imageType}` — path-scoped form of
/// `GET /UserImage`.
///
/// Upstream keeps these `/Users/{userId}/Images/…` forms `[Obsolete]` and
/// hidden from the OpenAPI doc but still serves them, and jellyfin-web's
/// bundled `jellyfin-apiclient` still requests avatars this way. Users only
/// carry a single profile image, so the path's image type and index are bound
/// (an invalid type or a non-integer index is a `400`) and then ignored, as
/// upstream does.
async fn get_user_image_legacy(
    state: State<AppState>,
    auth: Result<AuthenticatedIdentity, ApiError>,
    Path((DotnetGuid(user_id), image_type)): Path<(DotnetGuid, String)>,
    Query(query): Query<LegacyUserImageQuery>,
    Query(_): Query<ImageIndexQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    // `[FromRoute, Required] ImageType`: bound (400 when invalid), then ignored.
    parse_image_type(&image_type)?;
    get_user_image(state, auth, Query(query.for_user(user_id)), request).await
}

/// `GET`/`HEAD /Users/{userId}/Images/{imageType}/{imageIndex}` — indexed
/// path-scoped form of `GET /UserImage`.
async fn get_user_image_by_index_legacy(
    state: State<AppState>,
    auth: Result<AuthenticatedIdentity, ApiError>,
    Path((DotnetGuid(user_id), image_type, image_index)): Path<(DotnetGuid, String, String)>,
    Query(query): Query<LegacyUserImageQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    let _image_index: i32 = crate::query::bind_route_number(&image_index, "imageIndex")?;
    // `[FromRoute, Required] ImageType`: bound (400 when invalid), then ignored.
    parse_image_type(&image_type)?;
    get_user_image(state, auth, Query(query.for_user(user_id)), request).await
}

/// `POST /Users/{userId}/Images/{imageType}` — path-scoped form of
/// `POST /UserImage`. It binds no query member.
async fn post_user_image_legacy(
    state: State<AppState>,
    auth: RequireAuth,
    Path((DotnetGuid(user_id), image_type)): Path<(DotnetGuid, String)>,
    headers: axum::http::HeaderMap,
    body: TextBody,
) -> Result<StatusCode, ApiError> {
    // `[FromRoute, Required] ImageType`: bound (400 when invalid), then ignored.
    parse_image_type(&image_type)?;
    let query = UserIdQuery {
        user_id: Some(user_id),
    };
    post_user_image(state, auth, Query(query), headers, body).await
}

/// `DELETE /Users/{userId}/Images/{imageType}` — path-scoped form of
/// `DELETE /UserImage`.
async fn delete_user_image_legacy(
    state: State<AppState>,
    auth: RequireAuth,
    Path((DotnetGuid(user_id), image_type)): Path<(DotnetGuid, String)>,
    Query(_): Query<LegacyDeleteIndexQuery>,
) -> Result<axum::http::StatusCode, ApiError> {
    // `[FromRoute, Required] ImageType`: bound (400 when invalid), then ignored.
    parse_image_type(&image_type)?;
    let query = UserIdQuery {
        user_id: Some(user_id),
    };
    delete_user_image(state, auth, Query(query)).await
}

/// `POST /Users/{userId}/Images/{imageType}/{imageIndex}` — indexed path-scoped
/// form of `POST /UserImage` (`PostUserImageByIndexLegacy`).
///
/// The image type and index are ignored, as upstream does, but both must still
/// bind: upstream binds the type as an `ImageType` ([`parse_image_type`]) and
/// the index as an `int`, so anything else fails model binding with a `400`.
/// It binds no query member.
async fn post_user_image_by_index_legacy(
    state: State<AppState>,
    auth: RequireAuth,
    Path((DotnetGuid(user_id), image_type, image_index)): Path<(DotnetGuid, String, String)>,
    headers: axum::http::HeaderMap,
    body: TextBody,
) -> Result<StatusCode, ApiError> {
    let _image_index: i32 = crate::query::bind_route_number(&image_index, "index")?;
    // `[FromRoute, Required] ImageType`: bound (400 when invalid), then ignored.
    parse_image_type(&image_type)?;
    let query = UserIdQuery {
        user_id: Some(user_id),
    };
    post_user_image(state, auth, Query(query), headers, body).await
}

/// `DELETE /Users/{userId}/Images/{imageType}/{imageIndex}` — indexed
/// path-scoped form of `DELETE /UserImage` (`DeleteUserImageByIndexLegacy`),
/// ignoring the image type and the (integer) index as
/// [`post_user_image_by_index_legacy`] does. It binds no query member: here the
/// index is the route's.
async fn delete_user_image_by_index_legacy(
    state: State<AppState>,
    auth: RequireAuth,
    Path((DotnetGuid(user_id), image_type, image_index)): Path<(DotnetGuid, String, String)>,
) -> Result<axum::http::StatusCode, ApiError> {
    let _image_index: i32 = crate::query::bind_route_number(&image_index, "index")?;
    // `[FromRoute, Required] ImageType`: bound (400 when invalid), then ignored.
    parse_image_type(&image_type)?;
    let query = UserIdQuery {
        user_id: Some(user_id),
    };
    delete_user_image(state, auth, Query(query)).await
}

/// Reads the raw base64 upload body and its image MIME type, then saves it.
///
/// Shared tail of `SetItemImage`/`SetItemImageByIndex`: validates the
/// `Content-Type` with `TryGetImageExtensionFromContentType` (an image type
/// `ToExtension` knows, else `400 Incorrect ContentType.`), base64-decodes the body
/// (`400` on invalid base64), and stores the bytes via
/// [`ProviderManager::save_image`] at `image_type`/`index`. Returns `204`.
///
/// The save runs on a task of its own, as upstream's `CancellationToken.None`
/// finishes it for a client that hangs up (the file must not go without its
/// row), and its failure is a throw, answered as `ExceptionMiddleware` answers
/// it.
async fn save_item_image(
    state: &AppState,
    item_id: Uuid,
    image_type: ImageType,
    image_index: Option<i32>,
    content_type: Option<&str>,
    body: &str,
) -> Result<Response, ApiError> {
    let image = try_get_image_extension_from_content_type(content_type)
        .ok_or_else(|| ApiError::BadRequest("Incorrect ContentType.".to_owned()))?;
    let bytes = decode_base64(body.trim())
        .ok_or_else(|| ServiceError::invalid_input("image data is not valid base64"))?;
    let state = state.clone();
    let saved = run_detached(async move {
        state
            .providers
            .save_image(item_id, &bytes, &image.mime_type, image_type, image_index)
            .await
    })
    .await;
    Ok(match saved {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    })
}

/// `POST /Items/{itemId}/Images/{imageType}` — upload an item's image.
///
/// Port of `ImageController.SetItemImage`. A nil item id is `400`, a missing
/// item `404`, a `Content-Type` that is not a known image type (or a
/// non-base64 body) `400`, a Chapter the save's `400`, and on success the image
/// is saved and the handler returns `204`.
#[utoipa::path(
    post,
    path = "/Items/{itemId}/Images/{imageType}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("imageType" = String, Path, description = "The image type"),
    ),
    responses(
        (status = 204, description = "Image saved"),
        (status = 400, description = "A nil item id, an incorrect content type or a Chapter"),
        (status = 404, description = "Item not found"),
    ),
    tag = "ferrofin"
)]
async fn set_item_image(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(item_id), image_type)): Path<(DotnetGuid, String)>,
    headers: axum::http::HeaderMap,
    TextBody(body): TextBody,
) -> Result<Response, ApiError> {
    let image_type = parse_image_type(&image_type)?;
    super::user_library::reject_nil_item_id(item_id)?;
    require_item(&state, item_id, auth.user.as_deref()).await?;
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    save_item_image(&state, item_id, image_type, None, content_type, &body).await
}

/// `POST /Items/{itemId}/Images/{imageType}/{imageIndex}` — indexed upload.
///
/// Port of `ImageController.SetItemImageByIndex`. Jellyfin accepts the route
/// index but saves without it: multi-image types append and single-image types
/// replace their sole image, just as on the unindexed upload route.
#[utoipa::path(
    post,
    path = "/Items/{itemId}/Images/{imageType}/{imageIndex}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("imageType" = String, Path, description = "The image type"),
        ("imageIndex" = i32, Path, description = "Unused image index"),
    ),
    responses(
        (status = 204, description = "Image saved"),
        (status = 400, description = "A nil item id, an incorrect content type or a Chapter"),
        (status = 404, description = "Item not found"),
    ),
    tag = "ferrofin"
)]
async fn set_item_image_by_index(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(item_id), image_type, image_index)): Path<(DotnetGuid, String, String)>,
    headers: axum::http::HeaderMap,
    TextBody(body): TextBody,
) -> Result<Response, ApiError> {
    let _image_index: i32 = crate::query::bind_route_number(&image_index, "imageIndex")?;
    let image_type = parse_image_type(&image_type)?;
    super::user_library::reject_nil_item_id(item_id)?;
    require_item(&state, item_id, auth.user.as_deref()).await?;
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    save_item_image(&state, item_id, image_type, None, content_type, &body).await
}

/// `DELETE /Items/{itemId}/Images/{imageType}` — delete an item's image.
///
/// Port of `ImageController.DeleteItemImage`. A missing item is `404`; the image
/// index comes from the optional `imageIndex` query parameter (default `0`, as in
/// C#'s `imageIndex ?? 0`), the action's only query member: a malformed one is
/// the binder's `400` before the item is read, and no other is read. On success
/// the handler returns `204`.
#[utoipa::path(
    delete,
    path = "/Items/{itemId}/Images/{imageType}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("imageType" = String, Path, description = "The image type"),
        ("imageIndex" = Option<i32>, Query, description = "The image index"),
    ),
    responses(
        (status = 204, description = "Image deleted"),
        (status = 404, description = "Item not found"),
    ),
    tag = "ferrofin"
)]
async fn delete_item_image(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(item_id), image_type)): Path<(DotnetGuid, String)>,
    Query(query): Query<ImageIndexQuery>,
) -> Result<Response, ApiError> {
    let image_type = parse_image_type(&image_type)?;
    require_item(&state, item_id, auth.user.as_deref()).await?;
    Ok(delete_image_answer(state, item_id, image_type, query.image_index.unwrap_or(0)).await)
}

/// `DELETE /Items/{itemId}/Images/{imageType}/{imageIndex}` — indexed delete.
///
/// Port of `ImageController.DeleteItemImageByIndex`.
#[utoipa::path(
    delete,
    path = "/Items/{itemId}/Images/{imageType}/{imageIndex}",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("imageType" = String, Path, description = "The image type"),
        ("imageIndex" = i32, Path, description = "The image index"),
    ),
    responses(
        (status = 204, description = "Image deleted"),
        (status = 404, description = "Item not found"),
    ),
    tag = "ferrofin"
)]
async fn delete_item_image_by_index(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(item_id), image_type, image_index)): Path<(DotnetGuid, String, String)>,
) -> Result<Response, ApiError> {
    let image_type = parse_image_type(&image_type)?;
    let image_index: i32 = crate::query::bind_route_number(&image_index, "imageIndex")?;
    require_item(&state, item_id, auth.user.as_deref()).await?;
    Ok(delete_image_answer(state, item_id, image_type, image_index).await)
}

/// `item.DeleteImageAsync(imageType, index)` and the `204` after it. The delete
/// runs on a task of its own, as upstream finishes it for a client that hangs
/// up (the file must not go without its image), and its failure is a throw,
/// answered as `ExceptionMiddleware` answers it.
async fn delete_image_answer(
    state: AppState,
    item_id: Uuid,
    image_type: ImageType,
    index: i32,
) -> Response {
    let deleted = run_detached(async move {
        state
            .providers
            .delete_image(item_id, image_type, Some(index))
            .await
    })
    .await;
    match deleted {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    }
}

/// The query string of the image-reorder route: the destination index.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateImageIndexQuery {
    /// The new image index the image at `imageIndex` should move to.
    new_index: i32,
}

/// `POST /Items/{itemId}/Images/{imageType}/{imageIndex}/Index` — reorder an
/// item image.
///
/// Port of `ImageController.UpdateItemImageIndex`. A nil item id is `400`, a
/// missing item `404`; an image type that does not allow multiple images
/// (anything but Backdrop and Chapter, per C# `AllowsMultipleImages`) is a
/// `400`; otherwise the image at `imageIndex` is swapped with the one at
/// `newIndex` (a Chapter's through its chapters' files) and the handler
/// returns `204` (an out-of-range index or a URL row is a faithful no-op, still
/// `204`, and so is a Live TV item's file outside the internal metadata
/// directory). The swap and the item's save run on a task of their own, as
/// upstream finishes them for a client that hangs up, and a failure is a
/// throw, answered as `ExceptionMiddleware` answers it: a file or folder that
/// is gone a `404`.
#[utoipa::path(
    post,
    path = "/Items/{itemId}/Images/{imageType}/{imageIndex}/Index",
    params(
        ("itemId" = String, Path, description = "The item id"),
        ("imageType" = String, Path, description = "The image type"),
        ("imageIndex" = i32, Path, description = "The old image index"),
        ("newIndex" = i32, Query, description = "The new image index"),
    ),
    responses(
        (status = 204, description = "Image index updated"),
        (status = 400, description = "A nil item id or an image type that does not allow reordering"),
        (status = 404, description = "Item not found, or an image file that is gone"),
    ),
    tag = "ferrofin"
)]
async fn update_item_image_index(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Path((DotnetGuid(item_id), image_type, image_index)): Path<(DotnetGuid, String, String)>,
    Query(query): Query<UpdateImageIndexQuery>,
) -> Result<Response, ApiError> {
    let image_index: i32 = crate::query::bind_route_number(&image_index, "imageIndex")?;
    let image_type = parse_image_type(&image_type)?;
    super::user_library::reject_nil_item_id(item_id)?;
    require_item(&state, item_id, auth.user.as_deref()).await?;
    let swapped = run_detached(async move {
        if state
            .library
            .swap_images(item_id, image_type, image_index, query.new_index)
            .await?
        {
            state
                .providers
                .update_to_repository(
                    item_id,
                    ferrofin_traits::providers::ItemUpdateType::ImageUpdate,
                )
                .await?;
        }
        Ok::<_, ferrofin_traits::error::ServiceError>(())
    })
    .await;
    Ok(match swapped {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    })
}

/// Resolves an item, mapping a missing one to a `404`.
///
/// The shared item-existence guard the write handlers run before mutating.
async fn require_item(
    state: &AppState,
    item_id: Uuid,
    user: Option<&ferrofin_db::entities::users::UserEntity>,
) -> Result<BaseItemEntity, ApiError> {
    state
        .library
        .get_item_by_id_for_user(item_id, user)
        .await?
        .ok_or(ApiError::Problem(ProblemStatus::NotFound))
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/Items/{itemId}/Images",
            get(get_item_image_infos),
        )
        .route(
            "/Items/{itemId}/Images/{imageType}",
            get(get_item_image)
                .head(get_item_image)
                .post(set_item_image.layer(upload_body_limit()))
                .delete(delete_item_image),
        )
        .route(
            "/Items/{itemId}/Images/{imageType}/{imageIndex}",
            get(get_item_image_by_index)
                .head(get_item_image_by_index)
                .post(set_item_image_by_index.layer(upload_body_limit()))
                .delete(delete_item_image_by_index),
        )
        .route(
            "/Items/{itemId}/Images/{imageType}/{imageIndex}/Index",
            axum::routing::post(update_item_image_index),
        )
        .route(
            "/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
            get(get_item_image_parametrized).head(get_item_image_parametrized),
        )
        .route(
            "/Genres/{genreName}/Images/{imageType}",
            get(get_genre_image).head(get_genre_image),
        )
        .route(
            "/Genres/{genreName}/Images/{imageType}/{imageIndex}",
            get(get_genre_image_by_index).head(get_genre_image_by_index),
        )
        .route(
            "/MusicGenres/{genreName}/Images/{imageType}",
            get(get_music_genre_image).head(get_music_genre_image),
        )
        .route(
            "/MusicGenres/{genreName}/Images/{imageType}/{imageIndex}",
            get(get_music_genre_image_by_index).head(get_music_genre_image_by_index),
        )
        .route(
            "/Studios/{name}/Images/{imageType}",
            get(get_studio_image).head(get_studio_image),
        )
        .route(
            "/Studios/{name}/Images/{imageType}/{imageIndex}",
            get(get_studio_image_by_index).head(get_studio_image_by_index),
        )
        .route(
            "/Persons/{name}/Images/{imageType}",
            get(get_person_image).head(get_person_image),
        )
        .route(
            "/Persons/{name}/Images/{imageType}/{imageIndex}",
            get(get_person_image_by_index).head(get_person_image_by_index),
        )
        .route(
            "/Artists/{itemId}/Images/{imageType}/{imageIndex}",
            get(get_artist_image_by_index).head(get_artist_image_by_index),
        )
        .route(
            "/UserImage",
            get(get_user_image)
                .head(get_user_image)
                .post(post_user_image.layer(upload_body_limit()))
                .delete(delete_user_image),
        )
        .route(
            "/Users/{userId}/Images/{imageType}",
            get(get_user_image_legacy)
                .head(get_user_image_legacy)
                .post(post_user_image_legacy.layer(upload_body_limit()))
                .delete(delete_user_image_legacy),
        )
        .route(
            "/Users/{userId}/Images/{imageType}/{imageIndex}",
            get(get_user_image_by_index_legacy)
                .head(get_user_image_by_index_legacy)
                .post(post_user_image_by_index_legacy.layer(upload_body_limit()))
                .delete(delete_user_image_by_index_legacy),
        )
}

crate::query::query_parameters! {
    ImageQuery {} => [("get", "/Items/{itemId}/Images/{imageType}"), ("get", "/Items/{itemId}/Images/{imageType}/{imageIndex}")];
    UserImageQuery {} => [("get", "/UserImage")];
    LegacyUserImageQuery {} => [];
    ImageIndexQuery {} => [("delete", "/Items/{itemId}/Images/{imageType}")];
    PositionalImageQuery {} => [(
        "get",
        "/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
    )];
    LegacyDeleteIndexQuery {} => [];
    UpdateImageIndexQuery {} => [("post", "/Items/{itemId}/Images/{imageType}/{imageIndex}/Index")];
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::time::Duration;

    /// Builds a `HeaderMap` from `(name, value)` pairs.
    fn headers(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
        let mut map = axum::http::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                axum::http::HeaderValue::from_str(value).expect("header value"),
            );
        }
        map
    }

    /// The measured 10.11.8 `Accept` matrix: WebP is offered only when it is
    /// advertised explicitly, so `*/*`, `image/jpeg`, `text/html` and an absent
    /// header all come back JPEG-first. (`GetClientSupportedFormats`.)
    #[test]
    fn client_formats_offer_webp_only_when_advertised() {
        let jpg_first = vec![ImageFormat::Jpg, ImageFormat::Png];
        assert_eq!(client_supported_formats(&headers(&[]), None), jpg_first);
        assert_eq!(
            client_supported_formats(&headers(&[("accept", "image/jpeg")]), None),
            jpg_first
        );
        assert_eq!(
            client_supported_formats(&headers(&[("accept", "text/html")]), None),
            jpg_first
        );
        // `*/*` enables Gif (acceptAll: true) but NOT WebP (acceptAll: false).
        assert_eq!(
            client_supported_formats(&headers(&[("accept", "*/*")]), None),
            vec![ImageFormat::Jpg, ImageFormat::Png, ImageFormat::Gif]
        );
        assert_eq!(
            client_supported_formats(
                &headers(&[("accept", "image/webp,image/apng,image/*,*/*;q=0.8")]),
                None
            ),
            vec![
                ImageFormat::Webp,
                ImageFormat::Jpg,
                ImageFormat::Png,
                ImageFormat::Gif
            ]
        );
        // `;q=…` parameters are stripped before the comparison.
        assert_eq!(
            client_supported_formats(&headers(&[("accept", "image/webp;q=0.9")]), None),
            vec![ImageFormat::Webp, ImageFormat::Jpg, ImageFormat::Png]
        );
    }

    /// `?Accept=webp` and the crosswalk/android User-Agent are the two other
    /// ways `GetClientSupportedFormats` turns WebP on.
    #[test]
    fn client_formats_honor_accept_param_and_crosswalk_ua() {
        assert_eq!(
            client_supported_formats(&headers(&[]), Some("webp")),
            vec![ImageFormat::Webp, ImageFormat::Jpg, ImageFormat::Png]
        );
        assert_eq!(
            client_supported_formats(&headers(&[]), Some("WEBP")),
            vec![ImageFormat::Webp, ImageFormat::Jpg, ImageFormat::Png]
        );
        assert_eq!(
            client_supported_formats(&headers(&[]), Some("gif")),
            vec![ImageFormat::Jpg, ImageFormat::Png, ImageFormat::Gif]
        );
        let ua = "Mozilla/5.0 (Linux; Android 5.1) Crosswalk/23.53.589.4";
        assert_eq!(
            client_supported_formats(&headers(&[("user-agent", ua)]), None),
            vec![ImageFormat::Webp, ImageFormat::Jpg, ImageFormat::Png]
        );
    }

    #[test]
    fn accept_query_param_is_case_insensitive_on_the_key() {
        let uri: axum::http::Uri = "/Items/x/Images/Primary?maxWidth=100&Accept=webp"
            .parse()
            .expect("uri");
        assert_eq!(accept_query_param(&uri), Some("webp"));
        let lower: axum::http::Uri = "/x?accept=gif".parse().expect("uri");
        assert_eq!(accept_query_param(&lower), Some("gif"));
        let none: axum::http::Uri = "/x?maxWidth=100".parse().expect("uri");
        assert_eq!(accept_query_param(&none), None);
    }

    /// `EnumTypeModelBinder` binds member names and *defined* ordinals only —
    /// the exact set 10.11.8 answers `200` for on the positional route.
    #[test]
    fn image_format_binds_member_names_and_defined_ordinals() {
        let parse_image_format = |format| parse_image_format(format).ok();
        assert_eq!(parse_image_format("jpg"), Some(ImageFormat::Jpg));
        assert_eq!(parse_image_format("JPG"), Some(ImageFormat::Jpg));
        assert_eq!(parse_image_format("Bmp"), Some(ImageFormat::Bmp));
        assert_eq!(parse_image_format("webp"), Some(ImageFormat::Webp));
        assert_eq!(parse_image_format("svg"), Some(ImageFormat::Svg));
        assert_eq!(parse_image_format("0"), Some(ImageFormat::Bmp));
        assert_eq!(parse_image_format("2"), Some(ImageFormat::Jpg));
        assert_eq!(parse_image_format("3"), Some(ImageFormat::Png));
        assert_eq!(parse_image_format("4"), Some(ImageFormat::Webp));
        assert_eq!(parse_image_format("5"), Some(ImageFormat::Svg));
        // Not member names / not defined ordinals -> no bind -> the route 400s.
        assert_eq!(parse_image_format("jpeg"), None);
        assert_eq!(parse_image_format("ts"), None);
        assert_eq!(parse_image_format("bogus"), None);
        assert_eq!(parse_image_format("-1"), None);
        assert_eq!(parse_image_format("6"), None);
        assert_eq!(parse_image_format(""), None);
        // `Enum.Parse` looseness the route arm inherits, all measured on 10.11.8:
        // whitespace/sign/leading zeros bind, and a comma list is ORed.
        assert_eq!(parse_image_format(" 3 "), Some(ImageFormat::Png));
        assert_eq!(parse_image_format("+3"), Some(ImageFormat::Png));
        assert_eq!(parse_image_format("03"), Some(ImageFormat::Png));
        assert_eq!(parse_image_format("Jpg,Png"), Some(ImageFormat::Png)); // 2 | 3
        assert_eq!(parse_image_format("Webp,1"), Some(ImageFormat::Svg)); // 4 | 1
        assert_eq!(parse_image_format("Jpg,Png,Webp"), None); // 7 is undefined
        assert_eq!(parse_image_format("Png,bogus"), None);
        assert_eq!(parse_image_format("99999999999999999999"), None); // Int32 overflow
    }

    /// `{imageType}` goes through the same `EnumTypeModelBinder` as the route
    /// `{format}` above, so the same `Enum.Parse` rules bind it (gl-691).
    #[test]
    fn image_type_binds_like_the_route_format() {
        let bind = |raw: &str| parse_image_type(raw).ok();
        assert_eq!(bind("Primary"), Some(ImageType::Primary));
        assert_eq!(bind("boxrear"), Some(ImageType::BoxRear));
        assert_eq!(bind("PROFILE"), Some(ImageType::Profile));
        assert_eq!(bind("0"), Some(ImageType::Primary));
        assert_eq!(bind("12"), Some(ImageType::Profile));
        assert_eq!(bind(" Primary "), Some(ImageType::Primary));
        assert_eq!(bind("+1"), Some(ImageType::Art));
        assert_eq!(bind("01"), Some(ImageType::Art));
        assert_eq!(bind("Box,Art"), Some(ImageType::Box)); // 7 | 1
        // Unparseable, or a value no member has: the route 400s.
        assert_eq!(bind("NotAType"), None);
        assert_eq!(bind(""), None);
        assert_eq!(bind("Primary,"), None);
        assert_eq!(bind("13"), None);
        assert_eq!(bind("-1"), None);
        assert_eq!(bind("Disc,Menu"), None); // 6 | 9 == 15
        assert_eq!(bind("99999999999"), None); // Int32 overflow
    }

    /// The QUERY arm is a *nullable* enum, so it skips the undefined-value check
    /// the route arm gets: an unparseable value falls back to negotiation
    /// (`200`), while an undefined ordinal throws through to a `400`. Every case
    /// below was measured against 10.11.8 on
    /// `/Items/{id}/Images/Primary?maxWidth=100&format=…`.
    #[test]
    fn query_format_nulls_on_unparseable_and_400s_on_undefined() {
        // absent / unparseable -> None -> negotiate (Jellyfin answers 200 jpeg)
        for raw in [
            None,
            Some(""),
            Some("bogus"),
            Some("jpeg"),
            Some("ts"),
            Some("3.0"),
            Some("0x3"),
            Some("Png,bogus"),
            Some("99999999999999999999"),
        ] {
            assert_eq!(
                bind_query_image_format(raw).expect("no 400"),
                None,
                "{raw:?} should bind to null"
            );
        }
        // defined -> that format
        for (raw, want) in [
            ("png", ImageFormat::Png),
            ("3", ImageFormat::Png),
            ("webp", ImageFormat::Webp),
            ("5", ImageFormat::Svg),
            (" 3 ", ImageFormat::Png),
            ("+3", ImageFormat::Png),
            ("Jpg,Png", ImageFormat::Png),
            ("Webp,1", ImageFormat::Svg),
        ] {
            assert_eq!(
                bind_query_image_format(Some(raw)).expect("no 400"),
                Some(want)
            );
        }
        // undefined -> 400 (C# `InvalidEnumArgumentException` -> `ArgumentException`)
        for raw in ["-1", "6", "7", "99", "Jpg,Png,Webp"] {
            assert!(
                matches!(
                    bind_query_image_format(Some(raw)),
                    Err(ServiceError::InvalidInput(_))
                ),
                "{raw} should be a 400"
            );
        }
    }

    fn img(path: String) -> ItemImageInfo {
        ItemImageInfo {
            path,
            image_type: ImageType::Primary,
            date_modified: Utc::now(),
            width: 0,
            height: 0,
            blur_hash: None,
        }
    }

    /// A minimal [`ImageProcessor`] that computes the real cache tag
    /// (`md5(path + dotnet-ticks)` as 32-char lowercase hex), mirroring the
    /// concrete `ferrofin-drawing` processor `DtoService` uses for `ImageTags`.
    struct TagProcessor;

    #[async_trait::async_trait]
    impl ferrofin_traits::drawing::ImageProcessor for TagProcessor {
        fn supports_image_collage_creation(&self) -> bool {
            false
        }

        fn supported_image_output_formats(&self) -> Vec<ferrofin_model::drawing::ImageFormat> {
            Vec::new()
        }

        fn supported_input_formats(&self) -> Vec<String> {
            Vec::new()
        }

        async fn get_image_dimensions(
            &self,
            _path: &str,
        ) -> Result<ferrofin_model::drawing::ImageDimensions, ferrofin_traits::error::ServiceError>
        {
            Err(ferrofin_traits::error::ServiceError::NotFound(
                "unused".into(),
            ))
        }

        async fn get_item_image_dimensions(
            &self,
            _item_id: Uuid,
            _info: &ItemImageInfo,
        ) -> Result<ferrofin_model::drawing::ImageDimensions, ferrofin_traits::error::ServiceError>
        {
            Err(ferrofin_traits::error::ServiceError::NotFound(
                "unused".into(),
            ))
        }

        async fn create_image_collage(
            &self,
            _options: &ferrofin_traits::options::ImageCollageOptions,
            _library_name: Option<&str>,
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            Err(ferrofin_traits::error::ServiceError::NotFound(
                "unused".into(),
            ))
        }

        async fn get_image_cache_tag(
            &self,
            item_path: Option<&str>,
            image: &ItemImageInfo,
        ) -> Result<Option<String>, ferrofin_traits::error::ServiceError> {
            // .NET ticks: 100-ns intervals since 0001-01-01, offset from the Unix epoch.
            use ferrofin_util::ticks::{TICKS_PER_SECOND, UNIX_EPOCH_TICKS};
            let ticks = UNIX_EPOCH_TICKS
                + image.date_modified.timestamp() * TICKS_PER_SECOND
                + i64::from(image.date_modified.timestamp_subsec_nanos()) / 100;
            let key = format!("{}{ticks}", item_path.unwrap_or_default());
            Ok(Some(
                ferrofin_common::extensions::get_md5(&key)
                    .simple()
                    .to_string(),
            ))
        }

        async fn get_image_cache_tag_for_path(
            &self,
            _base_item_path: &str,
            _image_date_modified: chrono::DateTime<Utc>,
        ) -> Result<Option<String>, ferrofin_traits::error::ServiceError> {
            Ok(None)
        }

        async fn process_image(
            &self,
            _options: &ferrofin_traits::options::ImageProcessingOptions,
        ) -> Result<ferrofin_traits::drawing::ProcessedImage, ferrofin_traits::error::ServiceError>
        {
            Err(ferrofin_traits::error::ServiceError::NotFound(
                "unused".into(),
            ))
        }

        async fn get_image_blur_hash(
            &self,
            _path: &str,
        ) -> Result<String, ferrofin_traits::error::ServiceError> {
            Err(ferrofin_traits::error::ServiceError::NotFound(
                "unused".into(),
            ))
        }

        async fn get_image_blur_hash_sized(
            &self,
            _path: &str,
            _image_dimensions: ferrofin_model::drawing::ImageDimensions,
        ) -> Result<String, ferrofin_traits::error::ServiceError> {
            Err(ferrofin_traits::error::ServiceError::NotFound(
                "unused".into(),
            ))
        }
    }

    #[tokio::test]
    async fn image_info_emits_cache_tag_when_processor_present() {
        // Parity: ImageTag is the processor's cache tag (32-char lowercase md5 hex),
        // not hardcoded None. A local image with a processor must be tagged.
        let processor = TagProcessor;
        let dto = image_info_dto(
            &img("/media/movie/poster.jpg".into()),
            None,
            Some(&processor),
            Some("/media/movie/movie.mkv"),
        )
        .await;
        let tag = dto.image_tag.expect("processor must produce a tag");
        assert_eq!(tag.len(), 32, "cache tag is 32-char hex: {tag}");
        assert!(
            tag.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "cache tag is lowercase hex: {tag}"
        );
    }

    #[tokio::test]
    async fn image_info_tag_is_none_without_processor() {
        let dto = image_info_dto(&img("/media/movie/poster.jpg".into()), None, None, None).await;
        assert!(dto.image_tag.is_none());
    }

    #[tokio::test]
    async fn image_info_size_is_file_length_for_local_files() {
        // Regression (parity): Size was hardcoded to 0; Jellyfin reports the on-disk length.
        let dir = std::env::temp_dir().join(format!("ferrofin-img-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("poster.jpg");
        std::fs::write(&file, b"0123456789").unwrap(); // 10 bytes
        let dto = image_info_dto(&img(file.to_string_lossy().into_owned()), None, None, None).await;
        assert_eq!(dto.size, 10);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn image_info_size_is_zero_for_remote_or_missing() {
        assert_eq!(
            image_info_dto(&img("https://x/y.jpg".into()), None, None, None)
                .await
                .size,
            0
        );
        assert_eq!(
            image_info_dto(&img("/no/such/file.jpg".into()), None, None, None)
                .await
                .size,
            0
        );
    }

    /// The `Size` stat must be dispatched to the blocking pool, not run inline.
    ///
    /// This is the discriminating test for the blocking-I/O fix, and it works by
    /// starving the pool: the runtime is built with exactly one blocking thread
    /// and that thread is held busy for the duration. A `tokio::fs::metadata`
    /// stat is therefore *queued* and cannot complete, so the timeout elapses —
    /// while a `std::fs::metadata` call runs on the async worker itself and
    /// returns immediately, regardless of the pool. Asserting that the call
    /// makes no progress is what fails if the blocking syscall comes back.
    ///
    /// Motivation is a real incident: on cold network-backed media (NFS/SMB) each
    /// inline stat parked a tokio worker for the length of the syscall, once per
    /// image row of `GET /Items/{itemId}/Images`.
    #[test]
    fn image_info_size_stat_goes_through_the_blocking_pool() {
        // Only bounds the failing direction: an inline `std::fs::metadata` on a
        // just-written temp file returns in microseconds, so any value well above
        // the noise floor works. Nothing waits on this when the code is correct.
        const STARVED_WAIT: Duration = Duration::from_millis(250);

        let dir = std::env::temp_dir().join(format!("ferrofin-img-nb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("poster.jpg");
        std::fs::write(&file, b"0123456789").unwrap(); // 10 bytes
        let path = file.to_string_lossy().into_owned();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();

        runtime.block_on(async {
            // Occupy the single blocking thread, and wait until it is provably busy
            // so the stat below cannot win the race for it.
            let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let hog = tokio::task::spawn_blocking(move || {
                busy_tx.send(()).ok();
                release_rx.recv().ok();
            });
            busy_rx.await.unwrap();

            let starved = tokio::time::timeout(
                STARVED_WAIT,
                image_info_dto(&img(path.clone()), None, None, None),
            )
            .await;
            assert!(
                starved.is_err(),
                "stat completed with the blocking pool starved, so it ran inline on the async \
                 worker thread"
            );

            // Free the pool and confirm the same call still reports the real length.
            release_tx.send(()).unwrap();
            hog.await.unwrap();
            let dto = image_info_dto(&img(path), None, None, None).await;
            assert_eq!(dto.size, 10);
        });

        std::fs::remove_dir_all(&dir).ok();
    }
}
