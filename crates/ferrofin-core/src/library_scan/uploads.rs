//! Images uploaded to an item while the scan gathers its artwork (gl-2277).
//!
//! The scan reads an item's stored images, runs its image providers, and saves
//! the images they gave it. An image stored in between was uploaded meanwhile
//! and stays: it fills its type's slot, so an acquired image it meets is
//! dropped, and only the images the item had when its refresh started are
//! replaced. ACCEPTED DIVERGENCE (owner decision 2026-12-24): under "Replace
//! all images" upstream's `ItemImageProvider.RefreshImages` replaces an upload
//! that lands before its type's download.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::entities::ImageType;
use ferrofin_providers::image_policy::ImageAcquisitionPolicy;
use ferrofin_providers::local_images::same_image;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::ItemImageInfo;
use ferrofin_traits::persistence::ItemPersistenceService;
use ferrofin_traits::providers::ProviderManager;
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

use super::{FetcherPolicy, LibraryScanner, image_files_changed, short_type, written_art_dirs};
use crate::directory_cache::DirectoryCache;

/// What a refreshed item's stored images are compared with to find those
/// uploaded since its refresh started.
pub(super) struct Uploads<'a> {
    persistence: &'a dyn ItemPersistenceService,
    /// Whose metadata lock an upload holds until its image is stored.
    providers: Option<&'a dyn ProviderManager>,
    item_id: Uuid,
    /// The images the item had when its refresh started: in a scan, when the
    /// scan read the items of its window.
    at_start: &'a [ItemImageInfo],
    /// The images the refresh itself stored since.
    saved: OnceLock<Vec<ItemImageInfo>>,
}

/// The item's stored images, which no upload changes while this is held.
pub(super) struct Held {
    _metadata: Option<OwnedMutexGuard<()>>,
    /// All of them.
    pub(super) stored: Vec<ItemImageInfo>,
    /// Those uploaded since the refresh started.
    pub(super) uploaded: Vec<ItemImageInfo>,
}

fn contains(images: &[ItemImageInfo], image: &ItemImageInfo) -> bool {
    images.iter().any(|other| same_image(other, image))
}

fn names(images: &[ItemImageInfo], path: &str) -> bool {
    images.iter().any(|image| image.path == path)
}

/// Whether one of `uploaded` took `image`'s file or its type's only slot.
fn superseded(image: &ItemImageInfo, uploaded: &[ItemImageInfo]) -> bool {
    uploaded.iter().any(|upload| {
        upload.path == image.path
            || (upload.image_type == image.image_type && upload.image_type != ImageType::Backdrop)
    })
}

/// Takes the slot for an acquired image of `image_type`, held until its file
/// is written. `Err` when an upload took it: the uploaded images of the type,
/// which stand in for the acquired one. `images` are what the item has so far,
/// and `limit` how many of the type it may have.
pub(super) async fn claim(
    uploads: Option<&Uploads<'_>>,
    image_type: ImageType,
    images: &[&[ItemImageInfo]],
    limit: usize,
) -> Result<Option<Held>, Vec<ItemImageInfo>> {
    let Some(uploads) = uploads else {
        return Ok(None);
    };
    let held = uploads.hold().await;
    let mut uploaded = held.uploaded.clone();
    uploaded.retain(|upload| {
        upload.image_type == image_type && !images.iter().any(|images| names(images, &upload.path))
    });
    let filled = uploaded.len()
        + images
            .iter()
            .flat_map(|images| images.iter())
            .filter(|image| image.image_type == image_type)
            .count();
    if !uploaded.is_empty() && filled >= limit {
        return Err(uploaded);
    }
    Ok(Some(held))
}

/// `item_id`'s stored images.
async fn stored_images(
    persistence: &dyn ItemPersistenceService,
    item_id: Uuid,
) -> Result<Vec<ItemImageInfo>, ServiceError> {
    persistence
        .scan_stored_links(&[item_id])
        .await?
        .map(|mut links| links.remove(&item_id).map_or_default(|links| links.images))
        .ok_or_else(|| ServiceError::backend("the store does not list an item's images"))
}

