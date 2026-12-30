//! Who may open a plugin's own pages: the `web-access` rules, checked before
//! the plugin runs.

use crate::bindings::guest_log_text;
use crate::bindings::types::{PageAccess, WebAccessRule};

/// The most rules a plugin may declare.
const RULES_MAX: usize = 64;

/// A rule's path, split into segments, and who may open what is under it.
type Rule = (Vec<String>, PageAccess);

/// A plugin's page rules, checked and split into path segments.
#[derive(Debug, Default)]
pub struct PageRules {
    rules: Vec<Rule>,
    /// The same with the case of their paths folded.
    folded: Vec<Rule>,
}

impl PageRules {
    /// Reads the rules a plugin declares.
    ///
    /// # Errors
    /// What is wrong with a rule that could never match as written, or that
    /// there are too many.
    pub fn new(declared: &[WebAccessRule]) -> Result<Self, String> {
        if declared.len() > RULES_MAX {
            return Err(format!("web-access has more than {RULES_MAX} rules"));
        }
        let split = |path: &str, access| {
            let segments = plain_segments(path).ok_or_else(|| {
                format!(
                    "web-access path {:?} must start with `/` and be written plainly",
                    guest_log_text(path)
                )
            })?;
            Ok((segments.into_iter().map(str::to_owned).collect(), access))
        };
        Ok(Self {
            rules: declared
                .iter()
                .map(|rule| split(&rule.path_prefix, rule.access))
                .collect::<Result<_, String>>()?,
            folded: declared
                .iter()
                .map(|rule| split(&fold_case(&rule.path_prefix), rule.access))
                .collect::<Result<_, String>>()?,
        })
    }

    /// Who may open `path`, which the server has percent-decoded once.
    ///
    /// The plugin gets the path as it came and may read it its own way. So a
    /// path that is not plain, which two routers could take for two pages, is
    /// held to the strictest rule there is, and a plain one to the stricter of
    /// its own case and any.
    #[must_use]
    pub fn required(&self, path: &str) -> PageAccess {
        let folded = fold_case(path);
        match (plain_segments(path), plain_segments(&folded)) {
            (Some(path), Some(folded)) => stricter(
                longest_match(&self.rules, &path),
                longest_match(&self.folded, &folded),
            ),
            _ => self
                .rules
                .iter()
                .fold(PageAccess::Anonymous, |all, (_, rule)| stricter(all, *rule)),
        }
    }
}

/// `path` with its case folded. By way of upper case, because `ſ` and `ı` meet
/// `s` and `i` only there.
fn fold_case(path: &str) -> String {
    path.to_uppercase().to_lowercase()
}

/// The access of the longest rule `path` is under, the stricter of two equal
/// ones.
fn longest_match(rules: &[Rule], path: &[&str]) -> PageAccess {
    rules
        .iter()
        .filter(|(prefix, _)| {
            prefix.len() <= path.len() && prefix.iter().zip(path).all(|(a, b)| a == b)
        })
        .max_by_key(|(prefix, access)| (prefix.len(), *access as u8))
        .map_or(PageAccess::Anonymous, |(_, access)| *access)
}

/// The stricter of two answers. The contract lists them loosest first.
fn stricter(a: PageAccess, b: PageAccess) -> PageAccess {
    if b as u8 > a as u8 { b } else { a }
}

