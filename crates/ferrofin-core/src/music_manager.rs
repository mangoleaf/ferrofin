//! [`FerrofinMusicManager`] — the concrete [`MusicManager`].
//!
//! Port of `Emby.Server.Implementations.Library.MusicManager`. The C# manager
//! builds an "instant mix" — a shuffled playlist of songs related to a seed (a
//! song, album, artist, playlist, folder, or genre set). It leans on the
//! `MusicArtist`/`MusicAlbum`/`Audio` object tree; at this seam the seed is a
//! [`Uuid`], the songs are [`BaseItemEntity`] audio rows served by the injected
//! [`ItemRepository`], and the kind is recovered from the stored CLR type name
//! ([`kind_from_type_name`]) so `GetInstantMixFromItem`'s `is` chain ports
//! one-for-one.
//!
//! There is no genre-weighted similarity ranking to port: C#
//! `GetInstantMixFromGenreIds` is a plain `IncludeItemTypes = [Audio]`,
//! `GenreIds = …`, `Limit = 200`, `OrderBy = [(Random, Ascending)]` query, which
//! is what this builds. The cap mirrors that 200-item limit.

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::SortOrder;
use ferrofin_model::live_tv::ItemSortBy;
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{MusicManager, UserManager};
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use ferrofin_traits::persistence::ItemRepository;

use crate::item_type_lookup::kind_from_type_name;

/// The maximum number of songs an instant mix returns (C#
/// `InstantMixLimit` / the 200-item cap in `GetInstantMixFromGenres`).
const INSTANT_MIX_LIMIT: i32 = 200;

/// The concrete music manager.
#[derive(Clone)]
pub struct FerrofinMusicManager {
    items: Arc<dyn ItemRepository>,
    users: Option<Arc<dyn UserManager>>,
    by_name: Option<crate::by_name_store::ByNameStore>,
    visibility: Option<Arc<crate::item_visibility::ItemVisibility>>,
}

impl std::fmt::Debug for FerrofinMusicManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinMusicManager")
            .finish_non_exhaustive()
    }
}

/// The display genres of a row (its `Genres` column, pipe-split).
pub(crate) fn row_genres(row: &BaseItemEntity) -> Vec<String> {
    row.genres.as_deref().map_or_default(|g| {
        g.split('|')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// C# `Jellyfin.Extensions.DistinctNames` — distinct, case-insensitive, first
/// spelling wins, input order preserved. Diacritics are removed only from the key.
pub(crate) fn distinct_names(names: Vec<String>) -> Vec<String> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    names
        .into_iter()
        .filter(|n| {
            let key = ferrofin_util::string_extensions::remove_diacritics(n);
            seen.insert(ferrofin_util::string_extensions::ordinal_ignore_case_key(
                &key,
            ))
        })
        .collect()
}

impl FerrofinMusicManager {
    /// Creates a music manager over the injected item repository.
    #[must_use]
    pub fn new(items: Arc<dyn ItemRepository>) -> Self {
        Self {
            items,
            users: None,
            by_name: None,
            visibility: None,
        }
    }

    /// Attaches the user seam so a mix is scoped to the caller's libraries —
    /// C# builds every instant-mix query as `new InternalItemsQuery(user)`.
    /// Without it (unit-test composition) the mix is unscoped.
    #[must_use]
    pub fn with_users(mut self, users: Arc<dyn UserManager>) -> Self {
        self.users = Some(users);
        self
    }

    /// Attaches the `CreateItemByName<T>` provisioner the C# reaches through
    /// `_libraryManager.GetMusicGenre(name)`.
    ///
    /// This is load-bearing, not a convenience: `GetInstantMixFromGenres`
    /// resolves every seed name with `GetMusicGenre(i).Id`, which **creates**
    /// the row when none exists (`LibraryManager.cs:1289`), so the C# id list is
    /// never short. Without the store a name that has no `MusicGenre` row drops
    /// out, and an empty `genre_ids` list means *no genre predicate at all* —
    /// the mix then answers with the whole audio library where Jellyfin answers
    /// with the zero songs that genre actually has.
    #[must_use]
    pub fn with_by_name_store(mut self, store: crate::by_name_store::ByNameStore) -> Self {
        self.by_name = Some(store);
        self
    }

    /// Attaches the `IsVisible(user)` evaluator a folder seed's walk tests each
    /// folder it finds with (`Folder.AddChildrenFromCollection`). Without it
    /// (unit-test composition) the walk keeps every folder.
    #[must_use]
    pub fn with_visibility(
        mut self,
        visibility: Arc<crate::item_visibility::ItemVisibility>,
    ) -> Self {
        self.visibility = Some(visibility);
        self
    }

    /// Resolves the query's `user` row, when both a user seam and an id exist.
    async fn user_row(&self, user_id: Option<Uuid>) -> Result<Option<UserEntity>, ServiceError> {
        let (Some(users), Some(id)) = (self.users.as_ref(), user_id) else {
            return Ok(None);
        };
        users.get_user_by_id(id).await
    }

    /// Port of C# `GetInstantMixFromGenreIds`: audio items carrying any of
    /// `genre_ids`, shuffled and capped. An empty id list means no genre
    /// predicate — the same "whole audio library" answer the C# gives when no
    /// genre resolves.
    async fn mix_from_genre_ids(
        &self,
        genre_ids: &[Uuid],
        user: Option<Arc<UserEntity>>,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Audio],
            genre_ids: genre_ids.to_vec(),
            user,
            recursive: true,
            limit: Some(INSTANT_MIX_LIMIT),
            order_by: vec![(ItemSortBy::Random, SortOrder::Ascending)],
            ..Default::default()
        };
        self.items.get_item_list(&query).await
    }

    /// The `MusicGenre` item ids for `genres` — C#
    /// `genres.DistinctNames().Select(i => _libraryManager.GetMusicGenre(i).Id)`.
    ///
    /// `GetMusicGenre` is `CreateItemByName<MusicGenre>`, **not** a lookup: it
    /// materializes the row when none exists, so upstream every distinct name
    /// contributes an id and the mix filters on a genre that may simply have no
    /// songs. That distinction decides the answer, because
    /// [`Self::mix_from_genre_ids`] with an EMPTY list emits no genre predicate
    /// at all: a name that fails to resolve does not narrow the mix, it widens
    /// it to the entire audio library.
    ///
    /// So the resolution is two-step, and the order is a deliberate perf
    /// choice, not a semantic one: one batched read resolves every name that
    /// already has a row (the steady state — zero writes), and only the
    /// leftovers go through [`ByNameStore::ensure`](crate::by_name_store::ByNameStore::ensure).
    /// A name still unresolved after that (no store wired, or a create that
    /// failed) drops out — the C# `catch { return Guid.Empty; }` arm.
    async fn music_genre_ids(&self, genres: &[String]) -> Result<Vec<Uuid>, ServiceError> {
        let names = distinct_names(genres.to_vec());
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self
            .items
            .get_item_list(&InternalItemsQuery {
                names: names.clone(),
                include_item_types: vec![BaseItemKind::MusicGenre],
                ..InternalItemsQuery::default()
            })
            .await?;
        let mut ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|r| Uuid::parse_str(&r.id).ok())
            .collect();
        let matched: std::collections::HashSet<String> =
            rows.iter().filter_map(|r| r.clean_name.clone()).collect();
        let Some(store) = &self.by_name else {
            return Ok(ids);
        };
        for name in &names {
            if matched.contains(&crate::text_util::get_clean_value(name)) {
                continue;
            }
            match store.ensure(BaseItemKind::MusicGenre, name).await {
                Ok(Some(id)) => ids.push(id),
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    genre = %name,
                    error = %error,
                    "instant mix left out a music genre it could not create"
                ),
            }
        }
        Ok(ids)
    }

    /// A mix seeded by a row's own display genres — the shared body of C#
    /// `GetInstantMixFromAlbum`/`GetInstantMixFromArtist`/`GetInstantMixFromPlaylist`.
    async fn mix_from_row_genres(
        &self,
        seed: &BaseItemEntity,
        user: Option<Arc<UserEntity>>,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let genre_ids = self.music_genre_ids(&row_genres(seed)).await?;
        self.mix_from_genre_ids(&genre_ids, user).await
    }

    /// Port of C# `GetInstantMixFromFolder`: the distinct genres of the
    /// folder's recursive `Audio` children, unioned with the folder's own.
    /// `GetRecursiveChildren` adds each folder's linked children at every
    /// level (`Folder.AddChildren`), so the walk is `descendant_of_id`'s
    /// physical and linked descendants, not the `AncestorIds` closure alone.
    /// For a user it walks only the folders the user can see
    /// (`AddChildrenFromCollection`'s `IsVisible(user)`): the linked folders
    /// and link owners, then the physical folders above each song.
    async fn mix_from_folder(
        &self,
        seed: &BaseItemEntity,
        seed_id: Uuid,
        user: Option<Arc<UserEntity>>,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let descendant_roots = match (&user, &self.visibility) {
            (Some(user), Some(visibility)) => {
                Some(visibility.descendant_roots(seed_id, user).await?)
            }
            _ => None,
        };
        let query = InternalItemsQuery {
            descendant_of_id: Some(seed_id),
            descendant_roots,
            include_item_types: vec![BaseItemKind::Audio],
            recursive: true,
            user: user.clone(),
            ..InternalItemsQuery::default()
        };
        let mut children = self.items.get_item_list(&query).await?;
        if let (Some(user), Some(visibility), Some(roots)) =
            (&user, &self.visibility, &query.descendant_roots)
        {
            children = visibility.walked(children, roots, user).await?;
        }
        let mut genres: Vec<String> = children.iter().flat_map(row_genres).collect();
        genres.extend(row_genres(seed));
        let genre_ids = self.music_genre_ids(&genres).await?;
        self.mix_from_genre_ids(&genre_ids, user).await
    }
}