impl Uploads<'_> {
    fn baseline(&self) -> &[ItemImageInfo] {
        self.saved.get().map_or(self.at_start, Vec::as_slice)
    }

    async fn stored(&self) -> Result<Vec<ItemImageInfo>, ServiceError> {
        stored_images(self.persistence, self.item_id).await
    }

    fn uploaded(&self, stored: &[ItemImageInfo]) -> Vec<ItemImageInfo> {
        stored
            .iter()
            .filter(|image| !contains(self.baseline(), image))
            .cloned()
            .collect()
    }

    /// Whether the refresh may replace the stored `image`: the item had it when
    /// the refresh started.
    pub(super) fn replaceable(&self, image: &ItemImageInfo) -> bool {
        contains(self.at_start, image)
    }

    /// Reads the item's stored images again and keeps uploads waiting.
    pub(super) async fn hold(&self) -> Held {
        let metadata = match self.providers {
            Some(providers) => Some(providers.lock_item_metadata(self.item_id).await),
            None => None,
        };
        let stored = self.stored().await.unwrap_or_else(|err| {
            tracing::warn!(%err, item_id = %self.item_id, "could not read the item's images again");
            self.baseline().to_vec()
        });
        Held {
            _metadata: metadata,
            uploaded: self.uploaded(&stored),
            stored,
        }
    }

    /// Whether this refresh acquired `image`, given that no upload did: a file
    /// in the item's art `folders` that is not its image from before.
    fn acquired(&self, image: &ItemImageInfo, folders: &[PathBuf]) -> bool {
        folders
            .iter()
            .any(|folder| Path::new(&image.path).starts_with(folder))
            && !contains(self.baseline(), image)
    }

    /// Puts the uploaded images first in `images`, in place of what they
    /// supersede and of the acquired Backdrops past `limit`; the acquired ones
    /// among these lose their files in `folders`. An image gone since leaves
    /// the list too: one the item had that its rows no longer name, and an
    /// acquired one whose file an upload removed.
    fn give_way(
        &self,
        images: &mut Vec<ItemImageInfo>,
        held: &Held,
        limit: usize,
        folders: &[PathBuf],
    ) {
        let uploaded = held.uploaded.as_slice();
        let new_backdrop = |image: &ItemImageInfo| {
            image.image_type == ImageType::Backdrop && self.acquired(image, folders)
        };
        let gone = |image: &ItemImageInfo| {
            if self.acquired(image, folders) {
                // A failed check is no missing file.
                matches!(Path::new(&image.path).try_exists(), Ok(false))
            } else {
                contains(self.baseline(), image) && !contains(&held.stored, image)
            }
        };
        let (mut kept, mut dropped): (Vec<_>, Vec<_>) = std::mem::take(images)
            .into_iter()
            .partition(|image| !superseded(image, uploaded) && !gone(image));
        let mut backdrops = uploaded
            .iter()
            .chain(&kept)
            .filter(|image| image.image_type == ImageType::Backdrop)
            .count();
        if uploaded
            .iter()
            .any(|image| image.image_type == ImageType::Backdrop)
        {
            while backdrops > limit
                && let Some(last) = kept.iter().rposition(new_backdrop)
            {
                dropped.push(kept.remove(last));
                backdrops -= 1;
            }
        }
        for image in dropped {
            if self.acquired(&image, folders)
                && !names(uploaded, &image.path)
                && !names(&kept, &image.path)
            {
                let _ = std::fs::remove_file(&image.path);
            }
        }
        images.extend_from_slice(uploaded);
        images.append(&mut kept);
    }

    /// Stores `images` as the item's, onto its rows as they are then: those
    /// uploaded since the refresh started stay, and one removed since is not
    /// brought back. `expected` is what the rows are taken to be.
    ///
    /// # Errors
    ///
    /// A storage failure.
    async fn save(
        &self,
        images: &[ItemImageInfo],
        mut expected: Vec<ItemImageInfo>,
    ) -> Result<(), ServiceError> {
        let mut merged = images.to_vec();
        while !self
            .persistence
            .save_item_images_if_unchanged(self.item_id, &expected, &merged)
            .await?
        {
            expected = self.stored().await?;
            merged = self.uploaded(&expected);
            let kept: Vec<_> = images
                .iter()
                .filter(|image| {
                    !superseded(image, &merged)
                        && (contains(&expected, image) || !contains(self.baseline(), image))
                })
                .cloned()
                .collect();
            merged.extend(kept);
        }
        Ok(())
    }

    /// [`save`](Self::save) once the refresh has measured its images.
    ///
    /// # Errors
    ///
    /// A storage failure.
    pub(super) async fn record(&self, images: &[ItemImageInfo]) -> Result<(), ServiceError> {
        self.save(images, self.baseline().to_vec()).await
    }
}

