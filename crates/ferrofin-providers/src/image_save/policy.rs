//! Media-adjacent destinations from the pinned ImageSaver naming conventions.
use std::path::{Path, PathBuf};

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::configuration::ImageSavingConvention;
use ferrofin_model::entities::ImageType;
use ferrofin_traits::options::ItemImageInfo;

pub(super) fn short_kind(item: &BaseItemEntity) -> &str {
    item.type_.rsplit('.').next().unwrap_or_default()
}

fn filesystem(item: &BaseItemEntity) -> bool {
    item.path
        .as_deref()
        .is_some_and(|path| Path::new(path).is_absolute())
        && !item.channel_id.as_deref().is_some_and(|channel| {
            !channel.is_empty() && uuid::Uuid::parse_str(channel).map_or(true, |id| !id.is_nil())
        })
}

pub(super) fn eligible(
    item: &BaseItemEntity,
    series: Option<&BaseItemEntity>,
    kind: ImageType,
) -> bool {
    if item.extra_type.is_some()
        || matches!(short_kind(item), "Audio" | "Photo")
        || (short_kind(item) == "Episode" && kind != ImageType::Primary)
    {
        return false;
    }
    filesystem(item) || (short_kind(item) == "Season" && series.is_some_and(filesystem))
}

fn containing_folder(item: &BaseItemEntity) -> Option<PathBuf> {
    let path = item.path.as_deref()?;
    // `ContainingFolderPath => Path` (`Genre.cs:26`, `MusicGenre.cs:35`,
    // `Person.cs:27`, `Studio.cs:25`, `Year.cs:31`, `MusicArtist.cs:56`): a
    // by-name item's row is no folder, but its path is its folder.
    let by_name = matches!(
        short_kind(item),
        "Genre" | "MusicGenre" | "Person" | "Studio" | "Year" | "MusicArtist"
    );
    if by_name {
        return Some(PathBuf::from(path));
    }
    // `Video.ContainingFolderPath`: a stacked rip's is its set's folder.
    Some(PathBuf::from(
        ferrofin_db::item_data::containing_folder_path_at(item, path),
    ))
    .filter(|folder| !folder.as_os_str().is_empty())
}

/// The folder every one of [`DestinationPolicy::destinations`] lies in: a
/// season's series folder (`seasonNN-…`), an episode's own directory (its
/// thumb's), otherwise the containing folder.
pub(super) fn art_folder(
    item: &BaseItemEntity,
    series: Option<&BaseItemEntity>,
) -> Option<PathBuf> {
    match series.and_then(|series| series.path.as_deref()) {
        Some(series) if short_kind(item) == "Season" => Some(PathBuf::from(series)),
        _ if short_kind(item) == "Episode" => Path::new(item.path.as_deref()?)
            .parent()
            .map(Path::to_path_buf),
        _ => containing_folder(item).or_else(|| series.and_then(containing_folder)),
    }
}

/// The folder of art `file` lies in, by its name. `metadata` is an episode's
/// (`EpisodeLocalImageProvider`).
fn art_subfolder(file: &Path) -> Option<&Path> {
    file.parent().filter(|parent| {
        parent.file_name().is_some_and(|name| {
            ["extrafanart", "extrathumbs", "metadata"]
                .iter()
                .any(|art| name.eq_ignore_ascii_case(art))
        })
    })
}

/// Whether `file` lies where the item's art is saved or found beside it: in
/// its [`art_folder`] or its own folder, or in a folder of art there, unless
/// that folder is a link: its files are elsewhere on the disk. Any other
/// folder below holds other media: a movie that lies in its library's root
/// has the folders of every other movie below its own.
pub(super) fn in_art_folder(
    item: &BaseItemEntity,
    series: Option<&BaseItemEntity>,
    file: &Path,
) -> bool {
    let Some(parent) = file.parent() else {
        return false;
    };
    let folder = art_subfolder(file)
        .filter(|art| !art.is_symlink())
        .and_then(Path::parent);
    [art_folder(item, series), containing_folder(item)]
        .into_iter()
        .flatten()
        .any(|art| parent == art || folder == Some(art.as_path()))
}

