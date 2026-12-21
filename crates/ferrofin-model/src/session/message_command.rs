//! `MessageCommand` — port of `MediaBrowser.Model.Session.MessageCommand`.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// A command to display a message on a client.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
pub struct MessageCommand {
    /// Gets or sets the message header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,

    /// Gets or sets the message text.
    ///
    /// `[Required(AllowEmptyStrings = false)]` upstream: a missing or `null`
    /// text binds as `""`, so `POST /Sessions/{sessionId}/Message` refuses it
    /// with model validation's `400`, as it refuses a blank one.
    #[serde(default, deserialize_with = "crate::json::value::null_as_default")]
    pub text: String,

    /// Gets or sets the timeout in milliseconds after which the message should
    /// be dismissed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default, deserialize_with = "crate::json::value::nullable")]
    pub timeout_ms: Option<i64>,
}