#[async_trait]
impl MusicManager for FerrofinMusicManager {
    async fn get_instant_mix_from_item(
        &self,
        item_id: Uuid,
        user_id: Option<Uuid>,
        _dto_options: &DtoOptions,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        // Port of `GetInstantMixFromItem`'s `is` chain, in the same order.
        // The seed's KIND decides how the mix is seeded — reading its `Genres`
        // column unconditionally is what made a MusicGenre seed (whose own
        // column is empty) return the entire audio library.
        let Some(seed) = self.items.retrieve_item(item_id).await? else {
            return Ok(Vec::new());
        };
        let user = self.user_row(user_id).await?.map(Arc::new);
        match kind_from_type_name(&seed.type_) {
            // A genre item stands for itself: filter on its own id.
            Some(BaseItemKind::MusicGenre) => self.mix_from_genre_ids(&[item_id], user).await,
            Some(BaseItemKind::Playlist | BaseItemKind::MusicAlbum | BaseItemKind::MusicArtist) => {
                self.mix_from_row_genres(&seed, user).await
            }
            // `item is Audio song` — and `AudioBook : Audio.Audio`
            // (v10.11.8 MediaBrowser.Controller/Entities/AudioBook.cs:12), so
            // the C# `is` test matches an audiobook too; a kind match on
            // `Audio` alone would drop it past the chain into the empty arm.
            Some(BaseItemKind::Audio | BaseItemKind::AudioBook) => {
                // `GetInstantMixFromSong` PREPENDS the seed and de-duplicates
                // it out of the tail — it does not drop it.
                let mut mix = self.mix_from_row_genres(&seed, user).await?;
                let seed_key = guid_to_db(item_id);
                mix.retain(|row| row.id != seed_key);
                mix.insert(0, seed);
                Ok(mix)
            }
            _ if seed.is_folder => self.mix_from_folder(&seed, item_id, user).await,
            // C# falls off the end of the chain with an empty list — never
            // with "every song in the library".
            _ => Ok(Vec::new()),
        }
    }

    async fn get_instant_mix_from_genres(
        &self,
        genres: &[String],
        user_id: Option<Uuid>,
        _dto_options: &DtoOptions,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let user = self.user_row(user_id).await?.map(Arc::new);
        let genre_ids = self.music_genre_ids(genres).await?;
        self.mix_from_genre_ids(&genre_ids, user).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_repository::FerrofinItemRepository;
    use crate::item_type_lookup::ItemTypeLookup;
    use crate::test_support::{
        seed_folder_item, seed_item, seed_item_genre, seed_named_item, test_db,
    };
    use ferrofin_db::Database;
    use ferrofin_db::sql;

    #[rstest::rstest]
    #[case("ς", "σ", true)]
    #[case("é", "E", true)]
    #[case("𐐨", "𐐀", true)]
    // The `Diacritics` table maps the dotless `ı` to `i` before the compare
    // (gl-1908), so upstream's `DistinctNames` merges it with `I`.
    #[case("ı", "I", true)]
    #[case("ſ", "s", false)]
    fn unicode_distinct_names(#[case] first: &str, #[case] second: &str, #[case] equal: bool) {
        let expected = if equal {
            vec![first]
        } else {
            vec![first, second]
        };
        assert_eq!(
            super::distinct_names(vec![first.to_owned(), second.to_owned()]),
            expected
        );
    }

    fn manager(db: &Database) -> FerrofinMusicManager {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ItemTypeLookup::new());
        FerrofinMusicManager::new(Arc::new(FerrofinItemRepository::new(db.clone(), lookup)))
    }

