//! Texts that are too long for the database's indexes.
//!
//! PostgreSQL refuses a whole row for one such text ([`Backend::indexed_text_limit`]);
//! SQLite takes any. A refresh leaves out the text and keeps the rest of the item, and a
//! client's edit is refused with the names of the fields: both ask here, before anything
//! of the item is written.
//!
//! [`Backend::indexed_text_limit`]: ferrofin_db::sql::Backend::indexed_text_limit

use ferrofin_db::entities::base_items::{BaseItemEntity, MediaStreamInfoEntity, PeopleEntity};
use ferrofin_model::data::BaseItemKind;
use ferrofin_util::sort_name::create_sort_name;
use ferrofin_util::string_extensions::get_clean_value;

use crate::metadata_merge::settle_sort_name;

/// The names an item takes from its file in place of ones that are too long.
#[derive(Debug, Default, Clone, Copy)]
pub struct FileNames<'a> {
    /// The title its file or folder gives it.
    pub title: Option<&'a str>,
    /// The folder of a track's album.
    pub album: Option<&'a str>,
}

/// Whether the key of a series, made of its id or name, takes no more than its share of an
/// entry. One of its seasons holds it twice, and their type and sort name have the other half.
#[must_use]
pub fn series_key_fits(limit: usize, key: &str) -> bool {
    2 * key.len() <= limit / 2
}

/// Takes the ids out that are too long for an index; whether there were any.
pub fn leave_out_ids(limit: usize, ids: &mut Vec<(String, String)>) -> bool {
    let all = ids.len();
    ids.retain(|(provider, id)| provider.len() + id.len() <= limit);
    ids.len() < all
}

/// The same for the languages of a file's streams, which stay without one.
pub fn leave_out_languages(limit: usize, streams: &mut [MediaStreamInfoEntity]) -> bool {
    let mut any = false;
    for stream in streams {
        if stream.language.as_ref().is_some_and(|it| it.len() > limit) {
            stream.language = None;
            any = true;
        }
    }
    any
}

