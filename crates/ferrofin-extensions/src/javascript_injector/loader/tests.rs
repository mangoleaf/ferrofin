//! The loader block against `JavascriptHelper.BuildInjectionBlock` and the
//! page handling against `ScriptInjectionStartupFilter` and
//! `CleanupOldScript`, at plugin `4.2.0.0`.

use std::time::{Duration, SystemTime};

use rstest::rstest;
use sha2::Digest as _;

use super::*;

#[test]
fn ticks_are_dotnets_utc_ticks() {
    assert_eq!(ticks(SystemTime::UNIX_EPOCH), 621_355_968_000_000_000);
    // `new DateTime(2000, 1, 1).Ticks`: 10,957 days after the Unix epoch.
    let y2k = SystemTime::UNIX_EPOCH + Duration::from_hours(10_957 * 24);
    assert_eq!(ticks(y2k), 630_822_816_000_000_000);
    // A tick is 100 ns; the rest is dropped.
    assert_eq!(
        ticks(y2k + Duration::from_nanos(199)),
        630_822_816_000_000_001
    );
}

/// The SHA-256 of the block upstream builds for these ticks, from the
/// verbatim strings of `JavascriptHelper.cs` at `1bfbce1` (LF line endings,
/// as the file has them).
#[rstest]
#[case(0, "59f86c456389edc9f2ba59046d2df71ed513e77b003a6093bec74a1b37da13a0")]
#[case(
    638_700_000_000_000_000,
    "319f00ca70724158467b9295b94ab9cb7a19b044e2989fadb0e03ea26f75b5ec"
)]
fn the_block_is_upstreams_byte_for_byte(#[case] ticks: i64, #[case] sha256: &str) {
    use std::fmt::Write as _;
    let digest = sha2::Sha256::digest(injection_block(ticks).as_bytes());
    let mut hex = String::new();
    for byte in &digest {
        let _ = write!(hex, "{byte:02x}");
    }
    assert_eq!(hex, sha256);
}

#[test]
fn the_block_loads_both_bundles_with_its_ticks() {
    let block = injection_block(42);
    let lines: Vec<&str> = block.lines().collect();
    assert_eq!(lines[0], "<!-- BEGIN JavaScript Injector Plugin -->");
    assert_eq!(
        lines[1],
        "        <script defer src=\"../JavaScriptInjector/public.js?v=42\"></script>"
    );
    assert!(block.contains("ApiClient.getUrl('JavaScriptInjector/private.js?v=42')"));
    assert!(block.contains("setInterval(fetchPrivateScripts, 300);"));
    assert_eq!(
        lines.last(),
        Some(&"        <!-- END JavaScript Injector Plugin -->")
    );
}

const BLOCK: &str =
    "<!-- BEGIN JavaScript Injector Plugin -->new<!-- END JavaScript Injector Plugin -->";

#[test]
fn the_block_goes_before_the_last_body_close_ignoring_case() {
    assert_eq!(
        rewrite_index("<html><body><p>x</p></body></html>", Some(BLOCK)).as_deref(),
        Some(format!("<html><body><p>x</p>{BLOCK}\n</body></html>").as_str())
    );
    assert_eq!(
        rewrite_index("<body>a</BODY>b</Body>c", Some(BLOCK)).as_deref(),
        Some(format!("<body>a</BODY>b{BLOCK}\n</Body>c").as_str())
    );
}

#[test]
fn a_page_without_a_body_close_is_left_alone() {
    assert_eq!(rewrite_index("<html><p>x</p></html>", Some(BLOCK)), None);
}

#[test]
fn a_page_without_an_old_block_is_left_alone_while_disabled() {
    assert_eq!(rewrite_index("<html><body></body></html>", None), None);
}

const OLD: &str = "<!-- BEGIN JavaScript Injector Plugin -->\n<script src=\"old.js\"></script>\n<!-- END JavaScript Injector Plugin -->";

/// `CleanupOldScript`'s pattern: BEGIN, the least text up to END, then any
/// white space; every match.
#[test]
fn old_blocks_are_removed_with_the_white_space_after_them() {
    let page = format!("<body>a{OLD}\n  \tb{OLD}c</body>");
    assert_eq!(
        rewrite_index(&page, None).as_deref(),
        Some("<body>abc</body>")
    );
    assert_eq!(
        rewrite_index(&page, Some(BLOCK)).as_deref(),
        Some(format!("<body>abc{BLOCK}\n</body>").as_str())
    );
}

#[test]
fn a_begin_comment_without_an_end_is_not_a_block() {
    let page = "<body><!-- BEGIN JavaScript Injector Plugin -->x</body>";
    assert_eq!(rewrite_index(page, None), None);
    assert_eq!(
        rewrite_index(page, Some(BLOCK)).as_deref(),
        Some(format!("<body><!-- BEGIN JavaScript Injector Plugin -->x{BLOCK}\n</body>").as_str())
    );
}

#[test]
fn an_old_block_is_removed_from_a_page_without_a_body_close() {
    let page = format!("<html>{OLD}</html>");
    assert_eq!(
        rewrite_index(&page, Some(BLOCK)).as_deref(),
        Some("<html></html>")
    );
}
