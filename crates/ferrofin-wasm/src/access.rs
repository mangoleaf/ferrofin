//! Who a guest call acts for, what the plugin declared it needs, and the one
//! gate between the two and the library.
//!
//! Every host function that takes an item or a user starts at
//! [`HostState::access`], whichever contract version the plugin was built
//! for, so a plugin that forgets to check who is asking, or leaves it out on
//! purpose, still answers a web request with nothing its caller may not see,
//! and does nothing it did not declare.

use std::collections::BTreeSet;

use std::sync::Arc;

use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::users::UserPolicy;
use uuid::Uuid;

use crate::bindings::types::{ItemScope, PluginRequest};
use crate::bindings::{HostState, guest_log_text};
use crate::capabilities::{
    COLLECTION_IDS_MAX, Collaborators, block_on_until, parse_uuid, user_row, viewer,
};

/// Who a guest call acts for. The runtime sets it before each call and
/// clears it after; the guest can neither read nor change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Caller {
    /// Nobody: an anonymous web request, or no call at all (the plugin is
    /// loading, or between two calls). Reaches no item and no user.
    #[default]
    Nobody,
    /// A web request by this user, who is not an administrator.
    User(Uuid),
    /// A web request by an administrator, or by an API key, which is no user:
    /// any user, and the whole server.
    Administrator(Option<Uuid>),
    /// The server itself: a task, an event, a scan, a metadata lookup.
    Background,
}

impl Caller {
    /// Who sent `request`, as the server resolved it.
    #[must_use]
    pub fn of(request: &PluginRequest) -> Self {
        if !request.is_authenticated {
            return Self::Nobody;
        }
        let user = request.user_id.as_deref();
        let user = user.and_then(|id| Uuid::parse_str(id).ok());
        if request.is_admin {
            return Self::Administrator(user);
        }
        user.map_or(Self::Nobody, Self::User)
    }
}

/// A kind of access a plugin declares (`declared-access` in the contract,
/// which says what each one opens).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    /// The whole library, and any user's view of it, while no user is asking.
    LibraryBackground,
    /// Who has an account, and who signs in.
    Users,
    /// What is playing, and the sessions that play it.
    NowPlaying,
    /// Marking items played, liked, favourite or partly watched, and when.
    WatchStateWrite,
    /// Messages on people's devices.
    Messages,
    /// Collections and playlists the plugin made, and tags it added.
    OwnLists,
    /// Links on item pages.
    PageRules,
    /// Changing the web client's files.
    WebScripts,
    /// The audio, pictures and subtitles in the media, and adding to them.
    MediaContent,
}

/// The access a plugin has.
pub type Groups = BTreeSet<Group>;

// The log shows a plugin's groups under the names the contract and docs use.
impl std::fmt::Debug for Group {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl Group {
    /// Every group.
    pub const ALL: [Self; 9] = [
        Self::LibraryBackground,
        Self::Users,
        Self::NowPlaying,
        Self::WatchStateWrite,
        Self::Messages,
        Self::OwnLists,
        Self::PageRules,
        Self::WebScripts,
        Self::MediaContent,
    ];

