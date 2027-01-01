//! The guide's titles and genres as its filters compare them.
//!
//! SQLite cleans `"Title"` and `"Genres"` while it reads them, with a Rust
//! function (`ferrofin_clean_value`). PostgreSQL has no such function, so its
//! `"FerrofinLiveTvPrograms"` stores the result in two more columns, and the
//! statement layer reads those instead. Whatever writes a title or genres there
//! writes them too, or the filters miss the airing.

use ferrofin_util::string_extensions::get_clean_value;

/// The two columns, which SQLite's table does not have.
pub const COLUMNS: [&str; 2] = ["CleanTitle", "CleanGenres"];

/// The values of [`COLUMNS`], in their order, for a row with this `"Title"` and
/// `"Genres"`: the values that are bound for the row, not what was read back.
///
/// `"Genres"` is NULL or a JSON list of strings: the guide refresh, its only
/// writer, has never stored another text. For any other the clean genres are NULL,
/// and no genre filter finds the airing.
#[must_use]
pub fn clean_program(title: &str, genres: Option<&str>) -> (String, Option<String>) {
    let genres = genres
        .and_then(|genres| serde_json::from_str::<Vec<String>>(genres).ok())
        .map(|genres| {
            let clean = genres.iter().map(|genre| get_clean_value(genre));
            serde_json::Value::from_iter(clean).to_string()
        });
    (get_clean_value(title), genres)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::clean_program;

    #[rstest]
    #[case(
        "Pokémon: Évolutions!",
        Some(r#"["Sci-Fi","  Drama "]"#),
        "pokemon evolutions",
        Some(r#"["sci fi","drama"]"#)
    )]
    // A NUL is cleaned to a space.
    #[case("a\0b", Some(r#"["a\u0000b"]"#), "a b", Some(r#"["a b"]"#))]
    #[case("", Some("[]"), "", Some("[]"))]
    #[case("News", None, "news", None)]
    #[case("News", Some("News"), "news", None)]
    #[case("News", Some(r#"["News",null]"#), "news", None)]
    fn a_row_is_cleaned(
        #[case] title: &str,
        #[case] genres: Option<&str>,
        #[case] clean_title: &str,
        #[case] clean_genres: Option<&str>,
    ) {
        let (title, genres) = clean_program(title, genres);
        assert_eq!(
            (title.as_str(), genres.as_deref()),
            (clean_title, clean_genres)
        );
    }
}
