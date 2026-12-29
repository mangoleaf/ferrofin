// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The user page and its API: `Api/Controllers/UserPagesController.cs`,
//! `Api/Controllers/UserSmartListController.cs` (but its image actions,
//! which come with the images), the access rule
//! (`Utilities/UserPageAccess.cs`) and the filter that applies it to every
//! user action (`Api/Filters/RequireUserPageAccessAttribute.cs`).
//!
//! A user manages the lists they are on: a playlist mapped to them (or,
//! for a legacy one, owned by them) and a collection they own. Collections
//! also take the "Allow this user to manage collections" permission
//! (administrators always have it). Upstream's Plugin Pages sidebar entry
//! needs that separate plugin, which Ferrofin does not have: as upstream
//! without it, the page is reached at its address,
//! `/Plugins/SmartLists/Pages/UserPlaylists`.

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::smart_lists_api::{SmartListsApi, SmartListsBody, SmartListsReply};
use ferrofin_util::guid_extensions::parse_dotnet_guid;
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::model::{
    Expression, ExpressionSet, JsonDateTime, OrderDto, RefreshTriggerType, SmartCollectionDto,
    SmartListDto, SmartListType, SmartPlaylistDto, UserPlaylistMapping,
};
use super::super::refresh::queue::RefreshQueueItem;
use super::super::{EXTENSION_ID, SmartListsConfig, fields, playlists, validation};
use super::{
    INVALID_ID, LIST_NOT_FOUND, RefreshOperation, SmartListsService, api_json, bind_list,
    keep_creation,
};

/// The user page (`Configuration/user-playlists.html`).
const USER_PAGE: &str = include_str!(concat!(env!("OUT_DIR"), "/smartlists/user-playlists.html"));

/// `GetFeatureDisabledPage`'s page, as the controller writes it.
const FEATURE_DISABLED_PAGE: &str = include_str!("user/feature_disabled.html");

/// `MaxMediaTypesLimit`.
const MAX_MEDIA_TYPES: usize = 50;

const NOT_AUTHENTICATED: &str = "User not authenticated. Please log in to access SmartLists.";
const PAGE_DISABLED: &str = "The user page is currently disabled by an administrator. Please contact your administrator for access to SmartLists.";
const USER_NOT_ALLOWED: &str = "You do not have permission to access the SmartLists user page. Please contact your administrator for access.";
const CANNOT_CREATE_COLLECTIONS: &str = "You do not have permission to create collections. Contact your administrator to grant the 'Allow this user to manage collections' permission.";
const CANNOT_MANAGE_COLLECTIONS: &str = "You do not have permission to manage collections. Contact your administrator to grant the 'Allow this user to manage collections' permission.";

/// `UserPageAccessResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserPageAccess {
    /// May use the page.
    Allowed,
    /// The page is off (or the configuration could not be read).
    PageDisabled,
    /// The page is on, for other users.
    UserNotAllowed,
}

/// `UserPageAccess.Evaluate`: administrators always; everyone else only
/// while the page is enabled and, when an allowed-users list is set, only
/// those on it. The nil id (no identifiable user) is a non-administrator on
/// no list, and no configuration fails closed.
pub(crate) fn evaluate_access(
    is_admin: bool,
    user_id: Uuid,
    config: Option<&SmartListsConfig>,
) -> UserPageAccess {
    if !user_id.is_nil() && is_admin {
        return UserPageAccess::Allowed;
    }
    let Some(config) = config.filter(|c| c.enable_user_page) else {
        return UserPageAccess::PageDisabled;
    };
    match config.allowed_user_page_users.as_deref() {
        None | Some([]) => UserPageAccess::Allowed,
        Some(allowed) => {
            if allowed
                .iter()
                .any(|id| parse_dotnet_guid(id) == Some(user_id))
            {
                UserPageAccess::Allowed
            } else {
                UserPageAccess::UserNotAllowed
            }
        }
    }
}

/// `IsUserInPlaylist`: a playlist for every user is no one's; else a
/// mapping to `user`, or its legacy single user.
pub(crate) fn is_user_in_playlist(playlist: &SmartPlaylistDto, user: Uuid) -> bool {
    if playlist.all_users {
        return false;
    }
    if playlist
        .user_playlists
        .iter()
        .flatten()
        .any(|m| parse_dotnet_guid(&m.user_id) == Some(user))
    {
        return true;
    }
    playlist
        .common
        .user_id
        .as_deref()
        .filter(|u| !u.is_empty())
        .and_then(parse_dotnet_guid)
        == Some(user)
}

/// Whether `user` owns `collection` (`Guid.TryParse(UserId) == userId`).
fn owns_collection(collection: &SmartCollectionDto, user: Uuid) -> bool {
    collection
        .common
        .user_id
        .as_deref()
        .and_then(parse_dotnet_guid)
        == Some(user)
}

/// `new { message }` with `status`.
fn message(status: u16, text: impl Into<String>) -> SmartListsReply {
    SmartListsReply::json(status, json!({ "message": text.into() }))
}

/// `new { error }` with `status`.
fn error(status: u16, text: impl Into<String>) -> SmartListsReply {
    SmartListsReply::json(status, json!({ "error": text.into() }))
}

/// The list an id names, once the caller may act on it (`ExecuteListAction`
/// and its copies).
enum Owned {
    Playlist(SmartPlaylistDto),
    Collection(SmartCollectionDto),
}

