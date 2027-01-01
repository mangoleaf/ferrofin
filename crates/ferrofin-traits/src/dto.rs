//! DTO-projection **service** trait — the presentation seam.
//!
//! Port of `IDtoService` in `MediaBrowser.Controller.Dto`. This is the layer
//! that turns persisted [`BaseItemEntity`] rows into the wire-shaped
//! [`BaseItemDto`] the API returns, honoring the field/image toggles carried by
//! [`DtoOptions`].
//!
//! Port rules applied:
//! - Item **identity** / owner arguments become [`uuid::Uuid`]; the C# `BaseItem
//!   Item`/`BaseItem? owner` domain objects are not ported.
//! - The `User?` argument becomes an optional [`UserEntity`] row (the domain
//!   `User` maps to the persistence entity per the crate-wide rule).
//! - Projected results are `ferrofin-model` DTOs ([`BaseItemDto`]).
//! - The `IReadOnlyList<BaseItemDto> GetBaseItemDtos` overload collapses to a
//!   single slice-in / `Vec`-out method; the `skipVisibilityCheck` flag is kept
//!   because it changes behaviour rather than being an OOP-tree artifact.
//! - Synchronous C# methods become `async fn -> Result<_, ServiceError>`, since
//!   a real projection touches image/user-data lookups behind the trait.
//!
//! The trait is object-safe (`AppState` holds it behind `Arc<dyn _>`) and
//! carries a `_assert_object_safe_dto_service` compile-time assertion.

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::BaseItemDto;
use uuid::Uuid;

use crate::error::ServiceError;
use crate::options::DtoOptions;
use crate::page_rules::HiddenDetails;

/// Projects persisted item rows into wire-shaped [`BaseItemDto`]s.
///
/// Port of `IDtoService`. Implementations (Wave 6, `ferrofin-core`) resolve the
/// per-field/image toggles in [`DtoOptions`], fold in the requesting user's
/// play-state, and produce the presentation DTO the API serializes.
#[async_trait]
pub trait DtoService: Send + Sync {
    /// Projects a single item row into a [`BaseItemDto`].
    ///
    /// Port of `GetBaseItemDto(BaseItem, DtoOptions, User?, BaseItem? owner)`:
    /// the item is passed as its persisted [`BaseItemEntity`] row, the optional
    /// requesting user as an optional [`UserEntity`], and the optional owning
    /// item as an [`owner_id`](Uuid).
    async fn get_base_item_dto(
        &self,
        item: &BaseItemEntity,
        options: &DtoOptions,
        user: Option<&UserEntity>,
        owner_id: Option<Uuid>,
    ) -> Result<BaseItemDto, ServiceError>;

    /// Projects many item rows into [`BaseItemDto`]s in one pass.
    ///
    /// Port of `GetBaseItemDtos(...)`. With a user, `false` keeps the rows
    /// `IsVisible` passes; `skip_visibility_check` skips that filter when the
    /// caller has already filtered the input set.
    async fn get_base_item_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
        owner_id: Option<Uuid>,
        skip_visibility_check: bool,
    ) -> Result<Vec<BaseItemDto>, ServiceError>;

    /// Projects a playlist's or box set's members as a page, like
    /// [`Self::get_base_item_dtos`].
    ///
    /// Upstream resolves these linked children with every field loaded
    /// (`Folder.ResolveLinkedChildren` with a parameterless `DtoOptions`, or a
    /// box set's per-member `GetLinkedChild` by id), so their provider ids are
    /// always present, whatever fields the client asked for. That decides a
    /// never-written member's `UserData.Key`: its provider key, as on its own
    /// page. The default projects them as a plain list.
    async fn get_linked_children_dtos(
        &self,
        items: &[BaseItemEntity],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        self.get_base_item_dtos(items, options, user, None, true)
            .await
    }

    /// Whether the item itself supports downloading (`BaseItem.CanDownload()`),
    /// before the user's permission is applied. Must agree with a userless DTO.
    /// Implementations may answer directly without building the entire DTO.
    async fn can_download(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        let options = DtoOptions {
            fields: vec![ferrofin_model::querying::ItemFields::CanDownload],
            enable_images: false,
            enable_user_data: false,
            ..DtoOptions::default()
        };
        Ok(self
            .get_base_item_dto(item, &options, None, None)
            .await?
            .can_download
            .unwrap_or(false))
    }

    /// Whether `user` may delete `item` — C# `BaseItem.CanDelete(User)`, the
    /// check `LibraryController.DeleteItem`/`DeleteItems` make before deleting.
    ///
    /// This is the **same value** the projection puts in the DTO's
    /// `CanDelete` for that user, which is what jellyfin-web shows its
    /// "Delete" menu entry by; the delete endpoints ask here so the two can
    /// never disagree. The default reads it off
    /// [`Self::get_base_item_dto`] with only the `CanDelete` field requested
    /// (no `CanDelete` in the DTO reads as `false`); an implementation may
    /// answer more cheaply, but must answer identically.
    ///
    /// # Errors
    ///
    /// Whatever the projection's reads return.
    async fn can_delete(
        &self,
        item: &BaseItemEntity,
        user: &UserEntity,
    ) -> Result<bool, ServiceError> {
        let options = DtoOptions {
            fields: vec![ferrofin_model::querying::ItemFields::CanDelete],
            enable_images: false,
            enable_user_data: false,
            ..DtoOptions::default()
        };
        Ok(self
            .get_base_item_dto(item, &options, Some(user), None)
            .await?
            .can_delete
            .unwrap_or(false))
    }

    /// What plugins hide of each of `items` from `user` now: nothing of one
    /// they watched. The responses above leave it out themselves; this is for
    /// whatever else has an item's text in it. The default is a service
    /// without page rules, which hides nothing.
    ///
    /// # Errors
    ///
    /// Whatever reading the rules and the watched state returns.
    async fn hidden_from(
        &self,
        items: &[BaseItemEntity],
        user: &UserEntity,
    ) -> Result<Vec<HiddenDetails>, ServiceError> {
        let _ = user;
        Ok(vec![HiddenDetails::default(); items.len()])
    }

    /// `items` without those whose title is [hidden](Self::hidden_from) from
    /// `user`: what a search by name may find. Finding one would tell its title.
    ///
    /// # Errors
    ///
    /// As [`Self::hidden_from`].
    async fn with_titles_shown(
        &self,
        mut items: Vec<BaseItemEntity>,
        user: &UserEntity,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let mut hidden = self.hidden_from(&items, user).await?.into_iter();
        items.retain(|_| hidden.next().is_some_and(|hidden| !hidden.title));
        Ok(items)
    }
}

/// Compile-time assertion that [`DtoService`] is object-safe, so it can be
/// stored as `Arc<dyn DtoService>` in `AppState`.
fn _assert_object_safe_dto_service(_: &dyn DtoService) {}