/// The segments of `path`, `None` when it is not plain: when a URL parser or a
/// router could resolve, decode, cut or trim it to another one.
fn plain_segments(path: &str) -> Option<Vec<&str>> {
    let path = path.strip_prefix('/')?;
    if path.is_empty() {
        return Some(Vec::new());
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let plain = |segment: &str| {
        !matches!(segment, "" | "." | "..")
            && segment.trim() == segment
            && !segment
                .contains(|c: char| matches!(c, '%' | '?' | '#' | ';' | '\\') || c.is_control())
    };
    path.split('/')
        .map(|segment| plain(segment).then_some(segment))
        .collect()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn rules(rules: &[(&str, PageAccess)]) -> Result<PageRules, String> {
        let declared: Vec<_> = rules
            .iter()
            .map(|(path_prefix, access)| WebAccessRule {
                path_prefix: (*path_prefix).to_owned(),
                access: *access,
            })
            .collect();
        PageRules::new(&declared)
    }

    /// A plugin whose pages are for users, with an administrator's corner and
    /// open assets that hold one closed directory.
    fn site() -> PageRules {
        rules(&[
            ("/", PageAccess::SignedIn),
            ("/admin/", PageAccess::Administrator),
            ("/assets", PageAccess::Anonymous),
            ("/assets/private", PageAccess::Administrator),
        ])
        .unwrap()
    }

    #[rstest]
    #[case::root("/", PageAccess::SignedIn)]
    #[case::uncovered_by_a_longer_rule("/list", PageAccess::SignedIn)]
    #[case::the_prefix_itself("/admin", PageAccess::Administrator)]
    #[case::below_it("/admin/users/7", PageAccess::Administrator)]
    #[case::not_a_segment_of_it("/admin.js", PageAccess::SignedIn)]
    #[case::open_assets("/assets/app.js", PageAccess::Anonymous)]
    #[case::the_longest_prefix_wins("/assets/private/key", PageAccess::Administrator)]
    #[case::a_space("/assets/my file.js", PageAccess::Anonymous)]
    #[case::a_trailing_slash("/assets/", PageAccess::Anonymous)]
    fn the_longest_matching_rule_decides(#[case] path: &str, #[case] access: PageAccess) {
        assert_eq!(site().required(path), access);
    }

    /// Each is an administrator's page for some router. The strictest rule
    /// answers for all of them, whichever page it is.
    #[rstest]
    #[case::dotted("/assets/../admin")]
    #[case::dotted_above_the_root("/../../admin")]
    #[case::one_dot("/./admin")]
    #[case::doubled_slashes("//admin")]
    #[case::doubled_slash_taken_by_dots("/assets//../private")]
    #[case::backslashes("/assets\\..\\admin")]
    #[case::a_tab_inside("/ad\tmin")]
    #[case::a_space_at_the_end("/admin ")]
    #[case::trailing_slashes("/admin//")]
    #[case::encoded_letter("/%61dmin")]
    #[case::encoded_twice("/%2561dmin")]
    #[case::encoded_slash("/assets%2Fprivate%2Fkey")]
    #[case::encoded_dots("/assets/%2e%2e/admin")]
    #[case::encoded_dots_and_slash("/assets/..%2fadmin")]
    #[case::query_in_the_path("/admin?x=1")]
    #[case::encoded_query("/admin%3Fx=1")]
    #[case::fragment("/admin#top")]
    #[case::path_parameter("/admin;x=1")]
    #[case::only_slashes("//")]
    #[case::other_case("/ADMIN/users")]
    #[case::other_case_beyond_ascii("/admın")]
    #[case::left_by_dots("/admin/../assets/app.js")]
    #[case::open_only_when_resolved("/assets//private")]
    #[case::encoded_without_end("/assets/%2525252525252561")]
    fn a_path_with_two_readings_takes_the_strictest_rule(#[case] path: &str) {
        assert_eq!(site().required(path), PageAccess::Administrator);
    }

    /// A looser rule opens only the path it names, in the case it names it.
    #[test]
    fn another_case_never_loosens() {
        assert_eq!(site().required("/Assets/app.js"), PageAccess::SignedIn);
        let upper = rules(&[("/Admin", PageAccess::Administrator)]).unwrap();
        assert_eq!(upper.required("/admin"), PageAccess::Administrator);
    }

    #[test]
    fn equal_prefixes_take_the_stricter_rule() {
        let twice = rules(&[
            ("/a", PageAccess::Administrator),
            ("/a/", PageAccess::Anonymous),
        ])
        .unwrap();
        assert_eq!(twice.required("/a/b"), PageAccess::Administrator);
    }

    #[test]
    fn without_rules_every_page_is_open() {
        for path in ["/admin", "//admin", "/a/../admin"] {
            assert_eq!(PageRules::default().required(path), PageAccess::Anonymous);
        }
    }

    #[rstest]
    #[case::relative("admin")]
    #[case::empty("")]
    #[case::dotted("/a/../b")]
    #[case::doubled_slash("/a//b")]
    #[case::encoded("/a%20b")]
    #[case::query("/a?b")]
    #[case::fragment("/a#b")]
    #[case::backslash("/a\\b")]
    #[case::control("/a\nb")]
    fn a_rule_that_could_never_match_is_refused(#[case] path: &str) {
        let refusal = rules(&[(path, PageAccess::SignedIn)]).unwrap_err();
        assert!(refusal.contains("written plainly"), "{refusal}");
    }

    #[test]
    fn too_many_rules_are_refused() {
        let many = vec![("/a", PageAccess::SignedIn); RULES_MAX + 1];
        assert!(rules(&many).unwrap_err().contains("more than 64"));
        assert!(rules(&many[1..]).is_ok());
    }
}
