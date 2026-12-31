//! Who a guest call acts for, and the one gate between that caller and the
//! library.
//!
//! Every host function that takes an item or a user starts at
//! [`HostState::access`], whichever contract version the plugin was built
//! for, so a plugin that forgets to check who is asking, or leaves it out on
//! purpose, still answers a web request with nothing its caller may not see.

use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::users::UserPolicy;
use uuid::Uuid;

use crate::bindings::HostState;
use crate::bindings::types::PluginRequest;
use crate::capabilities::{COLLECTION_IDS_MAX, Collaborators, block_on_until, parse_uuid};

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
    /// A web request by an administrator or an API key: any user, and the
    /// whole server.
    Administrator,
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
        if request.is_admin {
            return Self::Administrator;
        }
        request
            .user_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .map_or(Self::Nobody, Self::User)
    }
}

/// The managers behind the capabilities, with what the current guest call may
/// reach through them.
pub(crate) struct Access<'a> {
    /// The managers. Check the item, the user or the permission first.
    pub cx: &'a Collaborators,
    deadline: std::time::Instant,
    /// The one user the call is held to, `None` when it may reach everything.
    user: Option<Uuid>,
}

impl HostState {
    /// The library as the current call may reach it, for the host function
    /// named `function`.
    ///
    /// # Errors
    /// While the plugin loads, and in a call that acts for nobody.
    pub(crate) fn access(&self, function: &str) -> Result<Access<'_>, String> {
        let cx = self
            .collaborators
            .get()
            .ok_or_else(|| format!("{function} is not available during plugin load"))?;
        let user = match self.caller {
            Caller::Nobody => return Err(format!("{function} needs a signed-in user")),
            Caller::User(id) => Some(id),
            Caller::Administrator | Caller::Background => None,
        };
        Ok(Access {
            cx,
            deadline: self.call_deadline,
            user,
        })
    }
}

impl Access<'_> {
    /// The user this call is held to, for a function that may leave it out.
    pub fn own_user(&self) -> Option<String> {
        self.user.map(|id| id.to_string())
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
        block_on_until(self.cx, self.deadline, self.cx.users.get_user_by_id(id))?
            .map_err(|e| format!("user lookup failed: {e}"))?
            .ok_or_else(|| format!("no such user {id}"))
    }
}
