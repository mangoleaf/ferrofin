//! What surrounds a library item, read for a plugin: its segments, lyrics and
//! pictures, the collections and playlists around it, what is similar to it,
//! and the libraries themselves.
//!
//! Every item named here is checked first, and every list is cut to what is in
//! the call's [`View`] before it is counted or paged, by [`open_to`].

use std::collections::{HashMap, HashSet};
use std::io::Read as _;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::enums::LinkedChildType;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::drawing::ImageFormat;
use ferrofin_model::entities::ImageType;
use ferrofin_model::json::enums::JsonEnum as _;
use ferrofin_traits::options::{
    DtoOptions, ImageProcessingOptions, InternalItemsQuery, ItemImageInfo,
};
use uuid::Uuid;

use crate::access::View;
use crate::bindings::types::{ItemPage, ItemSummary, LibraryInfo, LyricLine, MediaSegment};
use crate::capabilities::{
    MAX_QUERY_ROWS, block_on_until, parse_uuid, project, rows_of, summaries,
};

/// The most items one call that lists what surrounds an item answers.
/// Documented in the WIT contract.
const ITEMS_PER_CALL_MAX: u32 = 100;

/// The most segments or lyric lines one call answers, and the most segments one
/// writes. Documented in the WIT contract.
pub(crate) const ENTRIES_MAX: usize = 10_000;

/// The most bytes of lyrics, or of one picture, a call answers. Documented in
/// the WIT contract.
const ANSWER_BYTES_MAX: usize = 5 * 1024 * 1024;

/// The longest side of a picture, in pixels. Documented in the WIT contract.
const IMAGE_DIMENSION_MAX: u32 = 1280;

/// The JPEG quality of a picture. From 90 up the image processor answers a
/// stored JPEG that is small enough as it is, with what its metadata says of
/// where a photo was taken.
const IMAGE_QUALITY: i32 = 85;

/// The ones of `ids` that are in `view`, in their order, with repeats: what its
/// user may open, or everything on the server.
pub(crate) fn open_to(view: &View<'_>, mut ids: Vec<Uuid>) -> Result<Vec<Uuid>, String> {
    let mut open = HashSet::new();
    for batch in ids.chunks(MAX_QUERY_ROWS as usize) {
        let mut shown = batch.to_vec();
        if let Some(user) = &view.user {
            let visible = view.cx.library.get_visible_item_ids(batch, user);
            shown = block_on_until(view.cx, view.deadline, visible)?
                .map_err(|e| format!("item lookup failed: {e}"))?;
        }
        if !view.private_playlists {
            // An id of nothing has no row, so it is not in the view either.
            let rows = rows_of(view.cx, view.deadline, &shown)?;
            let public = rows.iter().filter(|row| !is_private(row));
            shown = public.filter_map(id_of).collect();
        }
        open.extend(shown);
    }
    ids.retain(|id| open.contains(id));
    Ok(ids)
}

/// Whether `row` is a playlist only its owner and those it is shared with may
/// open.
fn is_private(row: &BaseItemEntity) -> bool {
    BaseItemKind::from_stored_type_name(&row.type_) == Some(BaseItemKind::Playlist)
        && ferrofin_db::item_data::parse_data(row.data.as_deref())
            .get("OpenAccess")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
}

fn id_of(row: &BaseItemEntity) -> Option<Uuid> {
    Uuid::parse_str(&row.id).ok()
}

/// The rows of `ids`, in the order the server sorts names.
fn rows_by_name(view: &View<'_>, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, String> {
    let mut rows = rows_of(view.cx, view.deadline, ids)?;
    rows.sort_by(|a, b| (&a.sort_name, &a.id).cmp(&(&b.sort_name, &b.id)));
    Ok(rows)
}

/// The item `named`, which is in `view`. One that is not answers as one that
/// does not exist.
fn subject(view: &View<'_>, named: &str) -> Result<Uuid, String> {
    let id = parse_uuid("item-id", named)?;
    open_to(view, vec![id])?
        .pop()
        .ok_or_else(|| format!("no such library item {id}"))
}

/// The part of `ids`, all of them in `view`, that a guest asks for.
fn page_of(view: &View<'_>, ids: &[Uuid], start: u32, limit: u32) -> Result<ItemPage, String> {
    let limit = limit.min(ITEMS_PER_CALL_MAX) as usize;
    let page: Vec<Uuid> = ids
        .iter()
        .skip(start as usize)
        .take(limit)
        .copied()
        .collect();
    // One summary for an item that comes more than once.
    let known: HashMap<String, ItemSummary> =
        summaries(view.cx, view.deadline, view.user.as_ref(), &page)?
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect();
    Ok(ItemPage {
        items: page
            .iter()
            .filter_map(|id| known.get(&id.to_string()).cloned())
            .collect(),
        total: Some(u32::try_from(ids.len()).unwrap_or(u32::MAX)),
    })
}

