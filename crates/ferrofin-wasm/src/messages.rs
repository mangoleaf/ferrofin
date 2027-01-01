//! What a plugin tells people, which names it: `send-message`, a short text on
//! their devices, and `log-activity`, a line in the server's activity log.

use std::time::Instant;

use ferrofin_model::dto::SessionInfoDto;
use ferrofin_model::session::{GeneralCommandType, MessageCommand};
use ferrofin_traits::activity::ActivityLogCreate;
use uuid::Uuid;

use crate::capabilities::{Collaborators, block_on_until, user_row};
use crate::item_links::turns_text;
use crate::rates::Rates;

/// The most characters of a title. Documented in the WIT contract, as are the
/// limits below.
const TITLE_MAX: usize = 100;

/// The most characters of a text.
const TEXT_MAX: usize = 500;

/// How long a message is shown, in seconds.
const SECONDS: std::ops::RangeInclusive<u32> = 3..=30;

/// The first `max` characters of `text` on one line, without those that turn
/// the direction of what is around them.
fn line(text: &str, max: usize) -> String {
    let flat = |c: char| {
        if c.is_control() || c.is_whitespace() {
            ' '
        } else {
            c
        }
    };
    let text = text.trim().chars().filter(|c| !turns_text(*c));
    text.map(flat).take(max).collect::<String>()
}

/// The name of the plugin called `plugin` as people are shown it: one that can
/// be read.
fn shown(plugin: &str) -> Result<String, String> {
    let plugin = line(plugin, TITLE_MAX);
    // Hangul's four fillers are letters too, and are shown as blanks.
    let seen = |c: char| c.is_alphanumeric() && !"\u{115f}\u{1160}\u{3164}\u{ffa0}".contains(c);
    if !plugin.chars().any(seen) {
        return Err("a plugin whose name has no letter or digit tells people nothing".to_owned());
    }
    Ok(plugin)
}

/// The message as clients get it. The name is in both parts, as the web client
/// shows only the text.
fn named(plugin: &str, title: &str, text: &str, seconds: u32) -> Result<MessageCommand, String> {
    let (title, text) = (line(title, TITLE_MAX), line(text, TEXT_MAX));
    if text.trim().is_empty() {
        return Err("a message needs a text".to_owned());
    }
    let plugin = shown(plugin)?;
    let header = if title.trim().is_empty() {
        plugin.clone()
    } else {
        format!("{plugin}: {title}")
    };
    let seconds = seconds.clamp(*SECONDS.start(), *SECONDS.end());
    Ok(MessageCommand {
        header: Some(header),
        text: format!("{plugin}: {text}"),
        timeout_ms: Some(i64::from(seconds) * 1000),
    })
}

/// Whether `session` is a connected client that shows messages, signed in by
/// the user `to`, or, without one, playing something.
fn takes(session: &SessionInfoDto, to: Option<Uuid>) -> bool {
    let meant = match to {
        Some(user) => session.user_id == user,
        None => session.now_playing_item.is_some(),
    };
    meant
        && session.supports_remote_control
        && session
            .supported_commands
            .contains(&GeneralCommandType::DisplayMessage)
}

/// Executes `send-message` for the plugin called `plugin`: to the clients of
/// the user `to`, or to all that play something. Answers how many took it.
///
/// # Errors
/// An empty text, a name that shows nothing, no such user, one message too many
/// for the minute, a manager failure, or [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as the
/// guest-visible string.
pub(crate) fn send(
    cx: &Collaborators,
    deadline: Instant,
    rates: &Rates,
    plugin: &str,
    to: Option<Uuid>,
    (title, text, seconds): (&str, &str, u32),
) -> Result<u32, String> {
    let message = named(plugin, title, text, seconds)?;
    if let Some(user) = to {
        user_row(cx, deadline, user)?;
    }
    rates.message()?;
    let devices = block_on_until(cx, deadline, async {
        let sessions = cx
            .sessions
            .get_sessions(Uuid::nil(), None, None, None, true)
            .await?;
        let mut devices = 0;
        for session in sessions.iter().filter(|session| takes(session, to)) {
            let id = session.id.as_deref().unwrap_or_default();
            // One that left in the meantime is one fewer.
            if (cx.sessions.send_message_command("", id, &message).await).is_ok() {
                devices += 1;
            }
        }
        Ok::<u32, ferrofin_traits::error::ServiceError>(devices)
    })?
    .map_err(|e| format!("session read failed: {e}"))?;
    tracing::debug!(plugin, user_id = ?to, devices, "wasm plugin sent a message");
    Ok(devices)
}

/// Executes `log-activity` for the plugin called `plugin`.
///
/// # Errors
/// An empty name, a plugin name that shows nothing, one entry too many for the
/// hour, a manager failure, or [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as the
/// guest-visible string.
pub(crate) fn log_activity(
    cx: &Collaborators,
    deadline: Instant,
    rates: &Rates,
    plugin: &str,
    (name, text): (&str, &str),
) -> Result<(), String> {
    let (name, text) = (line(name, TITLE_MAX), line(text, TEXT_MAX));
    if name.trim().is_empty() {
        return Err("an activity entry needs a name".to_owned());
    }
    let entry = ActivityLogCreate {
        name: format!("{}: {name}", shown(plugin)?),
        type_: "Plugin".to_owned(),
        short_overview: Some(text).filter(|text| !text.trim().is_empty()),
        ..ActivityLogCreate::default()
    };
    rates.activity()?;
    block_on_until(cx, deadline, cx.activity.create_entry(entry))?
        .map_err(|e| format!("activity write failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_names_its_plugin_on_one_line() {
        let sent = named(
            "Sync",
            " Done\nServer: ",
            "\u{202e}a\tb\u{2028}<b>c</b>\0",
            5,
        )
        .unwrap();
        assert_eq!(sent.header.as_deref(), Some("Sync: Done Server:"));
        assert_eq!(sent.text, "Sync: a b <b>c</b> ");
        assert_eq!(sent.timeout_ms, Some(5_000));

        let long = "é".repeat(TEXT_MAX + 1);
        let sent = named("Sync", &long, &long, 0).unwrap();
        assert_eq!(sent.header.unwrap().chars().count(), 6 + TITLE_MAX);
        assert_eq!(sent.text.chars().count(), 6 + TEXT_MAX);
        assert_eq!(sent.timeout_ms, Some(3_000));

        let sent = named("Sync", "\r\n", "x", u32::MAX).unwrap();
        assert_eq!(sent.header.as_deref(), Some("Sync"));
        assert_eq!(sent.timeout_ms, Some(30_000));
        for empty in ["", " \n", "\u{200f}\0"] {
            named("Sync", "Title", empty, 5).unwrap_err();
        }
        // Names that would not show who sends it.
        for unseen in ["\u{202e}", "\u{200b}\u{3164}", " : "] {
            named(unseen, "Title", "text", 5).unwrap_err();
        }
    }
}