    /// The composed manager the server actually runs: the same repository plus
    /// the `CreateItemByName` provisioner the C# reaches through
    /// `_libraryManager.GetMusicGenre(name)`. Every test that asks how an
    /// UNRESOLVED genre name behaves must use this one — without the store the
    /// name simply drops, which is the bug, not the behaviour.
    fn provisioned_manager(db: &Database, dir: &std::path::Path) -> FerrofinMusicManager {
        let persistence: Arc<dyn ferrofin_traits::persistence::ItemPersistenceService> = Arc::new(
            crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone()),
        );
        manager(db).with_by_name_store(crate::by_name_store::ByNameStore::new(
            persistence,
            dir.join("Genre"),
            dir.join("MusicGenre"),
            dir.join("Studio"),
            dir.join("artists"),
        ))
    }

    /// Writes the row's display `Genres` column — the seed the C# reads through
    /// `item.Genres` before resolving it to genre ids.
    async fn set_genres(db: &Database, id: Uuid, genres: &str) {
        sql::query(r#"UPDATE "BaseItems" SET "Genres" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(genres)
            .execute(db.writer())
            .await
            .expect("set genres");
    }

    /// Seeds an audio row and attaches a genre both on the row and through
    /// `ItemValues` — the latter is what materializes the browsable
    /// `MusicGenre` row the mix query's `GenreIds` filter resolves against.
    async fn seed_song(db: &Database, id: Uuid, name: &str, genre: &str) {
        seed_named_item(db, id, BaseItemKind::Audio, name).await;
        set_genres(db, id, genre).await;
        seed_item_genre(db, id, genre).await;
    }

    #[tokio::test]
    async fn instant_mix_from_genres_returns_matching_songs() {
        let db = test_db().await;
        // Ids avoid 1 (the query translator's placeholder row id).
        seed_song(&db, Uuid::from_u128(0x101), "Song A", "Jazz").await;
        seed_song(&db, Uuid::from_u128(0x102), "Song B", "Jazz").await;
        // A non-audio item is excluded.
        seed_item(&db, Uuid::from_u128(0x103), BaseItemKind::Movie).await;
        let mgr = manager(&db);

        let mix = mgr
            .get_instant_mix_from_genres(&["Jazz".to_owned()], None, &DtoOptions::default())
            .await
            .expect("mix");
        assert_eq!(mix.len(), 2);
        assert!(mix.iter().all(|r| r.type_.contains("Audio")));
    }

    /// C# `GetInstantMixFromSong`: `[item, .. mix.Where(i => i.Id != item.Id)]`
    /// — the seed LEADS its own mix and appears exactly once.
    #[tokio::test]
    async fn instant_mix_from_song_prepends_the_seed() {
        let db = test_db().await;
        let seed = Uuid::from_u128(0x101);
        seed_song(&db, seed, "Seed", "Rock").await;
        seed_song(&db, Uuid::from_u128(0x102), "Other", "Rock").await;
        let mgr = manager(&db);

        let mix = mgr
            .get_instant_mix_from_item(seed, None, &DtoOptions::default())
            .await
            .expect("mix");
        // C# `GetInstantMixFromSong` returns `[item, ..rest.Where(id != item)]`.
        assert_eq!(mix.first().map(|r| r.id.clone()), Some(guid_to_db(seed)));
        assert_eq!(
            mix.iter().filter(|r| r.id == guid_to_db(seed)).count(),
            1,
            "the seed appears exactly once"
        );
        assert_eq!(mix.len(), 2);
    }

    #[tokio::test]
    async fn instant_mix_from_music_genre_filters_to_that_genre() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x101), "Rock A", "Rock").await;
        seed_song(&db, Uuid::from_u128(0x102), "Rock B", "Rock").await;
        seed_song(&db, Uuid::from_u128(0x103), "Jazz A", "Jazz").await;
        let mgr = manager(&db);
        // The browsable MusicGenre row the scanner materialized for "Rock".
        let rock = mgr
            .items
            .get_item_list(&InternalItemsQuery {
                names: vec!["Rock".to_owned()],
                include_item_types: vec![BaseItemKind::MusicGenre],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("genre row");
        let rock_id =
            Uuid::parse_str(&rock.first().expect("a Rock MusicGenre row").id).expect("id");

        let mix = mgr
            .get_instant_mix_from_item(rock_id, None, &DtoOptions::default())
            .await
            .expect("mix");
        // The regression this guards: a MusicGenre row's own `Genres` column is
        // empty, so seeding from it returned the WHOLE audio library.
        let mut names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["Rock A", "Rock B"]);
    }

    /// The regression the reviewer caught: a seed genre NAME with no
    /// materialized `MusicGenre` row must narrow the mix to that genre's songs
    /// (none), never widen it to the whole library.
    ///
    /// C# cannot reach the widened state, because
    /// `GetInstantMixFromGenres` resolves each name with
    /// `_libraryManager.GetMusicGenre(i).Id` — `CreateItemByName`
    /// (`LibraryManager.cs:1247, 1289`), which always yields a real id. Dropping
    /// the name instead leaves `GenreIds` empty, and an empty `GenreIds` emits
    /// NO predicate (`translate_query.rs:1035`). Measured live before the fix:
    /// `/MusicGenres/Comedy/InstantMix` H=9 (the entire audio library) J=0.
    #[tokio::test]
    async fn a_seed_genre_with_no_row_yields_no_songs_not_every_song() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x101), "Rock A", "Rock").await;
        seed_song(&db, Uuid::from_u128(0x102), "Jazz A", "Jazz").await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = provisioned_manager(&db, dir.path());

        let mix = mgr
            .get_instant_mix_from_genres(&["Comedy".to_owned()], None, &DtoOptions::default())
            .await
            .expect("mix");
        assert!(
            mix.is_empty(),
            "an unmatched genre must filter to nothing, got {:?}",
            mix.iter()
                .filter_map(|r| r.name.as_deref())
                .collect::<Vec<_>>()
        );

        // ...and the resolution MATERIALIZED the row, exactly as the GET route
        // does upstream, so a second call resolves it by lookup.
        let created = mgr
            .items
            .get_item_list(&InternalItemsQuery {
                names: vec!["Comedy".to_owned()],
                include_item_types: vec![BaseItemKind::MusicGenre],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("genre rows");
        assert_eq!(created.len(), 1, "GetMusicGenre creates the row");
    }

    /// A resolvable name still resolves through the batched read, and the
    /// unresolved leftovers do not disturb it: a mix over both a real and an
    /// absent genre returns exactly the real genre's songs.
    #[tokio::test]
    async fn a_mixed_seed_resolves_the_real_genre_and_creates_the_absent_one() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x101), "Rock A", "Rock").await;
        seed_song(&db, Uuid::from_u128(0x102), "Jazz A", "Jazz").await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = provisioned_manager(&db, dir.path());

        let mix = mgr
            .get_instant_mix_from_genres(
                &["Rock".to_owned(), "Comedy".to_owned()],
                None,
                &DtoOptions::default(),
            )
            .await
            .expect("mix");
        let names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
        assert_eq!(names, vec!["Rock A"]);
        // The absent name still contributed an id (a genre with no songs), and
        // the row it created is the one a later lookup finds.
        let created = mgr
            .items
            .get_item_list(&InternalItemsQuery {
                names: vec!["Comedy".to_owned()],
                include_item_types: vec![BaseItemKind::MusicGenre],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("genre rows");
        assert_eq!(created.len(), 1);
    }

    /// A row-genre seed goes through the same resolution, so an album/artist
    /// whose `Genres` column names a genre with no row must not widen either.
    #[tokio::test]
    async fn a_row_genre_seed_with_no_genre_row_yields_no_songs() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x101), "Rock A", "Rock").await;
        let album = Uuid::from_u128(0x201);
        seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Album X").await;
        // The column names a genre no `ItemValues` row backs.
        set_genres(&db, album, "Comedy").await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = provisioned_manager(&db, dir.path());

        let mix = mgr
            .get_instant_mix_from_item(album, None, &DtoOptions::default())
            .await
            .expect("mix");
        assert!(mix.is_empty(), "got {}", mix.len());
    }

    /// `item is Audio song` matches an AUDIOBOOK too — `AudioBook : Audio.Audio`
    /// (v10.11.8 MediaBrowser.Controller/Entities/AudioBook.cs:12) — so it takes
    /// the song arm (its own row leads the mix) rather than falling off the end
    /// of the chain into the empty answer.
    #[tokio::test]
    async fn instant_mix_from_an_audiobook_takes_the_song_arm() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x401), "Chapter Two", "Spoken").await;
        let book = Uuid::from_u128(0x402);
        seed_named_item(&db, book, BaseItemKind::AudioBook, "Chapter One").await;
        set_genres(&db, book, "Spoken").await;
        seed_item_genre(&db, book, "Spoken").await;
        let mgr = manager(&db);

        let mix = mgr
            .get_instant_mix_from_item(book, None, &DtoOptions::default())
            .await
            .expect("mix");
        assert_eq!(
            mix.first().map(|r| r.id.clone()),
            Some(guid_to_db(book)),
            "the audiobook seed leads its own mix"
        );
        assert!(
            mix.iter().any(|r| r.name.as_deref() == Some("Chapter Two")),
            "…and the genre's other tracks follow"
        );
    }

    #[tokio::test]
    async fn instant_mix_from_an_unsupported_kind_is_empty() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x101), "Song A", "Jazz").await;
        let movie = Uuid::from_u128(0x103);
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let mgr = manager(&db);

        // C# falls off the end of the `is` chain with an empty list.
        let mix = mgr
            .get_instant_mix_from_item(movie, None, &DtoOptions::default())
            .await
            .expect("mix");
        assert!(mix.is_empty(), "a non-music, non-folder seed mixes nothing");
    }

    /// Stores `id`'s `AncestorIds`, the physical ancestry a folder walk reads.
    async fn set_ancestors(db: &Database, id: Uuid, ancestors: &[Uuid]) {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        crate::FerrofinItemPersistenceService::new(db.clone())
            .set_ancestors(id, ancestors)
            .await
            .expect("ancestors");
    }

    /// Links `child` into `parent` as a manual `LinkedChildren` member.
    async fn link(db: &Database, parent: Uuid, child: Uuid) {
        use ferrofin_traits::persistence::LinkedChildrenService as _;
        crate::FerrofinLinkedChildrenService::new(db.clone())
            .upsert_linked_child(parent, child, 0)
            .await
            .expect("link");
    }

    /// `GetInstantMixFromFolder`'s `GetRecursiveChildren` adds each folder's
    /// `GetLinkedChildren(user)` at every level (Folder.cs:1566-1569), so a box
    /// set's linked song and linked album's tracks, and the songs a Playlists
    /// folder's playlist links, feed the genre list.
    #[tokio::test]
    async fn a_folder_seed_walks_its_linked_children_at_every_level() {
        let db = test_db().await;
        let [linked_song, album, album_track, unrelated] =
            [0x101, 0x102, 0x103, 0x104].map(Uuid::from_u128);
        seed_song(&db, linked_song, "Rock A", "Rock").await;
        seed_folder_item(&db, album, BaseItemKind::MusicAlbum, "Album J", None).await;
        seed_song(&db, album_track, "Jazz A", "Jazz").await;
        set_ancestors(&db, album_track, &[album]).await;
        seed_song(&db, unrelated, "Pop A", "Pop").await;
        let set = Uuid::from_u128(0x201);
        seed_folder_item(&db, set, BaseItemKind::BoxSet, "Set", None).await;
        link(&db, set, linked_song).await;
        link(&db, set, album).await;
        let (playlists, playlist) = (Uuid::from_u128(0x301), Uuid::from_u128(0x302));
        seed_folder_item(
            &db,
            playlists,
            BaseItemKind::PlaylistsFolder,
            "Playlists",
            None,
        )
        .await;
        seed_folder_item(
            &db,
            playlist,
            BaseItemKind::Playlist,
            "List",
            Some(playlists),
        )
        .await;
        set_ancestors(&db, playlist, &[playlists]).await;
        link(&db, playlist, album_track).await;
        let mgr = manager(&db);

        for (seed, expected) in [(set, vec!["Jazz A", "Rock A"]), (playlists, vec!["Jazz A"])] {
            let mix = mgr
                .get_instant_mix_from_item(seed, None, &DtoOptions::default())
                .await
                .expect("mix");
            let mut names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
            names.sort_unstable();
            assert_eq!(names, expected);
        }
    }

    /// With a user, a box set's and a playlist's `GetLinkedChildren(user)`
    /// keeps only members from libraries the user can open
    /// (`FilterLinkedChildrenPerUser`), so a linked song from another library
    /// adds no genre.
    #[tokio::test]
    async fn a_folder_seeds_linked_members_from_other_libraries_add_no_genre() {
        let db = test_db().await;
        let [first, second] = [0x501, 0x502].map(Uuid::from_u128);
        seed_named_item(&db, first, BaseItemKind::CollectionFolder, "First").await;
        seed_named_item(&db, second, BaseItemKind::CollectionFolder, "Second").await;
        let [rock_in, jazz_in, jazz_out] = [0x101, 0x102, 0x103].map(Uuid::from_u128);
        for (id, name, genre, library) in [
            (rock_in, "Rock In", "Rock", first),
            (jazz_in, "Jazz In", "Jazz", first),
            (jazz_out, "Jazz Out", "Jazz", second),
        ] {
            crate::test_support::seed_top_parented_item(
                &db,
                id,
                BaseItemKind::Audio,
                name,
                library,
            )
            .await;
            set_genres(&db, id, genre).await;
            seed_item_genre(&db, id, genre).await;
        }
        let set = Uuid::from_u128(0x201);
        seed_folder_item(&db, set, BaseItemKind::BoxSet, "Set", None).await;
        link(&db, set, rock_in).await;
        link(&db, set, jazz_out).await;
        let user = crate::test_support::seed_user_with_defaults(&db, Uuid::from_u128(0x601)).await;
        crate::user_entity_ext::set_permission(
            &db,
            &user.id,
            ferrofin_db::enums::PermissionKind::EnableAllFolders,
            false,
        )
        .await
        .expect("permission");
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            ferrofin_db::enums::PreferenceKind::EnabledFolders,
            &[first.to_string()],
        )
        .await
        .expect("enabled folders");
        let mgr = manager(&db);
        let seed = crate::test_support::fetch_item(&db, set).await;

        let mix = mgr
            .mix_from_folder(&seed, set, Some(Arc::new(user)))
            .await
            .expect("mix");
        let names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
        assert_eq!(names, vec!["Rock In"]);
    }

    /// An `Audio` row in `library`, with `genre` on the row and as a genre item.
    async fn seed_library_song(db: &Database, id: Uuid, name: &str, genre: &str, library: Uuid) {
        crate::test_support::seed_top_parented_item(db, id, BaseItemKind::Audio, name, library)
            .await;
        set_genres(db, id, genre).await;
        seed_item_genre(db, id, genre).await;
    }

    /// Saves `id`'s row with `edit` applied, through the persistence service.
    async fn edit_row(db: &Database, id: Uuid, edit: impl FnOnce(&mut BaseItemEntity)) {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let mut row = crate::test_support::fetch_item(db, id).await;
        edit(&mut row);
        crate::FerrofinItemPersistenceService::new(db.clone())
            .save_items(std::slice::from_ref(&row))
            .await
            .expect("save");
    }

    /// `GetRecursiveChildren(user, …)` keeps only the children that pass
    /// `IsVisible(user)` and descends only into those
    /// (`Folder.AddChildrenFromCollection`): a playlist private to another
    /// user (`Playlist.IsVisible`: owner, shares or open access), linked into
    /// a box set seed or under the Playlists folder seed, and a box set the
    /// user's tag rules hide, a level down, add none of their members' genres,
    /// though the user may open those songs, nor does what the hidden box set
    /// links.
    #[tokio::test]
    async fn a_folder_seed_skips_the_folders_the_user_cannot_see() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x501);
        seed_named_item(&db, library, BaseItemKind::CollectionFolder, "Music").await;
        let [rock, jazz, blues, pop, country] =
            [0x101, 0x102, 0x103, 0x104, 0x105].map(Uuid::from_u128);
        for (id, genre) in [
            (rock, "Rock"),
            (jazz, "Jazz"),
            (blues, "Blues"),
            (pop, "Pop"),
            (country, "Country"),
        ] {
            seed_library_song(&db, id, &format!("{genre} A"), genre, library).await;
        }
        let mut users = Vec::new();
        for (id, name) in [(0x601, "owner"), (0x602, "other")] {
            let id = Uuid::from_u128(id);
            users.push(crate::test_support::seed_named_user(&db, id, name).await);
            crate::test_support::grant_default_permissions(&db, id).await;
        }
        let [owner, other] = <[UserEntity; 2]>::try_from(users).expect("two users");
        crate::user_entity_ext::set_preference(
            &db,
            &other.id,
            ferrofin_db::enums::PreferenceKind::BlockedTags,
            &["Hidden".to_owned()],
        )
        .await
        .expect("blocked tags");
        let playlists = Uuid::from_u128(0x301);
        seed_folder_item(
            &db,
            playlists,
            BaseItemKind::PlaylistsFolder,
            "Playlists",
            None,
        )
        .await;
        // A private playlist each, under the Playlists folder: the owner's
        // holds the jazz song, the other user's the rock song.
        for (id, user, song) in [(0x302, &owner, jazz), (0x303, &other, rock)] {
            let id = Uuid::from_u128(id);
            seed_folder_item(&db, id, BaseItemKind::Playlist, "List", Some(playlists)).await;
            edit_row(&db, id, |row| {
                row.path = Some(format!("/server/data/playlists/{id}"));
                row.data = Some(
                    serde_json::json!({"OwnerUserId": user.id, "OpenAccess": false}).to_string(),
                );
            })
            .await;
            set_ancestors(&db, id, &[playlists]).await;
            link(&db, id, song).await;
        }
        // set -> outer -> hidden_set -> deep, one level each: the tag-hidden
        // box set at the second level hides the visible one it links.
        let [set, outer, hidden_set, deep] = [0x201, 0x202, 0x203, 0x204].map(Uuid::from_u128);
        for (id, name) in [
            (set, "Set"),
            (outer, "Outer"),
            (hidden_set, "Tagged"),
            (deep, "Deep"),
        ] {
            seed_folder_item(&db, id, BaseItemKind::BoxSet, name, None).await;
        }
        edit_row(&db, hidden_set, |row| row.tags = Some("Hidden".to_owned())).await;
        link(&db, set, rock).await;
        link(&db, set, Uuid::from_u128(0x302)).await;
        link(&db, set, outer).await;
        link(&db, outer, pop).await;
        link(&db, outer, hidden_set).await;
        link(&db, hidden_set, blues).await;
        link(&db, hidden_set, deep).await;
        link(&db, deep, country).await;
        let mgr =
            manager(&db).with_visibility(Arc::new(crate::item_visibility::ItemVisibility::new(
                db.clone(),
                crate::test_support::item_repository_over(db.clone()),
                Arc::new(crate::localization_manager::LocalizationManager::new("US")),
                "/server/data".to_owned(),
            )));

        for (seed_id, user, expected) in [
            (
                set,
                &owner,
                vec!["Blues A", "Country A", "Jazz A", "Pop A", "Rock A"],
            ),
            (set, &other, vec!["Pop A", "Rock A"]),
            (playlists, &owner, vec!["Jazz A"]),
            (playlists, &other, vec!["Rock A"]),
        ] {
            let seed = crate::test_support::fetch_item(&db, seed_id).await;
            let mix = mgr
                .mix_from_folder(&seed, seed_id, Some(Arc::new(user.clone())))
                .await
                .expect("mix");
            let mut names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
            names.sort_unstable();
            assert_eq!(names, expected, "{} for {}", seed.type_, user.id);
        }
    }

    /// `AddChildrenFromCollection` descends only into the physical children
    /// that pass `IsVisible(user)`: below an album rated above the user's
    /// limit, a song with its own lower rating feeds no genre, nor, below a
    /// folder rated above the limit, does a playlist file with one (and what
    /// it links). What another path reaches still counts: a song the seed
    /// links itself, and, below the rated folder, a folder with its own rating
    /// that the seed links (its song, and what a playlist file in it links).
    /// That playlist file is found below the hidden folder before the folder
    /// that reaches it is a root, and found again through it a level later. A
    /// folder only a box set links passes the box set's
    /// `GetLinkedChildren(user)` only if it passes `IsVisibleStandalone(user)`
    /// when it has no path, as here, so below the hidden folder it adds
    /// nothing (what a playlist file in it links). The playlist files sit in
    /// plain folders, as one in an album is never walked
    /// (`a_folder_seed_walks_no_link_owner_inside_a_music_album`). A song in a
    /// disc folder inside a visible album counts even when the folder is rated
    /// above the limit: the album's `Tracks` take it with no test of the
    /// folders between. One in a disc folder inside the rated album does not.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_folder_seed_stops_at_the_physical_folders_the_user_cannot_see() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x501);
        seed_named_item(&db, library, BaseItemKind::CollectionFolder, "Music").await;
        let [
            seed,
            rated,
            open,
            rated_folder,
            own_rating,
            list,
            beside,
            deep,
            below,
            set,
            disc,
            rated_disc,
        ] = [
            0x201, 0x202, 0x203, 0x204, 0x205, 0x206, 0x207, 0x208, 0x209, 0x20a, 0x20b, 0x20c,
        ]
        .map(Uuid::from_u128);
        seed_folder_item(&db, seed, BaseItemKind::Folder, "Folder", None).await;
        seed_folder_item(&db, set, BaseItemKind::BoxSet, "Set", None).await;
        for (id, kind, name, parent, rating) in [
            (rated, BaseItemKind::MusicAlbum, "Rated", &[seed][..], "R"),
            (open, BaseItemKind::MusicAlbum, "Open", &[seed], "PG"),
            (
                rated_folder,
                BaseItemKind::Folder,
                "Rated Folder",
                &[seed],
                "R",
            ),
            (
                own_rating,
                BaseItemKind::Folder,
                "Own Rating",
                &[rated_folder, seed],
                "PG",
            ),
            (
                list,
                BaseItemKind::Playlist,
                "Inside",
                &[rated_folder, seed],
                "G",
            ),
            (
                beside,
                BaseItemKind::Playlist,
                "Beside",
                &[own_rating, rated_folder, seed],
                "G",
            ),
            (
                deep,
                BaseItemKind::Folder,
                "Deep",
                &[rated_folder, seed],
                "PG",
            ),
            (
                below,
                BaseItemKind::Playlist,
                "Below",
                &[deep, rated_folder, seed],
                "G",
            ),
            (disc, BaseItemKind::Folder, "Disc 2", &[open, seed], "R"),
            (
                rated_disc,
                BaseItemKind::Folder,
                "Disc 1",
                &[rated, seed],
                "PG",
            ),
        ] {
            seed_folder_item(&db, id, kind, name, Some(parent[0])).await;
            set_ancestors(&db, id, parent).await;
            set_rating(&db, id, rating).await;
        }
        for id in [list, beside, below] {
            edit_row(&db, id, |row| {
                row.path = Some(format!("/music/folder/{id}.m3u"));
            })
            .await;
        }
        let [rock, jazz, pop, blues, country, folk, soul, funk, ska] = [
            0x101, 0x102, 0x103, 0x104, 0x105, 0x106, 0x107, 0x108, 0x109,
        ]
        .map(Uuid::from_u128);
        for (id, name, genre, ancestors) in [
            (rock, "Rock A", "Rock", &[rated, seed][..]),
            (jazz, "Jazz A", "Jazz", &[open, seed]),
            (pop, "Pop A", "Pop", &[]),
            (blues, "Blues A", "Blues", &[own_rating, rated_folder, seed]),
            (country, "Country A", "Country", &[rated, seed]),
            (folk, "Folk A", "Folk", &[]),
            (soul, "Soul A", "Soul", &[]),
            (funk, "Funk A", "Funk", &[disc, open, seed]),
            (ska, "Ska A", "Ska", &[rated_disc, rated, seed]),
        ] {
            seed_rated_song(&db, id, name, genre, library, ancestors).await;
        }
        for (parent, child) in [
            (list, pop),
            (seed, own_rating),
            (seed, country),
            (beside, folk),
            (seed, set),
            (set, deep),
            (below, soul),
        ] {
            link(&db, parent, child).await;
        }
        let mut users = Vec::new();
        for (id, name) in [(0x601, "open"), (0x602, "limited")] {
            let id = Uuid::from_u128(id);
            users.push(crate::test_support::seed_named_user(&db, id, name).await);
            crate::test_support::grant_default_permissions(&db, id).await;
        }
        let [unlimited, mut limited] = <[UserEntity; 2]>::try_from(users).expect("two users");
        limited.max_parental_rating_score = Some(13);
        let mgr =
            manager(&db).with_visibility(Arc::new(crate::item_visibility::ItemVisibility::new(
                db.clone(),
                crate::test_support::item_repository_over(db.clone()),
                Arc::new(crate::localization_manager::LocalizationManager::new("US")),
                "/server/data".to_owned(),
            )));

        let folder = crate::test_support::fetch_item(&db, seed).await;
        for (user, expected) in [
            (
                &unlimited,
                vec![
                    "Blues A",
                    "Country A",
                    "Folk A",
                    "Funk A",
                    "Jazz A",
                    "Pop A",
                    "Rock A",
                    "Ska A",
                    "Soul A",
                ],
            ),
            (
                &limited,
                vec!["Blues A", "Country A", "Folk A", "Funk A", "Jazz A"],
            ),
        ] {
            let mix = mgr
                .mix_from_folder(&folder, seed, Some(Arc::new(user.clone())))
                .await
                .expect("mix");
            let mut names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
            names.sort_unstable();
            assert_eq!(names, expected, "for {}", user.id);
        }
    }

    /// A library-wide InstantMix starts below the library's physical folder,
    /// as a `CollectionFolder`'s children are its physical folders' children:
    /// that folder is never tested, so its own rating above the user's limit
    /// hides only the album that inherits it, not the albums with their own.
    /// An album without the user's allowed tag hides its song that carries
    /// it. Only a user whose rules can hide a folder has the walk's parents
    /// read, in one read.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_library_seed_walks_below_its_physical_folder() {
        let db = test_db().await;
        let [root, library, physical, tagged, untagged, inherits] =
            [0x701, 0x702, 0x703, 0x704, 0x705, 0x706].map(Uuid::from_u128);
        seed_folder_item(&db, root, BaseItemKind::AggregateFolder, "root", None).await;
        seed_named_item(&db, library, BaseItemKind::CollectionFolder, "Music").await;
        seed_folder_item(&db, physical, BaseItemKind::Folder, "music", Some(root)).await;
        set_rating(&db, physical, "R").await;
        for (album, rating) in [
            (tagged, Some("PG")),
            (untagged, Some("PG")),
            (inherits, None),
        ] {
            seed_folder_item(
                &db,
                album,
                BaseItemKind::MusicAlbum,
                "Album",
                Some(physical),
            )
            .await;
            set_ancestors(&db, album, &[physical, library]).await;
            if let Some(rating) = rating {
                set_rating(&db, album, rating).await;
            }
        }
        let [rock, jazz, pop] = [0x101, 0x102, 0x103].map(Uuid::from_u128);
        for (id, name, genre, album) in [
            (rock, "Rock A", "Rock", tagged),
            (jazz, "Jazz A", "Jazz", untagged),
            (pop, "Pop A", "Pop", inherits),
        ] {
            seed_rated_song(&db, id, name, genre, library, &[album, physical, library]).await;
        }
        for id in [tagged, rock, jazz, pop] {
            edit_row(&db, id, |row| row.tags = Some("Kids".to_owned())).await;
            crate::test_support::seed_item_value(
                &db,
                id,
                ferrofin_db::enums::ItemValueType::Tags,
                "Kids",
            )
            .await;
        }
        let mut users = Vec::new();
        for (id, name) in [(0x601, "open"), (0x602, "limited"), (0x603, "kids")] {
            let id = Uuid::from_u128(id);
            users.push(crate::test_support::seed_named_user(&db, id, name).await);
            crate::test_support::grant_default_permissions(&db, id).await;
        }
        let [unlimited, mut limited, kids] =
            <[UserEntity; 3]>::try_from(users).expect("three users");
        limited.max_parental_rating_score = Some(13);
        crate::user_entity_ext::set_preference(
            &db,
            &kids.id,
            ferrofin_db::enums::PreferenceKind::AllowedTags,
            &["Kids".to_owned()],
        )
        .await
        .expect("allowed tags");
        let visibility = Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            crate::test_support::item_repository_over(db.clone()),
            Arc::new(crate::localization_manager::LocalizationManager::new("US")),
            "/server/data".to_owned(),
        ));
        let mgr = manager(&db).with_visibility(Arc::clone(&visibility));

        let seed = crate::test_support::fetch_item(&db, library).await;
        for (user, expected, reads) in [
            (&unlimited, vec!["Jazz A", "Pop A", "Rock A"], 0),
            (&limited, vec!["Jazz A", "Rock A"], 1),
            (&kids, vec!["Rock A"], 1),
        ] {
            let before = visibility.hierarchy_reads();
            let mix = mgr
                .mix_from_folder(&seed, library, Some(Arc::new(user.clone())))
                .await
                .expect("mix");
            let mut names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
            names.sort_unstable();
            assert_eq!(names, expected, "for {}", user.id);
            assert_eq!(
                visibility.hierarchy_reads() - before,
                reads,
                "for {}",
                user.id
            );
        }
    }

    /// A box set's `GetLinkedChildren(user)` drops a linked folder from a
    /// library the user cannot open before the walk descends into it
    /// (`FilterLinkedChildrenPerUser`): a folder from another library, linked
    /// from a box set seed, adds nothing, not even what a playlist file inside
    /// it links from the library the user can open. A plain folder's links
    /// are not filtered, so the same folder linked from one is walked: at the
    /// same level as the box set's link, or a level after it drops the folder.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_folder_seed_skips_a_folder_a_box_set_links_from_a_library_the_user_cannot_open() {
        let db = test_db().await;
        let [first, second] = [0x501, 0x502].map(Uuid::from_u128);
        seed_named_item(&db, first, BaseItemKind::CollectionFolder, "First").await;
        seed_named_item(&db, second, BaseItemKind::CollectionFolder, "Second").await;
        let [set, mixes, list, shelf, crate_folder, long_shelf, outer] =
            [0x201, 0x202, 0x203, 0x204, 0x205, 0x206, 0x207].map(Uuid::from_u128);
        seed_folder_item(&db, set, BaseItemKind::BoxSet, "Set", None).await;
        seed_folder_item(&db, shelf, BaseItemKind::Folder, "Shelf", None).await;
        for (id, name) in [
            (crate_folder, "Crate"),
            (long_shelf, "Long Shelf"),
            (outer, "Outer"),
        ] {
            seed_folder_item(&db, id, BaseItemKind::Folder, name, None).await;
        }
        seed_folder_item(&db, mixes, BaseItemKind::Folder, "Mixes", Some(second)).await;
        set_ancestors(&db, mixes, &[second]).await;
        seed_folder_item(&db, list, BaseItemKind::Playlist, "List", Some(mixes)).await;
        set_ancestors(&db, list, &[mixes, second]).await;
        for (id, path) in [
            (mixes, "/music/second/Mixes"),
            (list, "/music/second/Mixes/list.m3u"),
        ] {
            edit_row(&db, id, |row| row.path = Some(path.to_owned())).await;
        }
        let [jazz, pop, rock] = [0x101, 0x102, 0x103].map(Uuid::from_u128);
        for (id, name, genre, library, ancestors) in [
            (jazz, "Jazz A", "Jazz", first, &[first][..]),
            (pop, "Pop A", "Pop", first, &[first]),
            (rock, "Rock B", "Rock", second, &[mixes, second]),
        ] {
            seed_library_song(&db, id, name, genre, library).await;
            edit_row(&db, id, |row| {
                row.parent_id = Some(guid_to_db(ancestors[0]));
            })
            .await;
            set_ancestors(&db, id, ancestors).await;
        }
        for (parent, child) in [
            (set, jazz),
            (set, mixes),
            (list, pop),
            (shelf, set),
            (shelf, crate_folder),
            (crate_folder, mixes),
            (long_shelf, set),
            (long_shelf, outer),
            (outer, crate_folder),
        ] {
            link(&db, parent, child).await;
        }
        let mut users = Vec::new();
        for (id, name) in [(0x601, "everything"), (0x602, "first only")] {
            let id = Uuid::from_u128(id);
            users.push(crate::test_support::seed_named_user(&db, id, name).await);
            crate::test_support::grant_default_permissions(&db, id).await;
        }
        let [everything, first_only] = <[UserEntity; 2]>::try_from(users).expect("two users");
        crate::user_entity_ext::set_permission(
            &db,
            &first_only.id,
            ferrofin_db::enums::PermissionKind::EnableAllFolders,
            false,
        )
        .await
        .expect("permission");
        crate::user_entity_ext::set_preference(
            &db,
            &first_only.id,
            ferrofin_db::enums::PreferenceKind::EnabledFolders,
            &[first.to_string()],
        )
        .await
        .expect("enabled folders");
        let mgr =
            manager(&db).with_visibility(Arc::new(crate::item_visibility::ItemVisibility::new(
                db.clone(),
                crate::test_support::item_repository_over(db.clone()),
                Arc::new(crate::localization_manager::LocalizationManager::new("US")),
                "/server/data".to_owned(),
            )));

        for (seed_id, user, expected) in [
            (set, &everything, vec!["Jazz A", "Pop A", "Rock B"]),
            (set, &first_only, vec!["Jazz A"]),
            (shelf, &everything, vec!["Jazz A", "Pop A", "Rock B"]),
            (shelf, &first_only, vec!["Jazz A", "Pop A"]),
            (long_shelf, &first_only, vec!["Jazz A", "Pop A"]),
        ] {
            let seed = crate::test_support::fetch_item(&db, seed_id).await;
            let mix = mgr
                .mix_from_folder(&seed, seed_id, Some(Arc::new(user.clone())))
                .await
                .expect("mix");
            let mut names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
            names.sort_unstable();
            assert_eq!(names, expected, "{} for {}", seed.type_, user.id);
        }
    }

    /// An album's walk takes only its tracks
    /// (`MusicAlbum.GetEligibleChildrenForRecursiveChildren` returns `Tracks`,
    /// whose `AddChildrenToList` follows no link below the album), so a
    /// playlist file inside an album adds nothing of what it links: not for a
    /// library seed that reaches the album below its physical folder, nor for
    /// a box set that links the album. One in a plain folder does, and so do
    /// the album's own links (`AddChildren` adds its `GetLinkedChildren(user)`).
    #[tokio::test]
    async fn a_folder_seed_walks_no_link_owner_inside_a_music_album() {
        let db = test_db().await;
        let [root, library, physical] = [0x701, 0x702, 0x703].map(Uuid::from_u128);
        seed_folder_item(&db, root, BaseItemKind::AggregateFolder, "root", None).await;
        seed_named_item(&db, library, BaseItemKind::CollectionFolder, "Music").await;
        seed_folder_item(&db, physical, BaseItemKind::Folder, "music", Some(root)).await;
        let [album, mixes, album_list, mixes_list, album_set, folder_set] =
            [0x201, 0x202, 0x203, 0x204, 0x205, 0x206].map(Uuid::from_u128);
        for (id, kind, name, ancestors) in [
            (
                album,
                BaseItemKind::MusicAlbum,
                "Album Three",
                &[physical, library][..],
            ),
            (mixes, BaseItemKind::Folder, "Mixes", &[physical, library]),
            (
                album_list,
                BaseItemKind::Playlist,
                "list",
                &[album, physical, library],
            ),
            (
                mixes_list,
                BaseItemKind::Playlist,
                "mix",
                &[mixes, physical, library],
            ),
        ] {
            seed_folder_item(&db, id, kind, name, Some(ancestors[0])).await;
            set_ancestors(&db, id, ancestors).await;
        }
        for (id, path) in [
            (album_list, "/music/Album Three/list.m3u"),
            (mixes_list, "/music/Mixes/mix.m3u"),
        ] {
            edit_row(&db, id, |row| row.path = Some(path.to_owned())).await;
        }
        for (id, name) in [(album_set, "Album Set"), (folder_set, "Folder Set")] {
            seed_folder_item(&db, id, BaseItemKind::BoxSet, name, None).await;
        }
        let [jazz, rock, pop, folk, soul] =
            [0x101, 0x102, 0x103, 0x104, 0x105].map(Uuid::from_u128);
        for (id, name, genre, ancestors) in [
            (jazz, "Jazz A", "Jazz", &[][..]),
            (rock, "Rock A", "Rock", &[album, physical, library]),
            (pop, "Pop A", "Pop", &[]),
            (folk, "Folk A", "Folk", &[]),
            (soul, "Soul A", "Soul", &[]),
        ] {
            seed_rated_song(&db, id, name, genre, library, ancestors).await;
        }
        for (parent, child) in [
            (album_list, pop),
            (mixes_list, folk),
            (album, soul),
            (album_set, jazz),
            (album_set, album),
            (folder_set, jazz),
            (folder_set, mixes),
        ] {
            link(&db, parent, child).await;
        }
        let user = crate::test_support::seed_named_user(&db, Uuid::from_u128(0x601), "user").await;
        crate::test_support::grant_default_permissions(&db, Uuid::from_u128(0x601)).await;
        let mgr =
            manager(&db).with_visibility(Arc::new(crate::item_visibility::ItemVisibility::new(
                db.clone(),
                crate::test_support::item_repository_over(db.clone()),
                Arc::new(crate::localization_manager::LocalizationManager::new("US")),
                "/server/data".to_owned(),
            )));

        for (seed_id, expected) in [
            (library, vec!["Folk A", "Rock A", "Soul A"]),
            (album_set, vec!["Jazz A", "Rock A", "Soul A"]),
            (folder_set, vec!["Folk A", "Jazz A"]),
        ] {
            let seed = crate::test_support::fetch_item(&db, seed_id).await;
            let mix = mgr
                .mix_from_folder(&seed, seed_id, Some(Arc::new(user.clone())))
                .await
                .expect("mix");
            let mut names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
            names.sort_unstable();
            assert_eq!(names, expected, "{}", seed.type_);
        }
    }

    /// Seeds a song rated G in `library` with its genre, below `ancestors`
    /// (nearest first), the first of them its parent.
    async fn seed_rated_song(
        db: &Database,
        id: Uuid,
        name: &str,
        genre: &str,
        library: Uuid,
        ancestors: &[Uuid],
    ) {
        crate::test_support::seed_top_parented_item(db, id, BaseItemKind::Audio, name, library)
            .await;
        set_genres(db, id, genre).await;
        seed_item_genre(db, id, genre).await;
        set_rating(db, id, "G").await;
        if let Some(parent) = ancestors.first() {
            edit_row(db, id, |row| row.parent_id = Some(guid_to_db(*parent))).await;
            set_ancestors(db, id, ancestors).await;
        }
    }

    /// Stores `rating` as the row's own rating and its parental score, as a
    /// refresh does ([`crate::item_visibility::ItemVisibility::update_rating_scores`]).
    async fn set_rating(db: &Database, id: Uuid, rating: &str) {
        let score = match rating {
            "G" => 0,
            "PG" => 10,
            _ => 17,
        };
        edit_row(db, id, |row| {
            row.official_rating = Some(rating.to_owned());
            row.inherited_parental_rating_value = Some(score);
            row.inherited_parental_rating_sub_value = Some(0);
        })
        .await;
    }

    /// `GetInstantMixFromGenres` catches a `GetMusicGenre` that throws and
    /// leaves that name out (MusicManager.cs:73-83): the mix is the other
    /// names' songs, not a failed request.
    #[tokio::test]
    async fn a_genre_that_cannot_be_created_is_left_out() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x101), "Rock A", "Rock").await;
        seed_song(&db, Uuid::from_u128(0x102), "Jazz A", "Jazz").await;
        let dir = tempfile::tempdir().expect("tempdir");
        // A file where the MusicGenre directory belongs: no name directory
        // can be made below it.
        std::fs::write(dir.path().join("blocker"), b"").expect("blocker");
        let persistence: Arc<dyn ferrofin_traits::persistence::ItemPersistenceService> =
            Arc::new(crate::FerrofinItemPersistenceService::new(db.clone()));
        let mgr = manager(&db).with_by_name_store(crate::by_name_store::ByNameStore::new(
            persistence,
            dir.path().join("Genre"),
            dir.path().join("blocker").join("MusicGenre"),
            dir.path().join("Studio"),
            dir.path().join("artists"),
        ));

        let mix = mgr
            .get_instant_mix_from_genres(
                &["Rock".to_owned(), "Comedy".to_owned()],
                None,
                &DtoOptions::default(),
            )
            .await
            .expect("a failed create leaves the name out");
        let names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
        assert_eq!(names, vec!["Rock A"]);
    }

    #[tokio::test]
    async fn instant_mix_from_album_uses_the_album_genres() {
        let db = test_db().await;
        seed_song(&db, Uuid::from_u128(0x101), "Rock A", "Rock").await;
        seed_song(&db, Uuid::from_u128(0x102), "Jazz A", "Jazz").await;
        let album = Uuid::from_u128(0x104);
        seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Album").await;
        set_genres(&db, album, "Rock").await;
        let mgr = manager(&db);

        let mix = mgr
            .get_instant_mix_from_item(album, None, &DtoOptions::default())
            .await
            .expect("mix");
        let names: Vec<&str> = mix.iter().filter_map(|r| r.name.as_deref()).collect();
        assert_eq!(names, vec!["Rock A"]);
    }
}