/// Executes `item-segments` for a guest: what the providers the item's library
/// uses found in it, by start.
///
/// # Errors
/// As [`item_containers`], and more than [`ENTRIES_MAX`] segments.
pub(crate) fn item_segments(view: &View<'_>, item: &str) -> Result<Vec<MediaSegment>, String> {
    let id = subject(view, item)?;
    let segments = block_on_until(
        view.cx,
        view.deadline,
        view.cx.media_segments.get_segments(id, None, true),
    )?
    .map_err(|e| format!("segment read failed: {e}"))?;
    if segments.len() > ENTRIES_MAX {
        return Err(format!("item {id} has more than {ENTRIES_MAX} segments"));
    }
    Ok(segments
        .into_iter()
        .map(|segment| MediaSegment {
            segment_type: segment.type_.json_name().into_owned(),
            start_ticks: segment.start_ticks,
            end_ticks: segment.end_ticks,
        })
        .collect())
}

/// Executes `item-lyrics` for a guest. An item without lyrics has no lines.
///
/// # Errors
/// As [`item_containers`], and lyrics too long to hand over.
pub(crate) fn item_lyrics(view: &View<'_>, item: &str) -> Result<Vec<LyricLine>, String> {
    let id = subject(view, item)?;
    let lines = block_on_until(view.cx, view.deadline, view.cx.lyrics.get_lyrics(id))?
        .map_err(|e| format!("lyrics read failed: {e}"))?
        .map_or_else(Vec::new, |lyrics| lyrics.lyrics);
    let bytes: usize = lines.iter().map(|line| line.text.len()).sum();
    if lines.len() > ENTRIES_MAX || bytes > ANSWER_BYTES_MAX {
        return Err(format!("the lyrics of item {id} are too long"));
    }
    Ok(lines
        .into_iter()
        .map(|line| LyricLine {
            text: line.text,
            start_ticks: line.start,
        })
        .collect())
}

/// Executes `item-containers` for a guest: the collections and playlists that
/// hold an item, by name.
///
/// # Errors
/// A bad id, an item that is not in the view, a manager failure, or
/// [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as the guest-visible
/// string.
pub(crate) fn item_containers(
    view: &View<'_>,
    item: &str,
    start: u32,
    limit: u32,
) -> Result<ItemPage, String> {
    let id = subject(view, item)?;
    let mut holding = Vec::new();
    for kind in [BaseItemKind::BoxSet, BaseItemKind::Playlist] {
        let parents = view
            .cx
            .linked_children
            .get_manual_linked_parent_ids(id, Some(kind));
        holding.extend(
            block_on_until(view.cx, view.deadline, parents)?
                .map_err(|e| format!("collection lookup failed: {e}"))?,
        );
    }
    let holding = open_to(view, holding)?;
    let rows = rows_by_name(view, &holding)?;
    let holding: Vec<Uuid> = rows.iter().filter_map(id_of).collect();
    page_of(view, &holding, start, limit)
}

/// Executes `container-items` for a guest: what a collection or playlist holds,
/// in its own order, with repeats.
///
/// # Errors
/// As [`item_containers`].
pub(crate) fn container_items(
    view: &View<'_>,
    container: &str,
    start: u32,
    limit: u32,
) -> Result<ItemPage, String> {
    let id = subject(view, container)?;
    let members = view
        .cx
        .linked_children
        .get_linked_children_ids(id, Some(LinkedChildType::Manual.into()));
    let members = block_on_until(view.cx, view.deadline, members)?
        .map_err(|e| format!("collection read failed: {e}"))?;
    let members = open_to(view, members)?;
    page_of(view, &members, start, limit)
}

/// Executes `similar-items` for a guest: the server's own answer, in its order.
///
/// # Errors
/// As [`item_containers`].
pub(crate) fn similar_items(
    view: &View<'_>,
    item: &str,
    limit: u32,
) -> Result<Vec<ItemSummary>, String> {
    let id = subject(view, item)?;
    let user = view
        .user
        .as_ref()
        .and_then(|user| Uuid::parse_str(&user.id).ok());
    let limit = limit.min(ITEMS_PER_CALL_MAX) as usize;
    let options = DtoOptions::default();
    let mut asked = limit;
    let mut similar = loop {
        let wanted = i32::try_from(asked).ok();
        let found = view
            .cx
            .similar_items
            .get_similar_items(id, &[], user, &options, wanted);
        let found = block_on_until(view.cx, view.deadline, found)?
            .map_err(|e| format!("similar items failed: {e}"))?
            .unwrap_or_default();
        let ids = found.iter().filter_map(id_of).collect();
        let open = open_to(view, ids)?;
        if open.len() >= limit || found.len() < asked {
            break open;
        }
        // The hidden ones took places: ask for more, doubling so that many of
        // them cost few searches.
        asked *= 2;
    };
    similar.truncate(limit);
    summaries(view.cx, view.deadline, view.user.as_ref(), &similar)
}