/// Takes the texts out of an item that are too long for an index (`limit`), and names
/// the field of each. Its title and its album become the ones of `file`.
pub fn leave_out(
    limit: usize,
    item: &mut BaseItemEntity,
    people: Option<&mut Vec<PeopleEntity>>,
    file: FileNames<'_>,
) -> Vec<&'static str> {
    // A name stands beside its sort name in one entry, and in its clean form in another.
    let fits = |name: &str, sort_name: &str| {
        name.len() + sort_name.len() <= limit && get_clean_value(name).len() <= limit
    };
    // A genre, a studio or an artist gets an item of its own, and an album's item takes
    // its tracks' album as its name.
    let names_an_item = |name: &str| fits(name, &create_sort_name(name));
    let mut left_out = Vec::new();

    let is_series = BaseItemKind::from_stored_type_name(&item.type_) == Some(BaseItemKind::Series);
    let series_key = if is_series || item.series_id.is_some() {
        limit / 2 // see `series_key_fits`
    } else {
        0
    };
    // The longer of the two goes first; the other only if that was not enough.
    for _ in 0..2 {
        let sort_name = item.sort_name.as_deref().unwrap_or_default();
        let name = item.name.as_deref().unwrap_or_default();
        if fits(name, sort_name) && item.type_.len() + series_key + sort_name.len() <= limit {
            break;
        }
        let forced = item.forced_sort_name.as_ref();
        if forced.is_some_and(|it| !it.is_empty()) && sort_name.len() > name.len() {
            item.forced_sort_name = None;
            left_out.push("ForcedSortName");
        } else {
            item.name = file.title.map(str::to_owned);
            left_out.push("Name");
        }
        item.sort_name = None;
        settle_sort_name(item);
    }
    if item
        .series_name
        .as_ref()
        .is_some_and(|name| name.len() > limit)
    {
        item.series_name = None;
        left_out.push("SeriesName");
    }
    if item
        .album
        .as_deref()
        .is_some_and(|album| !names_an_item(album))
    {
        item.album = file.album.map(str::to_owned);
        left_out.push("Album");
    }

    let keep = |list: &mut Option<String>, fits: &dyn Fn(&str) -> bool| {
        let Some(names) = list.as_ref().filter(|names| !names.split('|').all(fits)) else {
            return false;
        };
        let kept: Vec<_> = names.split('|').filter(|name| fits(name)).collect();
        // Not an empty text: some of these come back as none, and the item would look changed.
        *list = Some(kept.join("|")).filter(|names| !names.is_empty());
        true
    };
    for (field, list) in [
        ("Artists", &mut item.artists),
        ("AlbumArtists", &mut item.album_artists),
        ("Genres", &mut item.genres),
        ("Studios", &mut item.studios),
    ] {
        if keep(list, &names_an_item) {
            left_out.push(field);
        }
    }
    if keep(&mut item.tags, &|tag| fits(tag, "")) {
        left_out.push("Tags");
    }

    if let Some(people) = people {
        let all = people.len();
        // A person's sort name is the name.
        people.retain(|person| fits(&person.name, &person.name));
        let mut changed = people.len() < all;
        for person in people {
            if person.role.as_ref().is_some_and(|role| role.len() > limit) {
                person.role = None;
                changed = true;
            }
        }
        if changed {
            left_out.push("People");
        }
    }
    left_out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 100;

    /// An item with these names, its sort name settled as a scan settles it.
    fn item(name: &str, forced_sort_name: Option<&str>) -> BaseItemEntity {
        let mut item = BaseItemEntity {
            type_: "Film".to_owned(),
            name: Some(name.to_owned()),
            forced_sort_name: forced_sort_name.map(str::to_owned),
            ..BaseItemEntity::default()
        };
        settle_sort_name(&mut item);
        item
    }

    /// The entry decides, so a long title fits beside a short sort name; of a title and a
    /// sort name that do not, the longer goes.
    #[rstest::rstest]
    #[case::both_fit("a".repeat(50), None, &[], "a".repeat(50))]
    #[case::one_byte_more("a".repeat(51), None, &["Name"], "file".to_owned())]
    #[case::a_short_sort_name("a".repeat(90), Some("b".repeat(10)), &[], "a".repeat(90))]
    #[case::a_long_sort_name("a".repeat(20), Some("b".repeat(90)), &["ForcedSortName"], "a".repeat(20))]
    #[case::both_long("a".repeat(60), Some("b".repeat(90)), &["ForcedSortName", "Name"], "file".to_owned())]
    #[case::digits_are_padded("1 ".repeat(20), None, &["Name"], "file".to_owned())]
    #[case::an_empty_sort_name("1 ".repeat(20), Some(String::new()), &["Name"], "file".to_owned())]
    #[case::padded_past_the_name("a".repeat(30), Some("1 ".repeat(10)), &["ForcedSortName"], "a".repeat(30))]
    fn a_title_and_its_sort_name_share_an_entry(
        #[case] name: String,
        #[case] forced: Option<String>,
        #[case] left_out: &[&str],
        #[case] kept: String,
    ) {
        let mut item = item(&name, forced.as_deref());
        let file = FileNames {
            title: Some("file"),
            album: None,
        };
        assert_eq!(leave_out(LIMIT, &mut item, None, file), left_out);
        assert_eq!(item.name, Some(kept));
        let mut settled = item.clone();
        settle_sort_name(&mut settled);
        assert_eq!(item.sort_name, settled.sort_name);
    }

    /// Each list loses the one value, a credit too long goes whole and one with a long
    /// role keeps its name; a tag gets no item of its own, so it may be twice as long.
    #[test]
    fn each_field_loses_the_long_text_alone() {
        let long = "x".repeat(LIMIT + 1);
        let half = "y".repeat(LIMIT / 2 + 1);
        let list = |value: &str| Some(format!("Drama|{value}|Crime"));
        let mut item = BaseItemEntity {
            series_name: Some(long.clone()),
            album: Some(half.clone()),
            artists: list(&half),
            album_artists: list(&half),
            genres: list(&half),
            studios: list(&half),
            tags: Some(format!("{half}|{long}")),
            overview: Some(long.clone()),
            ..item("Film", None)
        };
        let person = |name: &str, role: &str| PeopleEntity {
            name: name.to_owned(),
            role: Some(role.to_owned()),
            ..PeopleEntity::default()
        };
        let mut only = BaseItemEntity {
            tags: Some(long.clone()),
            ..self::item("Film", None)
        };
        let left_out = leave_out(LIMIT, &mut only, None, FileNames::default());
        assert_eq!((left_out, only.tags), (vec!["Tags"], None));
        let mut people = vec![
            person("Ann", &long),
            person(&half, "Self"),
            person("Bob", ""),
        ];
        let file = FileNames {
            title: Some("file"),
            album: Some("folder"),
        };
        let left_out = leave_out(LIMIT, &mut item, Some(&mut people), file);
        assert_eq!(
            left_out.join(" "),
            "SeriesName Album Artists AlbumArtists Genres Studios Tags People"
        );
        assert_eq!(item.name.as_deref(), Some("Film"));
        assert_eq!(item.series_name, None);
        assert_eq!(item.album.as_deref(), Some("folder"));
        for names in [
            &item.artists,
            &item.album_artists,
            &item.genres,
            &item.studios,
        ] {
            assert_eq!(names.as_deref(), Some("Drama|Crime"));
        }
        assert_eq!(item.tags, Some(half));
        assert_eq!(item.overview, Some(long), "no index holds it");
        let people: Vec<_> = people
            .iter()
            .map(|p| (p.name.as_str(), p.role.as_deref()))
            .collect();
        assert_eq!(people, [("Ann", None), ("Bob", Some(""))]);
        assert!(leave_out(LIMIT, &mut item, None, file).is_empty(), "once");
    }

    /// A series' key may fill half of an entry, so its sort name has the other half.
    #[test]
    fn a_series_and_its_seasons_leave_room_for_its_key() {
        assert!(series_key_fits(LIMIT, &"1".repeat(LIMIT / 4)));
        assert!(!series_key_fits(LIMIT, &"1".repeat(LIMIT / 4 + 1)));
        let series = BaseItemEntity {
            type_: "MediaBrowser.Controller.Entities.TV.Series".to_owned(),
            ..item("Show", None)
        };
        let season = BaseItemEntity {
            series_id: Some("I1".to_owned()),
            ..item("Season 1", None)
        };
        let left_out = |mut row: BaseItemEntity, sort_name: usize| {
            row.forced_sort_name = Some("s".repeat(sort_name));
            settle_sort_name(&mut row);
            leave_out(LIMIT, &mut row, None, FileNames::default())
        };
        for (row, fits) in [(series, LIMIT / 2 - 42), (season, LIMIT / 2 - 4)] {
            assert_eq!(left_out(row.clone(), fits), [""; 0]);
            assert_eq!(left_out(row, fits + 1), ["ForcedSortName"]);
        }
    }

    #[test]
    fn a_long_id_goes_and_the_others_stay() {
        let id = |length: usize| ("Tvdb".to_owned(), "1".repeat(length));
        let mut ids = vec![id(LIMIT - 4), id(LIMIT - 3)];
        assert!(leave_out_ids(LIMIT, &mut ids));
        assert_eq!(ids, [id(LIMIT - 4)]);
        assert!(!leave_out_ids(LIMIT, &mut ids), "once");
    }

    #[test]
    fn a_stream_loses_its_long_language() {
        let stream = |language: &str| MediaStreamInfoEntity {
            language: Some(language.to_owned()),
            ..MediaStreamInfoEntity::default()
        };
        let mut streams = [stream("eng"), stream(&"x".repeat(LIMIT + 1))];
        assert!(leave_out_languages(LIMIT, &mut streams));
        assert_eq!(streams[0].language.as_deref(), Some("eng"));
        assert_eq!(streams[1].language, None);
        assert!(!leave_out_languages(LIMIT, &mut streams), "once");
    }
}