fn season_filename(item: &BaseItemEntity, name: &str, extension: &str) -> Option<String> {
    let season = item.index_number?;
    let marker = if season == 0 {
        "-specials".to_owned()
    } else {
        ferrofin_util::string_extensions::zero_padded(season, 2)
    };
    Some(format!("season{marker}-{name}{extension}"))
}

fn mixed_path(
    item: &BaseItemEntity,
    kind: ImageType,
    name: &str,
    extension: &str,
) -> Option<PathBuf> {
    let path = Path::new(item.path.as_deref()?);
    let name = if kind == ImageType::Primary {
        "poster"
    } else {
        name
    };
    Some(
        path.parent()?
            .join(format!("{}-{name}{extension}", path.file_stem()?.to_str()?)),
    )
}

fn backdrop_name(
    images: &[ItemImageInfo],
    zero: &str,
    prefix: &str,
    index: usize,
    taken: impl Fn(&str) -> bool,
) -> String {
    if index == 0 {
        return zero.to_owned();
    }
    let mut number = 1_u64;
    loop {
        let name = format!("{prefix}{number}");
        if !taken(&name)
            && !images.iter().any(|image| {
                image.image_type == ImageType::Backdrop
                    && Path::new(&image.path)
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .is_some_and(|stem| stem.eq_ignore_ascii_case(&name))
            })
        {
            return name;
        }
        number += 1;
    }
}

pub(super) struct DestinationPolicy<'a> {
    pub item: &'a BaseItemEntity,
    pub series: Option<&'a BaseItemEntity>,
    pub convention: ImageSavingConvention,
    pub extra_thumbs: bool,
    pub images: &'a [ItemImageInfo],
}

