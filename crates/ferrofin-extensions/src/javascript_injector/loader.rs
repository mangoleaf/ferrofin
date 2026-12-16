//! The loader the web client's `index.html` is given: a port of
//! `JavascriptHelper.BuildInjectionBlock`, and of how
//! `ScriptInjectionStartupFilter` and `StartupService.CleanupOldScript` treat
//! the page, at plugin `4.2.0.0`.

use std::time::SystemTime;

/// The comment that opens the block (`JavascriptHelper.StartComment`).
const START_COMMENT: &str = "<!-- BEGIN JavaScript Injector Plugin -->";

/// The comment that closes it (`JavascriptHelper.EndComment`).
const END_COMMENT: &str = "<!-- END JavaScript Injector Plugin -->";

/// How often the loader checks for a signed-in user before it fetches
/// `private.js`, in milliseconds: upstream's value, kept (D9).
const SIGN_IN_CHECK_INTERVAL_MS: u32 = 300;

/// The block's inline script, as upstream's verbatim string holds it, with
/// `{TICKS}` and `{INTERVAL_MS}` where it splices in the cache-buster and the
/// sign-in check interval.
const PRIVATE_SCRIPT_LOADER: &str = r"        <script>
            (function() {
                'use strict';
                const fetchPrivateScripts = () => {
                    // Check if the API client is fully initialized and a user is logged in.
                    if (window.ApiClient && typeof window.ApiClient.getCurrentUserId === 'function' && window.ApiClient.getCurrentUserId() && window.ApiClient.serverInfo) {
                        // Once authenticated, stop checking.
                        clearInterval(authInterval);
                        // Use the built-in ApiClient.fetch to make an authenticated request for the private scripts.
                        ApiClient.fetch({
                            url: ApiClient.getUrl('JavaScriptInjector/private.js?v={TICKS}'),
                            type: 'GET',
                            dataType: 'text'
                        }).then(scriptText => {
                            if (scriptText && scriptText.trim().length > 0) {
                                const scriptElement = document.createElement('script');
                                scriptElement.textContent = scriptText;
                                document.head.appendChild(scriptElement);
                                console.log('JavaScript Injector: Private scripts loaded successfully.');
                            }
                        }).catch(err => {
                            console.error('JavaScript Injector: Failed to load private scripts.', err);
                        });
                    }
                };
                // Set an interval to check for authentication status every 300 milliseconds.
                const authInterval = setInterval(fetchPrivateScripts, {INTERVAL_MS});
            })();
        </script>";

/// `DateTime.UtcNow.Ticks` at `now`: 100 ns units since 0001-01-01.
pub(super) fn ticks(now: SystemTime) -> i64 {
    let since_epoch = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    // A tick is 100 ns.
    let since_epoch = i64::try_from(since_epoch.as_nanos() / 100).unwrap_or(i64::MAX);
    ferrofin_util::ticks::UNIX_EPOCH_TICKS.saturating_add(since_epoch)
}

/// `BuildInjectionBlock`, with `ticks` as the cache-buster of both bundles.
pub(super) fn injection_block(ticks: i64) -> String {
    let loader = PRIVATE_SCRIPT_LOADER
        .replace("{TICKS}", &ticks.to_string())
        .replace("{INTERVAL_MS}", &SIGN_IN_CHECK_INTERVAL_MS.to_string());
    format!(
        "{START_COMMENT}\n        <script defer src=\"../JavaScriptInjector/public.js?v={ticks}\"></script>\n        \n{loader}\n        {END_COMMENT}"
    )
}

/// `index.html` as the web client gets it, or `None` when it goes out as it
/// is. Every block an earlier version of the plugin wrote into the file is
/// removed, with the white space after it (`CleanupOldScript`'s pattern, here
/// in the response only); then `block`, if any, is inserted with a newline
/// before the last `</body>`, ignoring case. A page with no `</body>` gets no
/// block. Unlike upstream, which skips a page holding a BEGIN comment, a
/// BEGIN with no END after it is left in place and the block still goes in.
pub(super) fn rewrite_index(html: &str, block: Option<&str>) -> Option<String> {
    if block.is_none() && !html.contains(START_COMMENT) {
        return None;
    }
    let mut page = String::with_capacity(html.len() + block.map_or(0, |b| b.len() + 1));
    let mut rest = html;
    let mut changed = false;
    while let Some(start) = rest.find(START_COMMENT) {
        let after = &rest[start + START_COMMENT.len()..];
        let Some(end) = after.find(END_COMMENT) else {
            break;
        };
        page.push_str(&rest[..start]);
        rest = after[end + END_COMMENT.len()..].trim_start();
        changed = true;
    }
    page.push_str(rest);
    // ASCII lower-casing keeps every byte offset.
    if let Some(block) = block
        && let Some(body_close) = page.to_ascii_lowercase().rfind("</body>")
    {
        page.insert_str(body_close, &format!("{block}\n"));
        changed = true;
    }
    changed.then_some(page)
}

#[cfg(test)]
mod tests;