impl LibraryScanner {
    /// The images `item_id` has as its refresh starts; none when they cannot
    /// be read, and then the refresh replaces none.
    pub(super) async fn images_at_start(&self, item_id: Uuid) -> Vec<ItemImageInfo> {
        stored_images(self.persistence.as_ref(), item_id)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, %item_id, "failed to read the item's images");
                Vec::new()
            })
    }

    /// The watch over `item_id`'s images for a refresh that found it with the
    /// images `at_start`.
    pub(super) fn uploads<'a>(
        &'a self,
        item_id: Uuid,
        at_start: &'a [ItemImageInfo],
    ) -> Uploads<'a> {
        Uploads {
            persistence: self.persistence.as_ref(),
            providers: self.metadata_savers.as_deref(),
            item_id,
            at_start,
            saved: OnceLock::new(),
        }
    }

    /// [`finish_artwork`](Self::finish_artwork) for an item's own refresh,
    /// `previous` being its images from before. When the refresh acquired an
    /// image, or already holds the uploads off (`held`), what it publishes is
    /// stored before the next upload, which then replaces it as any other.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_item_artwork(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        images: &mut Vec<ItemImageInfo>,
        previous: Option<&[ItemImageInfo]>,
        policy: FetcherPolicy<'_>,
        held: Option<Held>,
        dirs: Option<&DirectoryCache>,
    ) -> bool {
        let folders = self
            .metadata_dir
            .as_ref()
            .map_or_default(|root| written_art_dirs(&root.resolve(), row));
        let Some((uploads, held)) = (match (policy.uploads, held) {
            (Some(uploads), Some(held)) => Some((uploads, held)),
            (Some(uploads), None)
                if images.iter().any(|image| uploads.acquired(image, &folders)) =>
            {
                Some((uploads, uploads.hold().await))
            }
            _ => None,
        }) else {
            return self
                .finish_artwork(item_id, row, images, previous, dirs)
                .await;
        };
        let limit =
            ImageAcquisitionPolicy::new(policy.options, short_type(row)).limit(ImageType::Backdrop);
        uploads.give_way(images, &held, limit, &folders);
        // The saver deletes the previous image at a new one's index of its
        // type: the uploads come first in both lists, so never one of them.
        let mut previous = held.uploaded.clone();
        for old in &held.stored {
            if !names(&held.uploaded, &old.path) {
                previous.push(old.clone());
            }
        }
        let failed = self
            .publish_media_artwork(row, images, &previous, dirs)
            .await
            > 0;
        if !images.is_empty() && image_files_changed(images, Some(&held.stored)) {
            match uploads.save(images, held.stored.clone()).await {
                Ok(()) => {
                    let _ = uploads.saved.set(images.clone());
                }
                Err(err) => {
                    tracing::warn!(%err, %item_id, "failed to save the artwork just published");
                }
            }
        }
        drop(held);
        self.fill_image_metadata(item_id, images).await;
        failed
    }

    /// Records `images`, the artwork an item's pass found or downloaded, as
    /// its image rows: nothing when the set did not change. A failure is
    /// logged, not fatal.
    pub(super) async fn record_artwork(
        &self,
        uploads: &Uploads<'_>,
        images: Option<&[ItemImageInfo]>,
    ) {
        if let Some(images) = images
            && let Err(err) = uploads.record(images).await
        {
            tracing::warn!(%err, item_id = %uploads.item_id, "failed to persist discovered artwork");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_persistence_service::FerrofinItemPersistenceService;
    use crate::test_support::{image_info, seed_images, seed_item, test_db};
    use ferrofin_model::data::BaseItemKind;

    /// An item that had `at_start` and is now stored with `stored`.
    async fn store(stored: &[ItemImageInfo]) -> (FerrofinItemPersistenceService, Uuid) {
        let db = test_db().await;
        let item_id = Uuid::new_v4();
        seed_item(&db, item_id, BaseItemKind::Movie).await;
        seed_images(&db, item_id, stored).await;
        (FerrofinItemPersistenceService::new(db), item_id)
    }

    fn uploads<'a>(
        (persistence, item_id): &'a (FerrofinItemPersistenceService, Uuid),
        at_start: &'a [ItemImageInfo],
    ) -> Uploads<'a> {
        Uploads {
            persistence,
            providers: None,
            item_id: *item_id,
            at_start,
            saved: OnceLock::new(),
        }
    }

    fn image(image_type: ImageType, path: &str) -> ItemImageInfo {
        image_info(image_type, path, None)
    }

    #[tokio::test]
    async fn an_uploaded_backdrop_takes_one_of_the_slots() {
        let old = image(ImageType::Backdrop, "/art/backdrop.jpg");
        let upload = image(ImageType::Backdrop, "/art/backdrop1.jpg");
        let new = image(ImageType::Backdrop, "/art/backdrop2.jpg");
        let store = store(&[old.clone(), upload.clone()]).await;
        let at_start = [old];
        let uploads = uploads(&store, &at_start);
        let acquired = std::slice::from_ref(&new);

        let full = claim(Some(&uploads), ImageType::Backdrop, &[acquired], 2).await;
        assert_eq!(full.err(), Some(vec![upload.clone()]));
        let free = claim(Some(&uploads), ImageType::Backdrop, &[acquired], 3).await;
        let held = free.ok().flatten().expect("a slot");
        assert_eq!(held.uploaded, [upload]);
    }

    #[tokio::test]
    async fn acquired_images_give_way_with_their_files() {
        let folder = tempfile::tempdir().expect("tempdir");
        let acquired = |image_type, name: &str| {
            let path = folder.path().join(name);
            std::fs::write(&path, name).expect("file");
            image(image_type, &path.to_string_lossy())
        };
        let poster = acquired(ImageType::Primary, "poster.jpg");
        let first = acquired(ImageType::Backdrop, "backdrop.jpg");
        let second = acquired(ImageType::Backdrop, "backdrop1.jpg");
        // An upload was written over it: a Backdrop takes the first name no
        // stored row has.
        let gone = acquired(ImageType::Backdrop, "backdrop2.jpg");
        std::fs::remove_file(&gone.path).expect("remove");
        let uploaded = [
            image(ImageType::Primary, "/media/poster.png"),
            image(ImageType::Backdrop, "/media/backdrop.png"),
        ];
        let store = store(&uploaded).await;
        let uploads = uploads(&store, &[]);

        let mut images = vec![poster.clone(), gone, first.clone(), second.clone()];
        let held = uploads.hold().await;
        uploads.give_way(&mut images, &held, 2, &[folder.path().to_owned()]);

        assert_eq!(
            images,
            [&uploaded[..], std::slice::from_ref(&first)].concat()
        );
        assert!(Path::new(&first.path).exists());
        assert!(!Path::new(&poster.path).exists() && !Path::new(&second.path).exists());
    }

    /// The final save, when the images changed after the refresh saw them last.
    #[tokio::test]
    async fn a_refresh_saves_its_images_onto_the_rows_as_they_are() {
        let old = image(ImageType::Primary, "/art/poster.jpg");
        let removed = image(ImageType::Thumb, "/art/thumb.jpg");
        let logo = image(ImageType::Logo, "/art/logo.jpg");
        let upload = image(ImageType::Primary, "/art/poster.png");
        let store = store(&[upload.clone(), logo.clone()]).await;
        let at_start = [old.clone(), removed.clone(), logo.clone()];
        let uploads = uploads(&store, &at_start);

        let measured = ItemImageInfo { width: 5, ..logo };
        let art = image(ImageType::Art, "/art/clearart.png");
        uploads
            .record(&[old, removed, measured.clone(), art.clone()])
            .await
            .expect("save");

        let stored = uploads.stored().await.expect("rows");
        assert_eq!(stored.len(), 3, "{stored:?}");
        for image in [upload, measured, art] {
            assert!(stored.contains(&image), "{image:?} in {stored:?}");
        }
    }
}
