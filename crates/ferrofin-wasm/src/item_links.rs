//! `set-item-links`: the links a plugin puts on item pages. The host checks
//! them, saves them with the plugin's state and fills them in itself
//! ([`PageRuleStore`](ferrofin_traits::page_rules::PageRuleStore)).

use std::path::Path;

use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::page_rules::{ID_SLOT, ItemLink};
use uuid::Uuid;

use crate::bindings::types;
use crate::capabilities::{Collaborators, get_state, hold_files, parse_uuid, set_state_capped};

/// The most links one plugin may have.
const LINKS_MAX: usize = 20;
/// The longest name of a link, and of a provider id, in characters.
const NAME_MAX: usize = 40;
/// The longest template, in bytes.
const TEMPLATE_MAX: usize = 500;
/// The most item kinds one link may name: more than there are.
const KINDS_MAX: usize = 100;

/// Where the links are kept in the plugin's state (host-reserved).
const ITEM_LINKS_KEY: &str = "host:item-links";

/// Executes `set-item-links`: all of `links` replace what the plugin had, or
/// none does.
///
/// # Errors
/// A link that is refused, an uninstalled plugin, or a failure to save.
pub(crate) fn set_item_links(
    cx: &Collaborators,
    plugin_id: &str,
    state_path: Option<&Path>,
    total_cap: usize,
    links: Vec<types::ItemLink>,
) -> Result<(), String> {
    if links.len() > LINKS_MAX {
        return Err(format!("at most {LINKS_MAX} links per plugin"));
    }
    let links = links
        .into_iter()
        .zip(1..)
        .map(|(link, number)| checked(link).map_err(|why| format!("link {number}: {why}")))
        .collect::<Result<Vec<_>, _>>()?;
    let id = parse_uuid("plugin id", plugin_id)?;
    let saved = serde_json::to_vec(&links).map_err(|e| format!("serialize links: {e}"))?;
    let _hold = hold_files(cx.plugins.as_ref(), plugin_id)?;
    set_state_capped(state_path, ITEM_LINKS_KEY, Some(saved), total_cap)?;
    cx.page_rules.set_item_links(id, links);
    Ok(())
}

/// The links saved for a plugin, for the start of the server.
pub(crate) fn saved_links(plugin: &str, plugin_id: Uuid, state_path: &Path) -> Vec<ItemLink> {
    let Some(saved) = get_state(Some(state_path), ITEM_LINKS_KEY) else {
        return Vec::new();
    };
    serde_json::from_slice(&saved).unwrap_or_else(|error| {
        tracing::warn!(
            plugin,
            %plugin_id,
            %error,
            "could not read the plugin's saved item links; it has none until it sets them again"
        );
        Vec::new()
    })
}

/// `link` as it is kept, or why it is refused.
fn checked(link: types::ItemLink) -> Result<ItemLink, String> {
    let name = checked_name("name", &link.name)?;
    let provider = checked_name("provider", &link.provider)?;
    if link.item_kinds.len() > KINDS_MAX {
        return Err(format!("at most {KINDS_MAX} item kinds"));
    }
    let mut item_kinds: Vec<BaseItemKind> = Vec::new();
    for kind in link.item_kinds {
        let kind = serde_json::from_value(serde_json::Value::String(kind))
            .map_err(|_| "an item kind is unknown".to_owned())?;
        if !item_kinds.contains(&kind) {
            item_kinds.push(kind);
        }
    }
    check_template(&link.template)?;
    Ok(ItemLink {
        name,
        item_kinds,
        provider,
        template: link.template,
    })
}

/// A name as clients may show it, without the spaces around it.
fn checked_name(what: &str, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(format!("the {what} is empty"));
    }
    if name.chars().count() > NAME_MAX {
        return Err(format!("the {what} exceeds {NAME_MAX} characters"));
    }
    if name
        .chars()
        .any(|c| c.is_control() || turns_text(c) || "<>\"".contains(c))
    {
        return Err(format!("the {what} contains control characters or markup"));
    }
    Ok(name.to_owned())
}

