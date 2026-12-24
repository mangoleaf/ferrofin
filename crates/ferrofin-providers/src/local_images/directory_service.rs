//! The directory abstraction the local-image providers scan through and the
//! NFO parser resolves local artwork paths with.
//!
//! Port of the file-system surfaces those C# callers depend on:
//! `MediaBrowser.Controller.Providers.IDirectoryService` (directory enumeration
//! and `GetFile`) and the subset of `MediaBrowser.Model.IO.IFileSystem.GetFiles`
//! the image providers call for image-extension-filtered listings. They are
//! folded into one small [`DirectoryService`] trait so the un-mockable
//! filesystem I/O lives behind a seam: the scan implements it over its shared
//! directory cache, everything else uses [`FsDirectoryService`] (real
//! `std::fs`), and the unit tests drive an in-memory / temp-dir fake.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ferrofin_util::file_helper::link_target;

use crate::container_types::FileSystemMetadata;

/// The image extensions the local-image providers recognise.
///
/// Port of `BaseItem.SupportedImageExtensions`
/// (`.png .jpg .jpeg .webp .tbn .gif .svg`). Order is significant: the providers
/// stable-sort candidate files by each file's index in this array, so a `.png`
/// is preferred over a `.jpg` of the same name, etc.
pub const SUPPORTED_IMAGE_EXTENSIONS: [&str; 7] =
    [".png", ".jpg", ".jpeg", ".webp", ".tbn", ".gif", ".svg"];

/// Returns the index of `extension` (leading dot, any case) in
/// [`SUPPORTED_IMAGE_EXTENSIONS`], or `usize::MAX` when it is not a supported
/// image extension.
///
/// Port of `Array.IndexOf(BaseItem.SupportedImageExtensions, ext)`, which
/// returns `-1` for a miss; the providers stable-sort by this value, so a miss
/// sorts last (hence `usize::MAX`).
#[must_use]
pub fn supported_image_extension_index(extension: &str) -> usize {
    SUPPORTED_IMAGE_EXTENSIONS
        .iter()
        .position(|e| e.eq_ignore_ascii_case(extension))
        .unwrap_or(usize::MAX)
}

/// Returns whether `extension` (leading dot, any case) is a supported image
/// extension.
///
/// Port of
/// `BaseItem.SupportedImageExtensions.Contains(ext, StringComparison.OrdinalIgnoreCase)`.
#[must_use]
pub fn is_supported_image_extension(extension: &str) -> bool {
    SUPPORTED_IMAGE_EXTENSIONS
        .iter()
        .any(|e| e.eq_ignore_ascii_case(extension))
}

/// The file at `path`, when an NFO may name it as artwork: the one check
/// between a path in an NFO's `<thumb>` and an image row, whose file
/// `GET /Items/{id}/Images/{type}` serves without a sign-in.
///
/// Upstream takes any file that exists (`BaseNfoParser.FetchThumbNode` →
/// `IDirectoryService.GetFile`), and that route then serves it.
/// Accepted divergence (owner decision 2026-12-23): only an existing regular
/// file whose extension is in [`SUPPORTED_IMAGE_EXTENSIONS`], and for a
/// symbolic link the file it ends at must have one too. The path must be
/// absolute; a `file:` URI is not one, as upstream looks the URI up as a path
/// and never finds it. Its `.` and `..` are resolved, as `FileInfo.FullName`
/// has them: callers decide by a path's first folders which files the server
/// may move or delete.
///
/// A path that is no image name costs no filesystem call, any other one stat
/// (a link, its resolution and a second one).
#[must_use]
pub fn nfo_image_file(path: &str) -> Option<FileSystemMetadata> {
    let named_as_image = |path: &Path| {
        path.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| is_supported_image_extension(&format!(".{extension}")))
    };
    let path = ferrofin_util::path_helper::get_full_path(path);
    if !path.is_absolute() || !named_as_image(&path) {
        return None;
    }
    let mut metadata = std::fs::symlink_metadata(&path).ok()?;
    if metadata.is_symlink() {
        let target = std::fs::canonicalize(&path).ok()?;
        if !named_as_image(&target) {
            return None;
        }
        metadata = std::fs::metadata(target).ok()?;
    }
    metadata
        .is_file()
        .then(|| fs_metadata_from(&path, &metadata))
}

