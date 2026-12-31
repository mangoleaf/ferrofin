//! `send-message`: a short text on people's devices, which names the plugin.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ferrofin_model::dto::SessionInfoDto;
use ferrofin_model::session::{GeneralCommandType, MessageCommand};
use uuid::Uuid;

use crate::capabilities::{Collaborators, block_on_until, user_row};
use crate::item_links::turns_text;

/// The most messages a plugin sends in a [`WINDOW`]. Documented in the WIT
/// contract, as are the limits below.
pub const MESSAGES_MAX: usize = 30;

/// What [`MESSAGES_MAX`] counts in.
const WINDOW: Duration = Duration::from_secs(60);

/// The most characters of a title.
const TITLE_MAX: usize = 100;

/// The most characters of a text.
const TEXT_MAX: usize = 500;

/// How long a message is shown, in seconds.
const SECONDS: std::ops::RangeInclusive<u32> = 3..=30;

/// When a plugin sent its messages of the last [`WINDOW`]. One for all the
/// instances a plugin goes through, so that a trap does not start it anew.
#[derive(Default)]
pub struct Sent(Mutex<VecDeque<Instant>>);

impl Sent {
    /// Counts a message sent at `now`, unless it is one too many.
    fn count(&self, now: Instant) -> Result<(), String> {
        let mut sent = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        sent.retain(|at| now.saturating_duration_since(*at) < WINDOW);
        if sent.len() >= MESSAGES_MAX {
            return Err(format!("at most {MESSAGES_MAX} messages a minute"));
        }
        sent.push_back(now);
        Ok(())
    }
}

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

/// The message as clients get it. The name is in both parts, as the web client
/// shows only the text, and has to be one that can be read.
fn named(plugin: &str, title: &str, text: &str, seconds: u32) -> Result<MessageCommand, String> {
    let (title, text) = (line(title, TITLE_MAX), line(text, TEXT_MAX));
    if text.trim().is_empty() {
        return Err("a message needs a text".to_owned());
    }
    let plugin = line(plugin, TITLE_MAX);
    // Hangul's four fillers are letters too, and are shown as blanks.
    let seen = |c: char| c.is_alphanumeric() && !"\u{115f}\u{1160}\u{3164}\u{ffa0}".contains(c);
    if !plugin.chars().any(seen) {
        return Err("a plugin whose name has no letter or digit sends no messages".to_owned());
    }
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
/// An empty text, a name that shows nothing, no such user, more than [`MESSAGES_MAX`] messages in a
/// minute, a manager failure, or [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as the
/// guest-visible string.
pub(crate) fn send(
    cx: &Collaborators,
    deadline: Instant,
    sent: &Sent,
    plugin: &str,
    to: Option<Uuid>,
    (title, text, seconds): (&str, &str, u32),
) -> Result<u32, String> {
    let message = named(plugin, title, text, seconds)?;
    if let Some(user) = to {
        user_row(cx, deadline, user)?;
    }
    sent.count(Instant::now())?;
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

    #[test]
    fn a_plugin_sends_so_many_messages_a_minute() {
        let (sent, start) = (Sent::default(), Instant::now());
        for _ in 0..MESSAGES_MAX {
            sent.count(start).unwrap();
        }
        let refusal = sent.count(start + WINDOW / 2).unwrap_err();
        assert_eq!(refusal, "at most 30 messages a minute");
        // A refused one does not count.
        for _ in 0..MESSAGES_MAX {
            sent.count(start + WINDOW).unwrap();
        }
    }
}