    /// The name the contract gives the group.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::LibraryBackground => "library-background",
            Self::Users => "users",
            Self::NowPlaying => "now-playing",
            Self::WatchStateWrite => "watch-state-write",
            Self::Messages => "messages",
            Self::OwnLists => "own-lists",
            Self::PageRules => "page-rules",
            Self::WebScripts => "web-scripts",
            Self::MediaContent => "media-content",
        }
    }

    /// The group behind a host function, an export in use, or a forwarded
    /// event: the one table that says what needs declaring. `None` for what
    /// every plugin may use.
    #[must_use]
    pub fn behind(name: &str) -> Option<Self> {
        Some(match name {
            // `metadata-lookup` only for a plugin that is no named provider: it
            // is asked about every scanned item.
            "query-items" | "next-up" | "item-details" | "media-info" | "item-segments"
            | "item-lyrics" | "item-containers" | "container-items" | "similar-items"
            | "libraries" | "refresh-item" | "log-activity" | "scan-targets"
            | "metadata-lookup" | "LibraryChanged" => Self::LibraryBackground,
            "users"
            | "AuthenticationSucceeded"
            | "AuthenticationFailed"
            | "UserCreated"
            | "UserUpdated"
            | "UserDeleted"
            | "UserPasswordChanged"
            | "UserLockedOut"
            | "UserDataSaved" => Self::Users,
            "now-playing" | "PlaybackStart" | "PlaybackProgress" | "PlaybackStopped"
            | "SessionStarted" | "SessionEnded" => Self::NowPlaying,
            "set-user-data" => Self::WatchStateWrite,
            "send-message" => Self::Messages,
            "create-collection"
            | "update-collection"
            | "update-own-collection"
            | "create-playlist"
            | "update-playlist"
            | "delete-own-list"
            | "set-own-tags" => Self::OwnLists,
            "set-item-links" | "set-hidden-details" | "set-badges" => Self::PageRules,
            "web-transforms" => Self::WebScripts,
            "extract-audio"
            | "extract-frames"
            | "extract-subtitle-track"
            | "item-image"
            | "write-lyrics"
            | "write-subtitles"
            | "write-media-segments" => Self::MediaContent,
            _ => return None,
        })
    }
}

/// Reads the names a plugin declares.
///
/// # Errors
/// Names the first one that is no group, so a typo is found when the plugin
/// is installed and not when a call is refused.
pub(crate) fn declared(names: &[String]) -> Result<Groups, String> {
    names
        .iter()
        .map(|name| {
            Group::ALL
                .into_iter()
                .find(|group| group.name() == name)
                .ok_or_else(|| {
                    let known = Group::ALL.map(Group::name).join(", ");
                    let name = guest_log_text(name);
                    format!("declared-access names {name:?}, which is none of: {known}")
                })
        })
        .collect()
}

/// Why `used` is refused to a plugin that did not declare `group`.
pub(crate) fn undeclared(used: &str, group: Group) -> String {
    format!(
        "{used} needs the access group `{}`, which this plugin does not declare",
        group.name()
    )
}

/// The managers behind the capabilities, with what the current guest call may
/// reach through them.
pub(crate) struct Access<'a> {
    /// The managers. Check the item, the user or the permission first.
    pub cx: &'a Collaborators,
    /// When the guest call must be over.
    pub deadline: std::time::Instant,
    /// The one user the call is held to, `None` when it may reach everything.
    user: Option<Uuid>,
    /// Whether nobody asks: a task, an event, a scan or a metadata lookup.
    background: bool,
}

/// A view of the library, as the current guest call may have it.
pub(crate) struct View<'a> {
    /// The managers behind the capabilities.
    pub cx: &'a Collaborators,
    /// When the guest call must be over.
    pub deadline: std::time::Instant,
    /// Whose view it is, `None` for the server's own.
    pub user: Option<Arc<UserEntity>>,
    /// Whether it has the playlists not open to every user, those the user may
    /// open. Not while nobody asks: a user named by a task did not.
    pub private_playlists: bool,
}

impl HostState {
    /// The library as the current call may reach it, for the host function
    /// named `function`.
    ///
    /// # Errors
    /// While the plugin loads, without the access group the function needs,
    /// and in a call that acts for nobody.
    pub(crate) fn access(&self, function: &str) -> Result<Access<'_>, String> {
        let cx = self
            .collaborators
            .get()
            .ok_or_else(|| format!("{function} is not available during plugin load"))?;
        // A function missing from the table is refused, not let through.
        let group = Group::behind(function)
            .ok_or_else(|| format!("{function} belongs to no access group"))?;
        // In a web request the caller is the limit on what a plugin reads: it
        // tells the plugin nothing the caller could not.
        let needed = group != Group::LibraryBackground || self.caller == Caller::Background;
        if needed && !self.groups.contains(&group) {
            tracing::debug!(
                plugin = self.plugin_name,
                plugin_id = self.plugin_id,
                function,
                ?group,
                "refused a wasm plugin's call outside its declared access"
            );
            return Err(undeclared(function, group));
        }
        let user = match self.caller {
            Caller::Nobody => return Err(format!("{function} needs a signed-in user")),
            Caller::User(id) => Some(id),
            Caller::Administrator(_) | Caller::Background => None,
        };
        Ok(Access {
            cx,
            deadline: self.call_deadline,
            user,
            background: self.caller == Caller::Background,
        })
    }
}