/// The directory seam the local-image providers scan through and the NFO
/// parser resolves local artwork paths with.
///
/// Port of the union of `IDirectoryService` (folder enumeration and `GetFile`)
/// and the image-filtered `IFileSystem.GetFiles` calls the providers make. The
/// listing methods take absolute paths and must tolerate a non-existent path by
/// returning an empty list (the C# providers guard every call site with a
/// `Directory.Exists` check and treat a missing directory as "no images");
/// [`get_file`](Self::get_file) answers `None` for any path it cannot resolve.
pub trait DirectoryService: Send + Sync {
    /// Lists every entry (files *and* subdirectories) directly under `path`.
    ///
    /// Port of `IDirectoryService.GetFileSystemEntries(path)`, which returns
    /// the cached array itself: a memoizing implementation hands out the
    /// listing it holds rather than a copy. Returns an empty list when `path`
    /// does not exist or is not a directory.
    fn file_system_entries(&self, path: &str) -> Arc<[FileSystemMetadata]>;

    /// Lists the files (not subdirectories) directly under `path`.
    ///
    /// Port of `IDirectoryService.GetFiles(path)`. Returns an empty list when
    /// `path` does not exist or is not a directory.
    fn files(&self, path: &str) -> Vec<FileSystemMetadata> {
        self.file_system_entries(path)
            .iter()
            .filter(|e| !e.is_directory)
            .cloned()
            .collect()
    }

    /// Returns the file (not a directory) at `path`, or `None` when nothing is
    /// there.
    ///
    /// Port of `IDirectoryService.GetFile(path)`. Upstream stats the path, as
    /// [`FsDirectoryService`] does. This default looks the file up in its
    /// folder's listing instead, so it answers with what the listing holds: a
    /// link as the listing classifies it, the metadata it carries (the scan's
    /// cache stats image files only), and a file created after the folder was
    /// listed only once the listing is refreshed.
    fn get_file(&self, path: &str) -> Option<FileSystemMetadata> {
        let path = Path::new(path);
        let name = path.file_name()?.to_str()?;
        let folder = path.parent()?.to_str()?;
        self.file_system_entries(folder)
            .iter()
            .find(|e| !e.is_directory && e.name == name)
            .cloned()
    }

    /// Lists the subdirectories directly under `path`.
    ///
    /// Port of `IDirectoryService.GetDirectories(path)`. Returns an empty list
    /// when `path` does not exist or is not a directory.
    fn directories(&self, path: &str) -> Vec<FileSystemMetadata> {
        self.file_system_entries(path)
            .iter()
            .filter(|e| e.is_directory)
            .cloned()
            .collect()
    }

    /// Lists the image files under `path`, filtered to
    /// [`SUPPORTED_IMAGE_EXTENSIONS`], optionally recursing into subdirectories.
    ///
    /// Port of `IFileSystem.GetFiles(path, SupportedImageExtensions, true, recursive)`.
    /// Returns an empty list when `path` does not exist.
    fn image_files(&self, path: &str, recursive: bool) -> Vec<FileSystemMetadata> {
        let mut out: Vec<FileSystemMetadata> = Vec::new();
        for entry in self.file_system_entries(path).iter() {
            if entry.is_directory {
                if recursive {
                    out.extend(self.image_files(&entry.full_name, recursive));
                }
                continue;
            }
            if entry
                .extension
                .as_deref()
                .is_some_and(is_supported_image_extension)
            {
                out.push(entry.clone());
            }
        }
        out
    }
}