/// Executes `libraries` for a guest, by name.
///
/// # Errors
/// A manager failure, or
/// [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as the guest-visible
/// string.
pub(crate) fn libraries(view: &View<'_>) -> Result<Vec<LibraryInfo>, String> {
    let query = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::CollectionFolder],
        ..InternalItemsQuery::default()
    };
    let ids = block_on_until(view.cx, view.deadline, view.cx.library.get_item_ids(&query))?
        .map_err(|e| format!("library lookup failed: {e}"))?;
    let ids = open_to(view, ids)?;
    let rows = rows_by_name(view, &ids)?;
    let options = DtoOptions {
        enable_images: false,
        enable_user_data: false,
        add_current_program: false,
        ..DtoOptions::with_all_fields(false)
    };
    Ok(project(view.cx, view.deadline, &rows, &options, None)?
        .into_iter()
        .map(|library| LibraryInfo {
            id: library.id.to_string(),
            name: library.name.unwrap_or_default(),
            collection_type: library
                .collection_type
                .map(|kind| kind.json_name().into_owned()),
        })
        .collect())
}

/// Executes `item-image` for a guest: one stored picture of an item as a JPEG
/// no larger than `max_dimension`, made by the server's image processor under
/// its own limits.
///
/// # Errors
/// As [`item_containers`], an unknown type, an image the item does not have, and
/// one that cannot be made into such a JPEG.
pub(crate) fn item_image(
    view: &View<'_>,
    item: &str,
    kind: &str,
    index: u32,
    max_dimension: u32,
) -> Result<Vec<u8>, String> {
    let image_type = ImageType::members()
        .iter()
        .find_map(|(name, value)| (*name == kind).then(|| ImageType::from_discriminant(*value)))
        .ok_or_else(|| format!("unknown image type `{kind}`"))?;
    let id = subject(view, item)?;
    let failed = |e| format!("image read failed: {e}");
    let place = i32::try_from(index).unwrap_or(i32::MAX);
    let (image, auto_orient) = if image_type == ImageType::Chapter {
        let image = view.cx.library.get_chapter_image(id, place);
        (
            block_on_until(view.cx, view.deadline, image)?.map_err(failed)?,
            false,
        )
    } else {
        let stored = view.cx.library.get_item_images_to_serve(id);
        let stored = block_on_until(view.cx, view.deadline, stored)?.map_err(failed)?;
        let images = stored.images.into_iter();
        let image = images
            .filter(|image| image.image_type == image_type)
            .nth(index as usize)
            // A tuner or a guide named it: a link that may hold a sign-in.
            .filter(|_| !stored.live_tv);
        (image, stored.auto_orient)
    };
    let image = image
        .filter(ItemImageInfo::is_local_file)
        .ok_or_else(|| format!("item {id} has no stored image {kind} {index}"))?;
    let side = i32::try_from(max_dimension.clamp(16, IMAGE_DIMENSION_MAX)).unwrap_or(i32::MAX);
    let options = ImageProcessingOptions {
        item_id: id,
        image,
        image_index: place,
        max_width: Some(side),
        max_height: Some(side),
        quality: IMAGE_QUALITY,
        supported_output_formats: vec![ImageFormat::Jpg],
        auto_orient,
        ..ImageProcessingOptions::default()
    };
    let made = block_on_until(
        view.cx,
        view.deadline,
        view.cx.images.process_image(&options),
    )?
    .map_err(failed)?;
    // What the processor cannot encode it hands back as it was stored: a GIF, a
    // file over the pixel limit, a broken one.
    let unusable = || format!("image {kind} {index} of item {id} cannot be made into a JPEG");
    if made.path == options.image.path {
        return Err(unusable());
    }
    let mut jpeg = Vec::new();
    std::fs::File::open(&made.path)
        .and_then(|file| {
            file.take(ANSWER_BYTES_MAX as u64 + 1)
                .read_to_end(&mut jpeg)
        })
        .map_err(|_| unusable())?;
    if jpeg.len() > ANSWER_BYTES_MAX {
        return Err(format!(
            "image {kind} {index} of item {id} is over {ANSWER_BYTES_MAX} bytes"
        ));
    }
    Ok(jpeg)
}
