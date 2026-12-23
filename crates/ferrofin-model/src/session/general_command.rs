//! `GeneralCommand` — port of `MediaBrowser.Model.Session.GeneralCommand`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::GeneralCommandType;

/// A general remote-control command issued to a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "PascalCase")]
pub struct GeneralCommand {
    /// Gets or sets the command name.
    ///
    /// A plain C# enum property: a body without it binds `MoveUp` (0).
    #[serde(default)]
    pub name: GeneralCommandType,

    /// Gets or sets the controlling user identifier.
    ///
    /// Optional on the wire: clients (and Jellyfin) omit it — the server fills it from
    /// the caller's session — so it defaults to the nil GUID when absent.
    #[serde(default)]
    #[schema(value_type = String, format = "uuid")]
    #[serde(with = "crate::json::guid")]
    pub controlling_user_id: Uuid,

    /// Gets the command arguments.
    ///
    /// A `null` map binds empty (the `[JsonConstructor]`'s `arguments ?? new()`),
    /// and a `null` value is kept and written back as `null`, as
    /// System.Text.Json binds it to the map's `string`.
    #[serde(default, deserialize_with = "crate::json::value::null_as_default")]
    pub arguments: HashMap<String, Option<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_without_controlling_user_or_arguments() {
        // A client body carrying only Name — Jellyfin accepts this; the server fills
        // ControllingUserId from the caller's session and Arguments defaults to empty.
        let cmd: GeneralCommand = serde_json::from_str(r#"{"Name":"DisplayMessage"}"#).unwrap();
        assert_eq!(cmd.name, GeneralCommandType::DisplayMessage);
        assert_eq!(cmd.controlling_user_id, Uuid::nil());
        assert!(cmd.arguments.is_empty());
    }

    #[test]
    fn a_null_argument_value_round_trips_as_null() {
        let cmd: GeneralCommand =
            serde_json::from_str(r#"{"Name":"DisplayMessage","Arguments":{"Header":null}}"#)
                .unwrap();
        assert_eq!(cmd.arguments.get("Header"), Some(&None));
        let written = serde_json::to_value(&cmd).unwrap();
        assert_eq!(written["Arguments"], serde_json::json!({ "Header": null }));
    }
}