/// `CreatePlaylistRequest` with its `SimpleRuleGroup`s, bound as MVC binds
/// it (member names ignoring case) and checked as its `[Required]` members
/// are.
struct CreatePlaylistRequest {
    name: String,
    media_types: Vec<String>,
    rules: Vec<Vec<(String, String, Option<String>)>>,
}

/// The member of `object` called `name`, ignoring case.
fn member<'a>(object: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a Value> {
    object
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// A `[Required]` string: absent keeps its `string.Empty` initializer, and
/// `null` or empty is refused under `key`.
fn required_string(
    object: &serde_json::Map<String, Value>,
    name: &str,
    key: &str,
    errors: &mut Vec<(String, String)>,
) -> String {
    match member(object, name) {
        Some(Value::String(text)) if !text.is_empty() => return text.clone(),
        Some(Value::String(_) | Value::Null) | None => {}
        Some(_) => {
            errors.push((
                format!("$.{name}"),
                format!("The JSON value could not be converted to System.String. Path: $.{name}"),
            ));
            return String::new();
        }
    }
    errors.push((key.to_owned(), format!("The {name} field is required.")));
    String::new()
}

impl CreatePlaylistRequest {
    /// Binds `body`, or the model-state complaints.
    fn bind(body: &Value) -> Result<Self, Vec<(String, String)>> {
        let Some(object) = body.as_object() else {
            return Err(vec![(
                "$".to_owned(),
                "The JSON value could not be converted to CreatePlaylistRequest.".to_owned(),
            )]);
        };
        let mut errors = Vec::new();
        let name = required_string(object, "Name", "Name", &mut errors);
        let media_types = match member(object, "MediaTypes") {
            None => Vec::new(),
            Some(Value::Null) => {
                errors.push((
                    "MediaTypes".to_owned(),
                    "The MediaTypes field is required.".to_owned(),
                ));
                Vec::new()
            }
            Some(value) => match serde_json::from_value::<Vec<String>>(value.clone()) {
                Ok(types) => types,
                Err(e) => {
                    errors.push(("$.MediaTypes".to_owned(), e.to_string()));
                    Vec::new()
                }
            },
        };
        let mut rules = Vec::new();
        match member(object, "Rules") {
            None => {}
            Some(Value::Null) => {
                errors.push((
                    "Rules".to_owned(),
                    "The Rules field is required.".to_owned(),
                ));
            }
            Some(Value::Array(groups)) => {
                for (g, group) in groups.iter().enumerate() {
                    let Some(group) = group.as_object() else {
                        errors.push((format!("$.Rules[{g}]"), "Not a rule group.".to_owned()));
                        continue;
                    };
                    let mut group_rules = Vec::new();
                    match member(group, "Rules") {
                        None => {}
                        Some(Value::Null) => errors.push((
                            format!("Rules[{g}].Rules"),
                            "The Rules field is required.".to_owned(),
                        )),
                        Some(Value::Array(items)) => {
                            for (r, rule) in items.iter().enumerate() {
                                let Some(rule) = rule.as_object() else {
                                    errors.push((
                                        format!("$.Rules[{g}].Rules[{r}]"),
                                        "Not a rule.".to_owned(),
                                    ));
                                    continue;
                                };
                                let prefix = format!("Rules[{g}].Rules[{r}]");
                                let field = required_string(
                                    rule,
                                    "Field",
                                    &format!("{prefix}.Field"),
                                    &mut errors,
                                );
                                let operator = required_string(
                                    rule,
                                    "Operator",
                                    &format!("{prefix}.Operator"),
                                    &mut errors,
                                );
                                let value = member(rule, "Value")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned);
                                group_rules.push((field, operator, value));
                            }
                        }
                        Some(_) => errors.push((
                            format!("$.Rules[{g}].Rules"),
                            "Not a list of rules.".to_owned(),
                        )),
                    }
                    rules.push(group_rules);
                }
            }
            Some(_) => errors.push((
                "$.Rules".to_owned(),
                "Not a list of rule groups.".to_owned(),
            )),
        }
        if errors.is_empty() {
            Ok(Self {
                name,
                media_types,
                rules,
            })
        } else {
            Err(errors)
        }
    }

    /// `ConvertRulesToExpressionSets`: each group's rules, AND-ed, the groups
    /// OR-ed; an empty group is left out.
    fn expression_sets(&self) -> Vec<ExpressionSet> {
        self.rules
            .iter()
            .filter(|group| !group.is_empty())
            .map(|group| {
                ExpressionSet::of(
                    group
                        .iter()
                        .map(|(field, operator, value)| {
                            Expression::new(field, operator, value.as_deref().unwrap_or_default())
                        })
                        .collect(),
                )
            })
            .collect()
    }
}