/// Whether `c` changes the order the text around it is shown in (Unicode's
/// `Bidi_Control`).
pub(crate) fn turns_text(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Checks that `template` is an `https` address on one host, whatever id goes
/// into it, and safe in a client that puts it into a page as it is.
fn check_template(template: &str) -> Result<(), String> {
    if template.len() > TEMPLATE_MAX {
        return Err(format!("the template exceeds {TEMPLATE_MAX} bytes"));
    }
    let Some(rest) = template.strip_prefix("https://") else {
        return Err("the template does not start with https://".to_owned());
    };
    if !template
        .chars()
        .all(|c| c.is_ascii_graphic() && !"<>\"'`\\".contains(c))
    {
        return Err("the template contains spaces, markup or characters to escape".to_owned());
    }
    let (host, after) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    // Only what a host is written with: no user name, and no `&#46;`, which a
    // client that puts the address into a page as it is would read as a dot.
    let in_a_host = |c: char| c.is_ascii_alphanumeric() || "-._:[]".contains(c);
    if host.is_empty() || !host.chars().all(in_a_host) {
        return Err("the template needs a fixed host, without a user name".to_owned());
    }
    // Once: an address that repeats a long id would weigh on every page.
    if after.matches(ID_SLOT).count() != 1 || after.replace(ID_SLOT, "").contains(['{', '}']) {
        return Err(format!(
            "the template needs {ID_SLOT} once, and no other braces"
        ));
    }
    reqwest::Url::parse(&template.replace(ID_SLOT, "0"))
        .map(drop)
        .map_err(|e| format!("the template is no address: {e}"))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn link(name: &str, template: &str) -> types::ItemLink {
        types::ItemLink {
            name: name.to_owned(),
            item_kinds: vec!["Movie".to_owned(), "Movie".to_owned()],
            provider: "HelloDb".to_owned(),
            template: template.to_owned(),
        }
    }

    #[rstest]
    #[case("https://example.org/movies/{id}")]
    #[case("https://example.org:8443/?id={id}&x=1#top")]
    #[case("https://api.simkl.com/redirect?to=Simkl&client_id=1&imdb={id}")]
    #[case("https://192.0.2.1?{id}")]
    #[case("https://[2001:db8::1]/{id}")]
    fn a_template_on_a_fixed_https_host_is_kept(#[case] template: &str) {
        let kept = checked(link(" Hello ", template)).expect(template);
        assert_eq!(kept.name, "Hello");
        assert_eq!(kept.item_kinds, [BaseItemKind::Movie]);
        assert_eq!(kept.template, template);
    }

    #[rstest]
    #[case("http://example.org/{id}", "https://")]
    #[case("javascript:alert({id})", "https://")]
    #[case(" https://example.org/{id}", "https://")]
    #[case("//example.org/{id}", "https://")]
    #[case("https://{id}.example.org/", "fixed host")]
    #[case("https://{id}/", "fixed host")]
    #[case("https://example.org{id}", "fixed host")]
    #[case("https://example.org:{id}/", "fixed host")]
    #[case("https:///example.org/{id}", "fixed host")]
    #[case("https://themoviedb.org@example.org/{id}", "fixed host")]
    #[case("https://example.org\\@evil.example/{id}", "markup")]
    #[case("https://example.org/{id}\" onclick=\"x", "markup")]
    #[case("https://example.org/{id}<script>", "markup")]
    #[case("https://example.org/\n{id}", "markup")]
    #[case("https://example.org/movies", "needs {id}")]
    #[case("https://example.org/{id}/{name}", "no other braces")]
    #[case("https://example.org/{id}/{id}", "{id} once")]
    #[case("https://themoviedb.org&#64;example.org/{id}", "fixed host")]
    #[case("https://example&#46;{id}", "fixed host")]
    #[case("https://exa%6dple.org/{id}", "fixed host")]
    #[case("https://[example.org/{id}", "no address")]
    #[case("https://example.org:99999/{id}", "no address")]
    fn any_other_template_is_refused(#[case] template: &str, #[case] why: &str) {
        let refused = checked(link("Hello", template)).expect_err(template);
        assert!(refused.contains(why), "{template}: {refused}");
    }

    #[rstest]
    #[case("", "empty")]
    #[case("  ", "empty")]
    #[case("a\u{1b}b", "control")]
    #[case("a\u{202e}b", "control")]
    #[case("<b>Hello</b>", "markup")]
    #[case(&"x".repeat(NAME_MAX + 1), "exceeds")]
    fn a_name_that_cannot_be_shown_is_refused(#[case] name: &str, #[case] why: &str) {
        for link in [
            link(name, "https://example.org/{id}"),
            types::ItemLink {
                provider: name.to_owned(),
                ..link("Hello", "https://example.org/{id}")
            },
        ] {
            let refused = checked(link).expect_err(name);
            assert!(refused.contains(why), "{name}: {refused}");
        }
        // Characters, not bytes.
        let accents = link(&"é".repeat(NAME_MAX), "https://example.org/{id}");
        assert!(checked(accents).is_ok());
    }

    #[test]
    fn a_saved_list_that_cannot_be_read_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.state.json");
        for saved in ["[{}]", "not JSON"] {
            let saved = Some(saved.as_bytes().to_vec());
            set_state_capped(Some(&path), ITEM_LINKS_KEY, saved, 1024).unwrap();
            assert_eq!(saved_links("p", Uuid::nil(), &path), []);
        }
    }

    #[test]
    fn long_templates_and_unknown_kinds_are_refused() {
        let long = format!("https://example.org/{}{ID_SLOT}", "x".repeat(TEMPLATE_MAX));
        assert!(
            checked(link("Hello", &long))
                .unwrap_err()
                .contains("exceeds")
        );
        let unknown = types::ItemLink {
            item_kinds: vec!["Film".to_owned()],
            ..link("Hello", "https://example.org/{id}")
        };
        assert!(checked(unknown).unwrap_err().contains("unknown"));
        let many = types::ItemLink {
            item_kinds: vec!["Movie".to_owned(); KINDS_MAX + 1],
            ..link("Hello", "https://example.org/{id}")
        };
        assert!(checked(many).unwrap_err().contains("at most"));
    }
}