impl DestinationPolicy<'_> {
    // Keep the pinned per-kind naming table together for comparison with ImageSaver.
    #[allow(clippy::too_many_lines)]
    pub fn destinations(&self, kind: ImageType, extension: &str, index: usize) -> Vec<PathBuf> {
        let Self {
            item,
            series,
            convention,
            extra_thumbs,
            images,
        } = *self;
        let Some(folder) = containing_folder(item).or_else(|| series.and_then(containing_folder))
        else {
            return Vec::new();
        };
        let series_folder = series
            .and_then(|series| series.path.as_deref())
            .map(Path::new);
        let season = short_kind(item) == "Season";
        let compatible = convention != ImageSavingConvention::Legacy;
        let normalized = extension.to_ascii_lowercase();
        let extension = if !compatible && extension.eq_ignore_ascii_case(".jpeg") {
            ".jpg"
        } else if !compatible {
            &normalized
        } else {
            extension
        };
        if compatible && kind == ImageType::Backdrop {
            if item.is_in_mixed_folder {
                return mixed_path(
                    item,
                    kind,
                    &if index == 0 {
                        "fanart".into()
                    } else {
                        format!("fanart{index}")
                    },
                    extension,
                )
                .into_iter()
                .collect();
            }
            if index == 0 {
                if season
                    && let (Some(series), Some(name)) =
                        (series_folder, season_filename(item, "fanart", extension))
                {
                    return vec![series.join(name)];
                }
                return vec![folder.join(format!("fanart{extension}"))];
            }
            // Nothing in a linked folder is written over ([`in_art_folder`]).
            let kept = |file: &Path| {
                file.parent().is_some_and(Path::is_symlink) && file.symlink_metadata().is_ok()
            };
            let extra = folder.join("extrafanart");
            let fanart = |name: &str| extra.join(format!("{name}{extension}"));
            let name = backdrop_name(images, "fanart", "fanart", index, |name| {
                kept(&fanart(name))
            });
            let mut paths = vec![fanart(&name)];
            let thumb = folder
                .join("extrathumbs")
                .join(format!("thumb{index}{extension}"));
            if extra_thumbs && !kept(&thumb) {
                paths.push(thumb);
            }
            return paths;
        }
        let season_name = match kind {
            ImageType::Primary => Some("poster"),
            ImageType::Thumb => Some("landscape"),
            ImageType::Banner => Some("banner"),
            ImageType::Logo => Some("logo"),
            ImageType::Backdrop if index == 0 => Some("fanart"),
            _ => None,
        };
        if season
            && let (Some(series), Some(name)) = (
                series_folder,
                season_name.and_then(|name| season_filename(item, name, extension)),
            )
        {
            return vec![series.join(name)];
        }
        if kind == ImageType::Primary && short_kind(item) == "Episode" {
            let Some(path) = item.path.as_deref().map(Path::new) else {
                return Vec::new();
            };
            // `Path.GetDirectoryName(item.Path)`, not `ContainingFolderPath`:
            // a disc rip's thumb sits beside the rip, where it is read.
            let (Some(parent), Some(stem)) = (
                path.parent(),
                path.file_stem().and_then(|stem| stem.to_str()),
            ) else {
                return Vec::new();
            };
            return vec![parent.join(format!("{stem}-thumb{extension}"))];
        }
        if compatible
            && kind == ImageType::Primary
            && (item.is_in_mixed_folder || short_kind(item) == "MusicVideo")
        {
            return mixed_path(item, kind, "", extension).into_iter().collect();
        }
        let name = match kind {
            ImageType::Primary => {
                if !compatible || matches!(short_kind(item), "MusicAlbum" | "MusicArtist") {
                    "folder".into()
                } else {
                    "poster".into()
                }
            }
            ImageType::Backdrop => backdrop_name(images, "backdrop", "backdrop", index, |_| false),
            ImageType::Thumb => "landscape".into(),
            ImageType::Art => "clearart".into(),
            ImageType::BoxRear => "back".into(),
            ImageType::Disc => {
                if short_kind(item) == "MusicAlbum" {
                    "cdart".into()
                } else {
                    "disc".into()
                }
            }
            _ => format!("{kind:?}").to_ascii_lowercase(),
        };
        if item.is_in_mixed_folder {
            mixed_path(item, kind, &name, extension)
                .into_iter()
                .collect()
        } else {
            vec![folder.join(format!("{name}{extension}"))]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(kind: &str, path: &str, folder: bool) -> BaseItemEntity {
        BaseItemEntity {
            type_: format!("MediaBrowser.Controller.Entities.{kind}"),
            path: Some(path.into()),
            is_folder: folder,
            ..Default::default()
        }
    }
    fn image(path: &str) -> ItemImageInfo {
        ItemImageInfo {
            path: path.into(),
            image_type: ImageType::Backdrop,
            date_modified: chrono::Utc::now(),
            width: 1,
            height: 1,
            blur_hash: None,
        }
    }
    fn destination(
        item: &BaseItemEntity,
        convention: ImageSavingConvention,
        kind: ImageType,
    ) -> Vec<PathBuf> {
        DestinationPolicy {
            item,
            series: None,
            convention,
            extra_thumbs: false,
            images: &[],
        }
        .destinations(kind, ".png", 0)
    }
    #[test]
    fn movie_and_music_names_follow_both_conventions() {
        for (kind, folder, compatible) in [
            ("Movie", false, "poster"),
            ("MusicVideo", false, "Film-poster"),
            ("MusicAlbum", true, "folder"),
            ("MusicArtist", true, "folder"),
            ("PhotoAlbum", true, "poster"),
            ("Person", true, "poster"),
        ] {
            let item = row(
                kind,
                if folder {
                    "/media/Album"
                } else {
                    "/media/Album/Film.mkv"
                },
                folder,
            );
            assert_eq!(
                destination(&item, ImageSavingConvention::Legacy, ImageType::Primary),
                vec![PathBuf::from("/media/Album/folder.png")]
            );
            assert_eq!(
                destination(&item, ImageSavingConvention::Compatible, ImageType::Primary),
                vec![PathBuf::from(format!("/media/Album/{compatible}.png"))]
            );
        }
        for (kind, name) in [
            (ImageType::Thumb, "landscape"),
            (ImageType::Art, "clearart"),
            (ImageType::BoxRear, "back"),
            (ImageType::Disc, "disc"),
            (ImageType::Logo, "logo"),
            (ImageType::Banner, "banner"),
        ] {
            assert_eq!(
                destination(
                    &row("Movie", "/media/Film.mkv", false),
                    ImageSavingConvention::Legacy,
                    kind
                ),
                vec![PathBuf::from(format!("/media/{name}.png"))]
            );
        }
        assert_eq!(
            destination(
                &row("MusicAlbum", "/music/Album", true),
                ImageSavingConvention::Compatible,
                ImageType::Disc
            ),
            vec![PathBuf::from("/music/Album/cdart.png")]
        );
    }
    /// A by-name item's `ContainingFolderPath` is its own path, though its row
    /// is no folder, so each keeps its own artwork: genres, people, studios,
    /// years (and by-name artists, below).
    #[test]
    fn genres_save_inside_their_own_path() {
        for kind in ["Genre", "MusicGenre", "Person", "Studio", "Year"] {
            let genre = row(kind, "/meta/Genre/Crime", false);
            assert_eq!(
                destination(&genre, ImageSavingConvention::Legacy, ImageType::Primary),
                vec![PathBuf::from("/meta/Genre/Crime/folder.png")]
            );
            assert_eq!(
                destination(
                    &genre,
                    ImageSavingConvention::Compatible,
                    ImageType::Primary
                ),
                vec![PathBuf::from("/meta/Genre/Crime/poster.png")]
            );
        }
    }
    /// A by-name artist (`MusicArtist.ContainingFolderPath => Path`) keeps its
    /// art in its own folder, named `folder` in both conventions, as every
    /// artist's Primary is.
    #[test]
    fn a_by_name_artist_saves_inside_its_own_path() {
        let artist = row("MusicArtist", "/meta/artists/Band", false);
        for convention in [
            ImageSavingConvention::Legacy,
            ImageSavingConvention::Compatible,
        ] {
            assert_eq!(
                destination(&artist, convention, ImageType::Primary),
                vec![PathBuf::from("/meta/artists/Band/folder.png")]
            );
        }
    }

    #[test]
    fn episodes_mixed_folders_and_discs_use_the_media_path() {
        let mut movie = row("Movie", "/media/Film.mkv", false);
        movie.is_in_mixed_folder = true;
        for convention in [
            ImageSavingConvention::Legacy,
            ImageSavingConvention::Compatible,
        ] {
            assert_eq!(
                destination(&movie, convention, ImageType::Primary),
                vec![PathBuf::from("/media/Film-poster.png")]
            );
            assert_eq!(
                destination(
                    &row("Episode", "/tv/Season/Show.S01E01.mkv", false),
                    convention,
                    ImageType::Primary
                ),
                vec![PathBuf::from("/tv/Season/Show.S01E01-thumb.png")]
            );
        }
        let policy = DestinationPolicy {
            item: &movie,
            series: None,
            convention: ImageSavingConvention::Compatible,
            extra_thumbs: true,
            images: &[],
        };
        assert_eq!(
            policy.destinations(ImageType::Backdrop, ".png", 2),
            vec![PathBuf::from("/media/Film-fanart2.png")]
        );
        movie.is_in_mixed_folder = false;
        movie.path = Some("/media/DVD".into());
        movie.data = Some(r#"{"VideoType":"Dvd"}"#.into());
        assert_eq!(
            destination(&movie, ImageSavingConvention::Legacy, ImageType::Primary),
            vec![PathBuf::from("/media/DVD/folder.png")]
        );
        movie.data = Some(r#"{"VideoType":"Dvd","IsPlaceHolder":true}"#.into());
        assert_eq!(
            destination(&movie, ImageSavingConvention::Legacy, ImageType::Primary),
            vec![PathBuf::from("/media/folder.png")]
        );
    }
    /// A stacked rip's art goes in the set's folder, not its first disc's
    /// (`Video.ContainingFolderPath`: `IsStacked` first).
    #[test]
    fn a_stacked_rip_saves_into_its_set_folder() {
        let mut movie = row("Movie", "/media/Set/Set - Disc 1", false);
        movie.data =
            Some(r#"{"VideoType":"BluRay","AdditionalParts":["/media/Set/Set - Disc 2"]}"#.into());
        assert_eq!(
            destination(
                &movie,
                ImageSavingConvention::Compatible,
                ImageType::Primary
            ),
            vec![PathBuf::from("/media/Set/poster.png")]
        );
        let policy = DestinationPolicy {
            item: &movie,
            series: None,
            convention: ImageSavingConvention::Compatible,
            extra_thumbs: true,
            images: &[],
        };
        assert_eq!(
            policy.destinations(ImageType::Backdrop, ".png", 1),
            vec![
                PathBuf::from("/media/Set/extrafanart/fanart1.png"),
                PathBuf::from("/media/Set/extrathumbs/thumb1.png"),
            ]
        );
        assert_eq!(art_folder(&movie, None), Some(PathBuf::from("/media/Set")));
    }
    /// An episode's thumb goes beside its path (`Path.GetDirectoryName(
    /// item.Path)`), not in its containing folder, which for a disc rip is
    /// the rip's own: `EpisodeLocalImageProvider` reads it there.
    #[test]
    fn a_disc_episodes_thumb_saves_beside_it() {
        let mut episode = row("Episode", "/tv/Show/Season 1/S01E01", false);
        episode.data = Some(r#"{"VideoType":"Dvd"}"#.into());
        for convention in [
            ImageSavingConvention::Legacy,
            ImageSavingConvention::Compatible,
        ] {
            assert_eq!(
                destination(&episode, convention, ImageType::Primary),
                vec![PathBuf::from("/tv/Show/Season 1/S01E01-thumb.png")]
            );
        }
        assert_eq!(
            art_folder(&episode, None),
            Some(PathBuf::from("/tv/Show/Season 1"))
        );
    }
    #[test]
    fn physical_and_virtual_seasons_publish_series_art_and_specials() {
        let series = row("Series", "/tv/Show", true);
        for path in [Some("/tv/Show/Season 01".into()), None] {
            let mut season = row("Season", "", true);
            season.path = path;
            for index in [-1_i64, 0, 1, 12] {
                season.index_number = Some(index);
                for (kind, name) in [
                    (ImageType::Primary, "poster"),
                    (ImageType::Backdrop, "fanart"),
                    (ImageType::Thumb, "landscape"),
                    (ImageType::Banner, "banner"),
                    (ImageType::Logo, "logo"),
                ] {
                    let policy = DestinationPolicy {
                        item: &season,
                        series: Some(&series),
                        convention: ImageSavingConvention::Legacy,
                        extra_thumbs: false,
                        images: &[],
                    };
                    let marker = if index == 0 {
                        "-specials".into()
                    } else {
                        format!(
                            "{}{:02}",
                            if index < 0 { "-" } else { "" },
                            index.unsigned_abs()
                        )
                    };
                    assert_eq!(
                        policy.destinations(kind, ".jpeg", 0),
                        vec![PathBuf::from(format!("/tv/Show/season{marker}-{name}.jpg"))]
                    );
                }
            }
        }
    }
    #[test]
    fn backdrops_choose_unused_names_and_optional_duplicate_outputs() {
        let item = row("Movie", "/media/Film/Film.mkv", false);
        let images = [
            image("/media/Film/backdrop1.jpg"),
            image("/media/Film/BACKDROP2.png"),
            image("/media/Film/extrafanart/fanart1.png"),
        ];
        for (convention, index, expected) in [
            (ImageSavingConvention::Legacy, 0, "backdrop.png"),
            (ImageSavingConvention::Legacy, 1, "backdrop3.png"),
            (ImageSavingConvention::Compatible, 0, "fanart.png"),
            (
                ImageSavingConvention::Compatible,
                1,
                "extrafanart/fanart2.png",
            ),
        ] {
            let policy = DestinationPolicy {
                item: &item,
                series: None,
                convention,
                extra_thumbs: false,
                images: &images,
            };
            assert_eq!(
                policy.destinations(ImageType::Backdrop, ".png", index),
                vec![PathBuf::from("/media/Film").join(expected)]
            );
        }
        let policy = DestinationPolicy {
            item: &item,
            series: None,
            convention: ImageSavingConvention::Compatible,
            extra_thumbs: true,
            images: &images,
        };
        assert_eq!(
            policy.destinations(ImageType::Backdrop, ".png", 3),
            vec![
                PathBuf::from("/media/Film/extrafanart/fanart2.png"),
                PathBuf::from("/media/Film/extrathumbs/thumb3.png")
            ]
        );
    }
    /// gl-1828: a file in a linked folder is not the server's to write over,
    /// nor is a link there that dangles, whether or not the item lists it: a
    /// backdrop takes the next free name,
    /// and the copy in `extrathumbs`, whose name is fixed, is not written.
    #[cfg(unix)]
    #[test]
    fn no_file_in_a_linked_folder_is_written_over() {
        let tmp = tempfile::tempdir().unwrap();
        let film = tmp.path().join("Film");
        std::fs::create_dir(&film).unwrap();
        for (folder, file) in [
            ("extrafanart", "fanart1.png"),
            ("extrathumbs", "thumb1.png"),
        ] {
            let elsewhere = tmp.path().join(folder);
            std::fs::create_dir(&elsewhere).unwrap();
            std::fs::write(elsewhere.join(file), b"x").unwrap();
            std::os::unix::fs::symlink(&elsewhere, film.join(folder)).unwrap();
        }
        std::os::unix::fs::symlink(
            tmp.path().join("gone.png"),
            tmp.path().join("extrafanart/fanart2.png"),
        )
        .unwrap();
        let item = row("Movie", &film.join("Film.mkv").to_string_lossy(), false);
        let policy = DestinationPolicy {
            item: &item,
            series: None,
            convention: ImageSavingConvention::Compatible,
            extra_thumbs: true,
            images: &[],
        };
        assert_eq!(
            policy.destinations(ImageType::Backdrop, ".png", 1),
            [film.join("extrafanart/fanart3.png")]
        );
        assert_eq!(
            policy.destinations(ImageType::Backdrop, ".png", 2),
            [
                film.join("extrafanart/fanart3.png"),
                film.join("extrathumbs/thumb2.png")
            ]
        );
    }
    #[test]
    fn eligibility_excludes_tracks_photos_extras_remote_items_and_episode_backdrops() {
        for kind in ["Audio", "Photo"] {
            assert!(!eligible(
                &row(kind, "/media/item", false),
                None,
                ImageType::Primary
            ));
        }
        let mut item = row("Movie", "/media/Film.mkv", false);
        assert!(eligible(&item, None, ImageType::Primary));
        item.extra_type = Some(1);
        assert!(!eligible(&item, None, ImageType::Primary));
        item.extra_type = None;
        item.channel_id = Some(uuid::Uuid::new_v4().to_string());
        assert!(!eligible(&item, None, ImageType::Primary));
        item.channel_id = Some(uuid::Uuid::nil().to_string());
        assert!(eligible(&item, None, ImageType::Primary));
        item.path = Some("https://remote/Film.mkv".into());
        assert!(!eligible(&item, None, ImageType::Primary));
        assert!(!eligible(
            &row("Episode", "/tv/episode.mkv", false),
            None,
            ImageType::Backdrop
        ));
        let mut season = row("Season", "", true);
        season.path = None;
        assert!(eligible(
            &season,
            Some(&row("Series", "/tv/Show", true)),
            ImageType::Primary
        ));
        assert!(!eligible(&season, None, ImageType::Primary));
    }
}