impl SmartListsService {
    /// The plugin configuration as `Plugin.Instance?.Configuration` holds
    /// it: its defaults when none is stored, none when the plugin's settings
    /// cannot be reached or do not read. Upstream's typed configuration
    /// refuses a document it cannot bind, so it never holds one; the plugin
    /// manager here stores any JSON (an enum member's unknown name, a
    /// `null`), and reading such a document as the defaults would open a
    /// page the administrator turned off, so it fails closed.
    async fn user_page_config(&self) -> Option<SmartListsConfig> {
        match self.plugins.get_plugin_configuration(EXTENSION_ID).await {
            Ok(bytes) if bytes.is_empty() => Some(SmartListsConfig::default()),
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(config) => Some(config),
                Err(error) => {
                    tracing::warn!(%error, "SmartLists: the plugin configuration does not read; the user page stays closed");
                    None
                }
            },
            Err(error) => {
                tracing::warn!(%error, "SmartLists: could not read the plugin configuration");
                None
            }
        }
    }

    /// Whether `user` is an administrator
    /// (`HasPermission(PermissionKind.IsAdministrator)`).
    async fn is_admin(&self, user: Uuid) -> Result<bool, ServiceError> {
        Ok(self
            .user_data
            .get_content_permissions(user)
            .await?
            .is_some_and(|p| p.is_administrator))
    }

    /// `UserPageAccess.Evaluate` for `user` (the nil id for none).
    async fn user_page_access(&self, user: Uuid) -> Result<UserPageAccess, ServiceError> {
        let is_admin = !user.is_nil() && self.is_admin(user).await?;
        let config = self.user_page_config().await;
        Ok(evaluate_access(is_admin, user, config.as_ref()))
    }

    /// `RequireUserPageAccessAttribute.OnActionExecuting`: the caller, or
    /// the `401`/`403` that stops the action.
    async fn require_user_page_access(
        &self,
        caller: Option<Uuid>,
    ) -> Result<Result<Uuid, SmartListsReply>, ServiceError> {
        let Some(user) = caller.filter(|c| !c.is_nil()) else {
            return Ok(Err(message(401, NOT_AUTHENTICATED)));
        };
        Ok(match self.user_page_access(user).await? {
            UserPageAccess::Allowed => Ok(user),
            UserPageAccess::PageDisabled => Err(message(403, PAGE_DISABLED)),
            UserPageAccess::UserNotAllowed => Err(message(403, USER_NOT_ALLOWED)),
        })
    }

    /// `CanUserManageCollections`: an existing user who is an administrator
    /// or holds `EnableCollectionManagement`.
    async fn can_manage_collections(&self, user: Uuid) -> Result<bool, ServiceError> {
        if self.users.get_user_by_id(user).await?.is_none() {
            return Ok(false);
        }
        Ok(self
            .user_data
            .get_content_permissions(user)
            .await?
            .is_some_and(|p| p.is_administrator || p.enable_collection_management))
    }

    /// `EnqueueRefreshOperation` (and the creates' own entries): `list`
    /// queued for `operation` on behalf of `user` (`N` form).
    fn enqueue_for(&self, list: SmartListDto, operation: RefreshOperation, user: Option<String>) {
        let mut item = RefreshQueueItem::new(list, operation, RefreshTriggerType::Manual);
        item.user_id = user;
        self.refresh.queue.enqueue(item);
    }

    /// `ExecuteListAction`'s lookup: the list `id` names, once `user` is on
    /// it (and, for a collection, may manage collections); else the reply.
    async fn owned_list(
        &self,
        id: &str,
        user: Uuid,
    ) -> Result<Result<Owned, SmartListsReply>, ServiceError> {
        let Some(guid) = parse_dotnet_guid(id) else {
            return Ok(Err(message(400, INVALID_ID)));
        };
        if let Some(playlist) = self.store.get_playlist(guid) {
            if !is_user_in_playlist(&playlist, user) {
                return Ok(Err(SmartListsReply::forbid()));
            }
            return Ok(Ok(Owned::Playlist(playlist)));
        }
        if let Some(collection) = self.store.get_collection(guid) {
            if !owns_collection(&collection, user) {
                return Ok(Err(SmartListsReply::forbid()));
            }
            if !self.can_manage_collections(user).await? {
                return Ok(Err(message(403, CANNOT_MANAGE_COLLECTIONS)));
            }
            return Ok(Ok(Owned::Collection(collection)));
        }
        Ok(Err(message(404, LIST_NOT_FOUND)))
    }

    /// The caller's lists (`GetUserPlaylists`' filter): the playlists they
    /// are on, then the collections they own.
    fn user_owned_lists(&self, user: Uuid) -> (Vec<SmartPlaylistDto>, Vec<SmartCollectionDto>) {
        let read = self.store.read_all();
        let playlists = read
            .playlists
            .into_iter()
            .filter(|p| is_user_in_playlist(p, user))
            .collect();
        let collections = read
            .collections
            .into_iter()
            .filter(|c| owns_collection(c, user))
            .collect();
        (playlists, collections)
    }

    // ---- `UserPagesController` ----

    /// `GetUserPlaylistsPage`.
    pub(super) async fn user_page_reply(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = caller.unwrap_or_default();
        if self.user_page_access(user).await? != UserPageAccess::Allowed {
            return Ok(SmartListsReply::content(
                "text/html; charset=utf-8",
                FEATURE_DISABLED_PAGE,
            ));
        }
        Ok(SmartListsReply::content("text/html", USER_PAGE))
    }

    // ---- `UserSmartListController` ----

    /// `GetUserPlaylists`.
    pub(super) async fn user_lists_reply(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let (playlists, collections) = self.user_owned_lists(user);
        let lists = playlists
            .into_iter()
            .map(SmartListDto::Playlist)
            .chain(collections.into_iter().map(SmartListDto::Collection))
            .collect();
        match self.list_rows(lists).await {
            Ok(rows) => Ok(SmartListsReply::ok(Value::Array(rows))),
            Err(e) => {
                tracing::error!(error = %e, "SmartLists: error retrieving user playlists");
                Ok(error(500, "Failed to retrieve playlists"))
            }
        }
    }

    /// `GetSmartList`.
    pub(super) async fn user_get_list_reply(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let Some(guid) = parse_dotnet_guid(id) else {
            return Ok(message(400, INVALID_ID));
        };
        if let Some(mut playlist) = self.store.get_playlist(guid) {
            if !is_user_in_playlist(&playlist, user) {
                return Ok(SmartListsReply::forbid());
            }
            playlist.common.migrate_legacy_fields();
            return Ok(SmartListsReply::ok(api_json(&playlist)?));
        }
        if let Some(mut collection) = self.store.get_collection(guid) {
            if !owns_collection(&collection, user) {
                return Ok(SmartListsReply::forbid());
            }
            collection.common.migrate_legacy_fields();
            return Ok(SmartListsReply::ok(api_json(&collection)?));
        }
        Ok(message(404, LIST_NOT_FOUND))
    }

    /// `CreateUserSmartList`: the body binds as a playlist (`[FromBody]
    /// SmartPlaylistDto?`), then becomes a collection when its `Type` says
    /// so; the caller owns it whatever the body names, and the server picks
    /// its id.
    #[allow(clippy::too_many_lines)]
    pub(super) async fn user_create_list_reply(
        &self,
        caller: Option<Uuid>,
        body: Option<Value>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let list = match body {
            Some(body) => match serde_json::from_value::<SmartPlaylistDto>(body) {
                Ok(list) => Some(list),
                Err(e) => {
                    tracing::debug!(error = %e, "SmartLists: a user list body does not bind");
                    return Ok(SmartListsReply {
                        status: 400,
                        body: SmartListsBody::Validation(vec![("$".to_owned(), e.to_string())]),
                        location: None,
                    });
                }
            },
            None => None,
        };
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let Some(mut list) = list else {
            return Ok(error(400, "List data is required"));
        };
        if self.users.get_user_by_id(user).await?.is_none() {
            return Ok(error(400, "User not found"));
        }
        tracing::info!(list_type = ?list.common.r#type, list = %list.common.name, "SmartLists: user creates a list");
        if let Err(message) =
            validation::validate_smart_list(Some(&SmartListDto::Playlist(list.clone())))
        {
            tracing::warn!(user_id = %user, list = %list.common.name, error = %message, "SmartLists: validation failed for a user's new list");
            return Ok(error(400, message));
        }
        list.common.migrate_legacy_fields();
        let is_collection = list.common.r#type == SmartListType::Collection;
        if is_collection && !self.can_manage_collections(user).await? {
            return Ok(error(
                403,
                "You do not have permission to create collections",
            ));
        }
        let user_n = playlists::normalize_uuid(user);
        list.all_users = false;
        list.common.user_id = Some(user_n.clone());
        list.user_playlists = Some(vec![UserPlaylistMapping {
            user_id: user_n.clone(),
            jellyfin_playlist_id: None,
        }]);
        if list.common.name.trim().is_empty() {
            let kind = if is_collection {
                "Collection"
            } else {
                "Playlist"
            };
            return Ok(error(400, format!("{kind} name is required")));
        }
        list.common.id = Some(Uuid::new_v4().to_string());
        list.common.file_name = None;
        if list.common.order.is_none() {
            list.common.order = Some(OrderDto {
                name: None,
                sort_options: Some(Vec::new()),
            });
        }
        if is_collection {
            let mut collection = SmartCollectionDto::from_playlist(list);
            collection.common.r#type = SmartListType::Collection;
            collection.common.user_id = Some(user_n);
            collection.common.date_created = Some(JsonDateTime::from_utc(chrono::Utc::now()));
            let affixes = self.affixes().await;
            let formatted = affixes.format(&collection.common.name);
            if let Some(duplicate) =
                self.collection_name_conflict(&affixes, &formatted, collection.common.id.as_deref())
            {
                tracing::warn!(user_id = %user, collection = %collection.common.name, "SmartLists: a user cannot create a collection - a collection with this name already exists");
                return Ok(Self::conflict_reply(&affixes, &formatted, &duplicate));
            }
            let created = match self.store.save_collection(collection) {
                Ok(created) => created,
                Err(e) => {
                    tracing::error!(error = %e, "SmartLists: error creating user smart list");
                    return Ok(error(500, "Failed to create smart list"));
                }
            };
            self.refresh.auto.update_collection_in_cache(&created);
            if created.common.enabled {
                let owner = created.common.user_id.clone();
                self.enqueue_for(
                    SmartListDto::Collection(created.clone()),
                    RefreshOperation::Create,
                    owner,
                );
                tracing::info!(user_id = %user, collection = %created.common.name, "SmartLists: user created smart collection and enqueued it for refresh");
            } else {
                tracing::info!(user_id = %user, collection = %created.common.name, "SmartLists: user created disabled smart collection");
            }
            return Ok(created_reply(
                created.common.id.as_deref().unwrap_or_default(),
                api_json(&created)?,
            ));
        }
        list.common.date_created = Some(JsonDateTime::from_utc(chrono::Utc::now()));
        let created = match self.store.save_playlist(list) {
            Ok(created) => created,
            Err(e) => {
                tracing::error!(error = %e, "SmartLists: error creating user smart list");
                return Ok(error(500, "Failed to create smart list"));
            }
        };
        self.refresh.auto.update_playlist_in_cache(&created);
        if created.common.enabled {
            self.enqueue_for(
                SmartListDto::Playlist(created.clone()),
                RefreshOperation::Create,
                Some(user_n),
            );
            tracing::info!(user_id = %user, playlist = %created.common.name, "SmartLists: user created smart playlist and enqueued it for refresh");
        } else {
            tracing::info!(user_id = %user, playlist = %created.common.name, "SmartLists: user created disabled smart playlist");
        }
        Ok(created_reply(
            created.common.id.as_deref().unwrap_or_default(),
            api_json(&created)?,
        ))
    }

    /// `CreateUserPlaylist`: a playlist from a name, media types and simple
    /// rule groups.
    pub(super) async fn user_create_playlist_reply(
        &self,
        caller: Option<Uuid>,
        body: &Value,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let request = match CreatePlaylistRequest::bind(body) {
            Ok(request) => request,
            Err(errors) => {
                return Ok(SmartListsReply {
                    status: 400,
                    body: SmartListsBody::Validation(errors),
                    location: None,
                });
            }
        };
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        if self.users.get_user_by_id(user).await?.is_none() {
            return Ok(error(400, "User not found"));
        }
        if let Err(message) = validation::validate_name(Some(&request.name)) {
            tracing::warn!(user_id = %user, error = %message, "SmartLists: validation failed for a user's new playlist");
            return Ok(error(400, message));
        }
        if request.name.trim().is_empty() {
            return Ok(error(400, "Playlist name is required"));
        }
        if request.media_types.is_empty() {
            return Ok(error(400, "At least one media type must be selected"));
        }
        if request.media_types.len() > MAX_MEDIA_TYPES {
            return Ok(error(
                400,
                format!("Cannot select more than {MAX_MEDIA_TYPES} media types"),
            ));
        }
        let user_n = playlists::normalize_uuid(user);
        let mut playlist = SmartPlaylistDto::new(&request.name);
        playlist.common.id = Some(Uuid::new_v4().to_string());
        playlist.common.user_id = Some(user_n.clone());
        playlist.common.media_types.clone_from(&request.media_types);
        playlist.common.expression_sets = Some(request.expression_sets());
        playlist.common.enabled = true;
        playlist.common.date_created = Some(JsonDateTime::from_utc(chrono::Utc::now()));
        playlist.common.max_items = Some(0);
        playlist.common.max_play_time_minutes = Some(0);
        playlist.public = false;
        playlist.all_users = false;
        playlist.user_playlists = Some(vec![UserPlaylistMapping {
            user_id: user_n.clone(),
            jellyfin_playlist_id: None,
        }]);
        if let Err(message) =
            validation::validate_smart_list(Some(&SmartListDto::Playlist(playlist.clone())))
        {
            tracing::warn!(user_id = %user, playlist = %request.name, error = %message, "SmartLists: validation failed for a user's new playlist");
            return Ok(error(400, message));
        }
        let saved = match self.store.save_playlist(playlist) {
            Ok(saved) => saved,
            Err(e) => {
                tracing::error!(error = %e, "SmartLists: error creating user playlist");
                return Ok(error(500, "Failed to create playlist"));
            }
        };
        self.refresh.auto.update_playlist_in_cache(&saved);
        self.enqueue_for(
            SmartListDto::Playlist(saved.clone()),
            RefreshOperation::Create,
            Some(user_n),
        );
        tracing::info!(user_id = %user, playlist = %saved.common.name, "SmartLists: user created smart playlist and enqueued it for refresh");
        Ok(created_reply(
            saved.common.id.as_deref().unwrap_or_default(),
            api_json(&saved)?,
        ))
    }

    /// `GetFields`.
    pub(super) async fn user_fields_reply(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        if let Err(reply) = self.require_user_page_access(caller).await? {
            return Ok(reply);
        }
        Ok(SmartListsReply::ok(fields::available_fields_for_api()))
    }

    /// `GetUserCapabilities`.
    pub(super) async fn user_capabilities_reply(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let collections = self.can_manage_collections(user).await?;
        Ok(SmartListsReply::ok(json!({
            "CanCreatePlaylists": true,
            "CanCreateCollections": collections,
        })))
    }

    /// `RefreshUserLists`: every list of the caller's, queued.
    pub(super) async fn user_refresh_all_reply(
        &self,
        caller: Option<Uuid>,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let user_n = playlists::normalize_uuid(user);
        let (playlists, collections) = self.user_owned_lists(user);
        let total = playlists.len() + collections.len();
        if total == 0 {
            return Ok(SmartListsReply::ok(
                json!({ "message": "No lists found for the current user." }),
            ));
        }
        for playlist in playlists {
            self.enqueue_for(
                SmartListDto::Playlist(playlist),
                RefreshOperation::Refresh,
                Some(user_n.clone()),
            );
        }
        for collection in collections {
            self.enqueue_for(
                SmartListDto::Collection(collection),
                RefreshOperation::Refresh,
                Some(user_n.clone()),
            );
        }
        tracing::info!(queued = total, user_id = %user, "SmartLists: queued a user's lists for refresh");
        Ok(SmartListsReply::ok(json!({
            "message": format!("Queued {total} list(s) for refresh. They will be processed in the background."),
            "queuedCount": total,
        })))
    }

    /// `EnableSmartList`.
    pub(super) async fn user_enable_reply(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let user_n = playlists::normalize_uuid(user);
        let failed = |e: &dyn std::fmt::Display| {
            tracing::error!(list_id = id, error = %e, "SmartLists: error enabling smart list");
            message(500, "Error enabling smart list")
        };
        Ok(match self.owned_list(id, user).await? {
            Err(reply) => reply,
            Ok(Owned::Playlist(mut playlist)) => {
                playlist.common.enabled = true;
                match self.store.save_playlist(playlist) {
                    Ok(saved) => {
                        self.refresh.auto.update_playlist_in_cache(&saved);
                        let name = saved.common.name.clone();
                        self.enqueue_for(
                            SmartListDto::Playlist(saved),
                            RefreshOperation::Refresh,
                            Some(user_n),
                        );
                        tracing::info!(list_id = id, playlist = %name, "SmartLists: enabled smart playlist");
                        message(200, format!("Smart playlist '{name}' has been enabled"))
                    }
                    Err(e) => failed(&e),
                }
            }
            Ok(Owned::Collection(mut collection)) => {
                collection.common.enabled = true;
                match self.store.save_collection(collection) {
                    Ok(saved) => {
                        self.refresh.auto.update_collection_in_cache(&saved);
                        let name = saved.common.name.clone();
                        self.enqueue_for(
                            SmartListDto::Collection(saved),
                            RefreshOperation::Refresh,
                            Some(user_n),
                        );
                        tracing::info!(list_id = id, collection = %name, "SmartLists: enabled smart collection");
                        message(200, format!("Smart collection '{name}' has been enabled"))
                    }
                    Err(e) => failed(&e),
                }
            }
        })
    }

    /// `DisableSmartList`: the Jellyfin lists deleted, then the list saved.
    pub(super) async fn user_disable_reply(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let failed = |e: &dyn std::fmt::Display| {
            tracing::error!(list_id = id, error = %e, "SmartLists: error disabling smart list");
            message(500, "Error disabling smart list")
        };
        Ok(match self.owned_list(id, user).await? {
            Err(reply) => reply,
            Ok(Owned::Playlist(playlist)) => match self.disable_playlist(playlist).await {
                Ok(saved) => {
                    tracing::info!(list_id = id, playlist = %saved.common.name, "SmartLists: disabled smart playlist");
                    message(
                        200,
                        format!("Smart playlist '{}' has been disabled", saved.common.name),
                    )
                }
                Err(e) => failed(&e),
            },
            Ok(Owned::Collection(collection)) => match self.disable_collection(collection).await {
                Ok(saved) => {
                    tracing::info!(list_id = id, collection = %saved.common.name, "SmartLists: disabled smart collection");
                    message(
                        200,
                        format!("Smart collection '{}' has been disabled", saved.common.name),
                    )
                }
                Err(e) => failed(&e),
            },
        })
    }

    /// `RefreshSmartList`.
    pub(super) async fn user_refresh_reply(
        &self,
        caller: Option<Uuid>,
        id: &str,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let user_n = playlists::normalize_uuid(user);
        Ok(match self.owned_list(id, user).await? {
            Err(reply) => reply,
            Ok(Owned::Playlist(playlist)) => {
                let name = playlist.common.name.clone();
                if !playlist.common.enabled {
                    tracing::warn!(user_id = %user, playlist = %name, "SmartLists: a user tried to refresh a disabled playlist");
                    return Ok(message(
                        400,
                        format!(
                            "Cannot refresh disabled playlist '{name}'. Please enable the playlist first."
                        ),
                    ));
                }
                self.enqueue_for(
                    SmartListDto::Playlist(playlist),
                    RefreshOperation::Refresh,
                    Some(user_n),
                );
                message(200, format!("Playlist '{name}' refresh has been queued"))
            }
            Ok(Owned::Collection(collection)) => {
                let name = collection.common.name.clone();
                if !collection.common.enabled {
                    tracing::warn!(user_id = %user, collection = %name, "SmartLists: a user tried to refresh a disabled collection");
                    return Ok(message(
                        400,
                        format!(
                            "Cannot refresh disabled collection '{name}'. Please enable the collection first."
                        ),
                    ));
                }
                self.enqueue_for(
                    SmartListDto::Collection(collection),
                    RefreshOperation::Refresh,
                    Some(user_n),
                );
                message(200, format!("Collection '{name}' refresh has been queued"))
            }
        })
    }

    /// `DeleteSmartList`, serialized against the refresh queue.
    pub(super) async fn user_delete_reply(
        &self,
        caller: Option<Uuid>,
        id: &str,
        delete_jellyfin_list: bool,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let Some(guid) = parse_dotnet_guid(id) else {
            return Ok(message(400, INVALID_ID));
        };
        let _processing = self.refresh.queue.acquire_processing_lock().await;
        let outcome = match self.owned_list(id, user).await? {
            Err(reply) => return Ok(reply),
            Ok(Owned::Playlist(playlist)) => {
                self.delete_playlist(guid, &playlist, delete_jellyfin_list)
                    .await
            }
            Ok(Owned::Collection(mut collection)) => {
                self.delete_collection(guid, &mut collection, delete_jellyfin_list)
                    .await
            }
        };
        Ok(match outcome {
            Ok(()) => SmartListsReply::no_content(),
            Err(e) => {
                tracing::error!(list_id = id, error = %e, "SmartLists: error deleting smart list");
                message(500, "Error deleting smart list")
            }
        })
    }

    /// `UpdateSmartList`: the list keeps its owner, users, file and
    /// creation; a change of `Type` converts it.
    #[allow(clippy::too_many_lines)]
    pub(super) async fn user_update_reply(
        &self,
        caller: Option<Uuid>,
        id: &str,
        body: Value,
    ) -> Result<SmartListsReply, ServiceError> {
        self.ensure_enabled().await?;
        let mut list = match bind_list(body, true) {
            Ok(list) => list,
            Err(reply) => return Ok(reply),
        };
        let user = match self.require_user_page_access(caller).await? {
            Ok(user) => user,
            Err(reply) => return Ok(reply),
        };
        let Some(guid) = parse_dotnet_guid(id) else {
            return Ok(message(400, INVALID_ID));
        };
        list.common_mut().id = Some(id.to_owned());
        list.common_mut().migrate_legacy_fields();
        let user_n = playlists::normalize_uuid(user);
        let failed = |e: &dyn std::fmt::Display| {
            tracing::error!(list_id = id, error = %e, "SmartLists: error updating smart list");
            message(500, "Error updating smart list")
        };
        if let Some(existing) = self.store.get_playlist(guid) {
            if !is_user_in_playlist(&existing, user) {
                return Ok(SmartListsReply::forbid());
            }
            let mut playlist = match list {
                SmartListDto::Collection(collection) => {
                    if !self.can_manage_collections(user).await? {
                        return Ok(message(403, CANNOT_CREATE_COLLECTIONS));
                    }
                    return self
                        .user_convert_to_collection(collection, &existing, id, guid, user)
                        .await;
                }
                SmartListDto::Playlist(playlist) => playlist,
            };
            playlist
                .common
                .file_name
                .clone_from(&existing.common.file_name);
            playlist.all_users = false;
            playlist.common.user_id.clone_from(&existing.common.user_id);
            playlist.user_playlists.clone_from(&existing.user_playlists);
            playlist.common.r#type = SmartListType::Playlist;
            keep_creation(&existing.common, &mut playlist.common);
            if let Err(message) =
                validation::validate_smart_list(Some(&SmartListDto::Playlist(playlist.clone())))
            {
                tracing::warn!(user_id = %user, playlist = %playlist.common.name, error = %message, "SmartLists: validation failed for a user's playlist edit");
                return Ok(error(400, message));
            }
            let saved = match self.store.save_playlist(playlist) {
                Ok(saved) => saved,
                Err(e) => return Ok(failed(&e)),
            };
            self.refresh.auto.update_playlist_in_cache(&saved);
            if saved.common.enabled {
                self.enqueue_for(
                    SmartListDto::Playlist(saved.clone()),
                    RefreshOperation::Refresh,
                    Some(user_n),
                );
            }
            tracing::info!(user_id = %user, playlist = %saved.common.name, "SmartLists: user updated smart playlist");
            return Ok(SmartListsReply::ok(api_json(&saved)?));
        }
        if let Some(existing) = self.store.get_collection(guid) {
            if !owns_collection(&existing, user) {
                return Ok(SmartListsReply::forbid());
            }
            if !self.can_manage_collections(user).await? {
                return Ok(message(403, CANNOT_MANAGE_COLLECTIONS));
            }
            let mut collection = match list {
                SmartListDto::Playlist(playlist) => {
                    return self
                        .user_convert_to_playlist(playlist, existing, id, guid, user)
                        .await;
                }
                SmartListDto::Collection(collection) => collection,
            };
            collection
                .common
                .file_name
                .clone_from(&existing.common.file_name);
            collection
                .common
                .user_id
                .clone_from(&existing.common.user_id);
            collection.common.r#type = SmartListType::Collection;
            keep_creation(&existing.common, &mut collection.common);
            if let Err(message) =
                validation::validate_smart_list(Some(&SmartListDto::Collection(collection.clone())))
            {
                tracing::warn!(user_id = %user, collection = %collection.common.name, error = %message, "SmartLists: validation failed for a user's collection edit");
                return Ok(error(400, message));
            }
            if !equals_ordinal_ignore_case(&existing.common.name, &collection.common.name) {
                let affixes = self.affixes().await;
                let formatted = affixes.format(&collection.common.name);
                if let Some(duplicate) = self.collection_name_conflict(
                    &affixes,
                    &formatted,
                    collection.common.id.as_deref(),
                ) {
                    tracing::warn!(user_id = %user, from = %existing.common.name, to = %collection.common.name, "SmartLists: a user cannot rename a collection - a collection with this name already exists");
                    return Ok(Self::conflict_reply(&affixes, &formatted, &duplicate));
                }
            }
            let saved = match self.store.save_collection(collection) {
                Ok(saved) => saved,
                Err(e) => return Ok(failed(&e)),
            };
            self.refresh.auto.update_collection_in_cache(&saved);
            if saved.common.enabled {
                self.enqueue_for(
                    SmartListDto::Collection(saved.clone()),
                    RefreshOperation::Refresh,
                    Some(user_n),
                );
            }
            tracing::info!(user_id = %user, collection = %saved.common.name, "SmartLists: user updated smart collection");
            return Ok(SmartListsReply::ok(api_json(&saved)?));
        }
        Ok(message(404, LIST_NOT_FOUND))
    }

    /// `ConvertPlaylistToCollectionAsync`: saved as a collection owned by
    /// the caller first, then the playlists deleted (a failure there is
    /// only logged).
    async fn user_convert_to_collection(
        &self,
        mut collection: SmartCollectionDto,
        existing: &SmartPlaylistDto,
        id: &str,
        guid: Uuid,
        user: Uuid,
    ) -> Result<SmartListsReply, ServiceError> {
        tracing::info!(user_id = %user, playlist = %existing.common.name, "SmartLists: user converts a playlist to a collection");
        let user_n = playlists::normalize_uuid(user);
        collection.common.id = Some(id.to_owned());
        collection
            .common
            .file_name
            .clone_from(&existing.common.file_name);
        collection.jellyfin_collection_id = None;
        collection.common.r#type = SmartListType::Collection;
        collection.common.user_id = Some(user_n.clone());
        keep_creation(&existing.common, &mut collection.common);
        if let Err(message) =
            validation::validate_smart_list(Some(&SmartListDto::Collection(collection.clone())))
        {
            tracing::warn!(user_id = %user, collection = %collection.common.name, error = %message, "SmartLists: validation failed for a user's playlist-to-collection conversion");
            return Ok(error(400, message));
        }
        let affixes = self.affixes().await;
        let formatted = affixes.format(&collection.common.name);
        if let Some(duplicate) =
            self.collection_name_conflict(&affixes, &formatted, collection.common.id.as_deref())
        {
            tracing::warn!(user_id = %user, playlist = %existing.common.name, "SmartLists: a user cannot convert a playlist to a collection - a collection with a conflicting name already exists");
            return Ok(Self::conflict_reply(&affixes, &formatted, &duplicate));
        }
        let saved = match self.store.save_collection(collection) {
            Ok(saved) => saved,
            Err(e) => {
                tracing::error!(user_id = %user, error = %e, "SmartLists: failed to save the collection of a playlist-to-collection conversion; the playlist is kept");
                return Ok(error(
                    500,
                    "Failed to save collection. Original playlist was not modified.",
                ));
            }
        };
        self.refresh.auto.update_collection_in_cache(&saved);
        if let Err(e) = self
            .writer
            .delete_all_jellyfin_playlists_for_users(&mut existing.clone())
            .await
        {
            tracing::warn!(user_id = %user, collection = %saved.common.name, error = %e, "SmartLists: failed to delete the old Jellyfin playlists of a converted list; the collection was created");
        }
        self.refresh
            .auto
            .remove_playlist_from_cache(&guid.to_string());
        if saved.common.enabled {
            self.enqueue_for(
                SmartListDto::Collection(saved.clone()),
                RefreshOperation::Refresh,
                Some(user_n),
            );
        }
        tracing::info!(user_id = %user, collection = %saved.common.name, "SmartLists: user converted a playlist to a collection");
        Ok(SmartListsReply::ok(api_json(&saved)?))
    }

    /// `ConvertCollectionToPlaylistAsync`: saved as the caller's playlist
    /// first, then the collection deleted (a failure there is only logged).
    async fn user_convert_to_playlist(
        &self,
        mut playlist: SmartPlaylistDto,
        mut existing: SmartCollectionDto,
        id: &str,
        guid: Uuid,
        user: Uuid,
    ) -> Result<SmartListsReply, ServiceError> {
        tracing::info!(user_id = %user, collection = %existing.common.name, "SmartLists: user converts a collection to a playlist");
        let user_n = playlists::normalize_uuid(user);
        playlist.common.id = Some(id.to_owned());
        playlist
            .common
            .file_name
            .clone_from(&existing.common.file_name);
        playlist.jellyfin_playlist_id = None;
        playlist.common.r#type = SmartListType::Playlist;
        playlist.user_playlists = Some(vec![UserPlaylistMapping {
            user_id: user_n.clone(),
            jellyfin_playlist_id: None,
        }]);
        playlist.common.user_id = Some(user_n.clone());
        keep_creation(&existing.common, &mut playlist.common);
        if let Err(message) =
            validation::validate_smart_list(Some(&SmartListDto::Playlist(playlist.clone())))
        {
            tracing::warn!(user_id = %user, playlist = %playlist.common.name, error = %message, "SmartLists: validation failed for a user's collection-to-playlist conversion");
            return Ok(error(400, message));
        }
        let saved = match self.store.save_playlist(playlist) {
            Ok(saved) => saved,
            Err(e) => {
                tracing::error!(user_id = %user, error = %e, "SmartLists: failed to save the playlist of a collection-to-playlist conversion; the collection is kept");
                return Ok(error(
                    500,
                    "Failed to save playlist. Original collection was not modified.",
                ));
            }
        };
        self.refresh.auto.update_playlist_in_cache(&saved);
        if let Err(e) = self.collections.delete(&mut existing).await {
            tracing::warn!(user_id = %user, playlist = %saved.common.name, error = %e, "SmartLists: failed to delete the old Jellyfin collection of a converted list; the playlist was created");
        }
        self.refresh
            .auto
            .remove_collection_from_cache(&guid.to_string());
        if saved.common.enabled {
            self.enqueue_for(
                SmartListDto::Playlist(saved.clone()),
                RefreshOperation::Refresh,
                Some(user_n),
            );
        }
        tracing::info!(user_id = %user, playlist = %saved.common.name, "SmartLists: user converted a collection to a playlist");
        Ok(SmartListsReply::ok(api_json(&saved)?))
    }
}

/// `CreatedAtAction(nameof(GetSmartList), new { id }, value)`: a `201` with
/// the user route of the list.
fn created_reply(id: &str, value: Value) -> SmartListsReply {
    SmartListsReply {
        status: 201,
        body: SmartListsBody::Json(value),
        location: Some(format!("/Plugins/SmartLists/User/{id}")),
    }
}

#[cfg(test)]
mod tests;