impl<'a> Access<'a> {
    /// The view of the library that is `asked` for.
    pub fn view(&self, asked: ItemScope) -> Result<View<'a>, String> {
        let user = viewer(self.cx, self.deadline, &self.scope(asked)?)?;
        Ok(View {
            cx: self.cx,
            deadline: self.deadline,
            private_playlists: user.is_some() && !self.background,
            user,
        })
    }
}

impl Access<'_> {
    /// The user this call is held to, for a function that may leave it out.
    pub fn own_user(&self) -> Option<String> {
        self.user.map(|id| id.to_string())
    }

    /// Whose view of the library `asked` is in this call: a user's web request
    /// has no view but that user's.
    pub fn scope(&self, asked: ItemScope) -> Result<ItemScope, String> {
        match asked {
            ItemScope::User(named) => self.check_user(&named).map(|()| ItemScope::User(named)),
            ItemScope::Server => Ok(self.own_user().map_or(ItemScope::Server, ItemScope::User)),
        }
    }

    /// Checks that the call may act for the user `named`.
    pub fn check_user(&self, named: &str) -> Result<(), String> {
        match self.user {
            Some(own) if parse_uuid("user-id", named)? != own => {
                Err("a web request acts only for the user who made it".to_owned())
            }
            _ => Ok(()),
        }
    }

    /// Checks that the call may open every item of `ids`. One it may not open
    /// answers as one that does not exist.
    pub fn check_items(&self, ids: &[String]) -> Result<(), String> {
        let Some(user) = self.user else {
            return Ok(());
        };
        if ids.len() > COLLECTION_IDS_MAX {
            return Err(format!("at most {COLLECTION_IDS_MAX} items per call"));
        }
        self.check_items_of(user, ids)
    }

    /// Checks that `user` may open every item of `ids`, whoever the call acts
    /// for. One they may not open answers as one that does not exist.
    pub fn check_items_of(&self, user: Uuid, ids: &[String]) -> Result<(), String> {
        let ids = ids
            .iter()
            .map(|id| parse_uuid("item-id", id))
            .collect::<Result<Vec<_>, _>>()?;
        let user = self.user_row(user)?;
        let visible = self.cx.library.get_visible_item_ids(&ids, &user);
        let visible = block_on_until(self.cx, self.deadline, visible)?
            .map_err(|e| format!("item lookup failed: {e}"))?;
        match ids.iter().find(|id| !visible.contains(id)) {
            Some(id) => Err(format!("no such library item {id}")),
            None => Ok(()),
        }
    }

    /// Checks that no user is asking who is not an administrator, for `what`
    /// the HTTP API lets only an administrator do.
    pub fn check_administrator(&self, what: &str) -> Result<(), String> {
        match self.user {
            Some(_) => Err(format!("the user may not {what}")),
            None => Ok(()),
        }
    }

    /// Checks that the user behind a web request could do `what` over the
    /// HTTP API, by the policy field that guards it there.
    pub fn check_permission(
        &self,
        what: &str,
        held: fn(&UserPolicy) -> bool,
    ) -> Result<(), String> {
        let Some(user) = self.user else {
            return Ok(());
        };
        let user = self.user_row(user)?;
        let dto = block_on_until(
            self.cx,
            self.deadline,
            self.cx.users.get_user_dto(&user, None),
        )?
        .map_err(|e| format!("user lookup failed: {e}"))?;
        if dto.policy.as_ref().is_some_and(held) {
            Ok(())
        } else {
            Err(format!("the user may not {what}"))
        }
    }

    fn user_row(&self, id: Uuid) -> Result<UserEntity, String> {
        user_row(self.cx, self.deadline, id)
    }
}