/// A [`DirectoryService`] backed by the real filesystem via `std::fs`.
///
/// Port of the concrete `DirectoryService` / `ManagedFileSystem` pairing: it
/// reads directories off disk and **memoizes each listing for the lifetime of
/// the instance**, exactly like the upstream `DirectoryService._cache`
/// (`ConcurrentDictionary<string, FileSystemMetadata[]>`). The memo is the
/// reason that class exists: every lookup of a folder within the instance's
/// lifetime shares one `readdir` sweep (plus a `stat` per entry, and a link's
/// [`link_target`]), so a caller that looks a folder up more than once lists
/// it once. A missing directory
/// memoizes as an empty listing, matching the upstream
/// `DirectoryNotFoundException → []` branch.
///
/// Lifetime is the instance, so callers scope freshness by scoping the service:
/// upstream constructs one per refresh operation. Ferrofin's scan shares its own
/// directory cache across a run instead, and builds one of these per item only
/// where it has none. Real filesystem I/O happens here, so the parity/coverage
/// numbers exercise [`DirectoryService`]'s default logic through an in-memory
/// fake instead.
#[derive(Debug, Default)]
pub struct FsDirectoryService {
    /// Memoized `path → entries`, mirroring the upstream `_cache`.
    cache: Mutex<HashMap<String, Arc<[FileSystemMetadata]>>>,
}

impl FsDirectoryService {
    /// Creates a filesystem-backed directory service with an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads `path` off disk (the uncached listing). A link lists as its
    /// [`link_target`], as in the scan's own listing; one without a target is
    /// a file of no length that does not exist (`GetFileSystemMetadata`).
    fn read_entries(path: &str) -> Vec<FileSystemMetadata> {
        let Ok(read_dir) = std::fs::read_dir(path) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for entry in read_dir.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let full_path = entry.path();
            out.push(if metadata.is_symlink() {
                link_target(&full_path).map_or_else(
                    |_| FileSystemMetadata {
                        exists: false,
                        length: 0,
                        ..fs_metadata_from(&full_path, &metadata)
                    },
                    |target| fs_metadata_from(&full_path, &target),
                )
            } else {
                fs_metadata_from(&full_path, &metadata)
            });
        }
        out
    }
}

impl DirectoryService for FsDirectoryService {
    fn file_system_entries(&self, path: &str) -> Arc<[FileSystemMetadata]> {
        // A poisoned lock must not fail a scan: fall back to an uncached read.
        let Ok(mut cache) = self.cache.lock() else {
            return Self::read_entries(path).into();
        };
        if let Some(hit) = cache.get(path) {
            return Arc::clone(hit);
        }
        let entries: Arc<[FileSystemMetadata]> = Self::read_entries(path).into();
        cache.insert(path.to_owned(), Arc::clone(&entries));
        entries
    }

    /// Stats `path`, following links, as upstream's `GetFileSystemEntry` does
    /// (`IFileSystem.GetFileSystemInfo`); unlike upstream, the answer is not
    /// memoized.
    fn get_file(&self, path: &str) -> Option<FileSystemMetadata> {
        let metadata = std::fs::metadata(path).ok()?;
        (!metadata.is_dir()).then(|| fs_metadata_from(Path::new(path), &metadata))
    }
}

/// Builds a [`FileSystemMetadata`] from a path and its `std::fs::Metadata`.
///
/// Mirrors how `ManagedFileSystem.GetFileSystemInfo` fills the DTO: `Extension`
/// carries the leading dot, `Name` is the final path component, `Length` is the
/// byte size (directories report `0`).
fn fs_metadata_from(path: &Path, metadata: &std::fs::Metadata) -> FileSystemMetadata {
    let is_directory = metadata.is_dir();
    let name = path
        .file_name()
        .map_or_default(|n| n.to_string_lossy().into_owned());
    let extension = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()));
    #[allow(clippy::cast_possible_wrap)]
    let length = if is_directory {
        0
    } else {
        metadata.len() as i64
    };
    FileSystemMetadata {
        exists: true,
        full_name: path.to_string_lossy().into_owned(),
        name,
        extension,
        length,
        is_directory,
    }
}
