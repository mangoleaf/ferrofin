//! Build-time vendoring of extension web-dashboard assets.
//!
//! A Jellyfin plugin's settings page is web content the plugin ships (an HTML
//! shell plus a built JS/CSS app). Ferrofin compiles extensions in, so those
//! assets must be baked into `ferrofin-extensions` — and they must be the *real*
//! plugin's assets, built from its repo at a pinned revision, so the dashboard
//! renders identically to a Jellyfin-hosted install.
//!
//! Flow (per plugin):
//! 1. If the vendored copies under `assets/` are present (the committed,
//!    hermetic path — no network/node needed), copy them to `OUT_DIR` and stop.
//! 2. Otherwise — or when `FERROFIN_REFRESH_PLUGIN_ASSETS` is set — clone the
//!    plugin repo at the pinned revision into `OUT_DIR`, run its web build
//!    (`npm install && npm run build`, needs node on `PATH`), copy the built
//!    assets to `OUT_DIR` for `include_bytes!`, and mirror them into `assets/`
//!    so the refresh can be committed.
//!
//! To bump the plugin: update the pinned rev below and rebuild with
//! `FERROFIN_REFRESH_PLUGIN_ASSETS=1`, then commit the refreshed `assets/`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The Intro Skipper plugin repository.
const INTRO_SKIPPER_REPO: &str = "https://github.com/intro-skipper/intro-skipper.git";
/// The pinned revision the vendored assets are built from.
const INTRO_SKIPPER_REV: &str = "e29a760a17c313350a1209806e11b2c6363b242e";
/// The built dashboard assets, relative to `IntroSkipper/Configuration/` in the
/// plugin repo: the page shell and the vite-built app it loads by name.
const INTRO_SKIPPER_ASSETS: &[&str] = &["configPage.html", "introskipper.js", "introskipper.css"];

/// The File Transformation plugin repository.
const FILE_TRANSFORMATION_REPO: &str =
    "https://github.com/IAmParadox27/jellyfin-plugin-file-transformation.git";
/// The pinned revision its vendored settings page is copied from.
const FILE_TRANSFORMATION_REV: &str = "2dd4279bc7aedd082de0639278f9142ead229a52";
/// Its dashboard assets — one static page, no web build step.
const FILE_TRANSFORMATION_ASSETS: &[&str] = &["config.html"];

/// The Merge Versions plugin repository.
const MERGE_VERSIONS_REPO: &str = "https://github.com/danieladov/jellyfin-plugin-mergeversions.git";
/// The pinned revision its vendored settings page is copied from (12.0.1 + 3).
const MERGE_VERSIONS_REV: &str = "49ae79e668e62ef1906180f8c518aa217a297f5b";
/// Its dashboard assets — one static page, no web build step.
const MERGE_VERSIONS_ASSETS: &[&str] = &["configurationpage.html"];

/// The LDAP-Auth plugin repository.
const LDAP_AUTH_REPO: &str = "https://github.com/jellyfin/jellyfin-plugin-ldapauth.git";
/// The pinned revision its vendored settings page is copied from (tag v24).
const LDAP_AUTH_REV: &str = "d11c86a47d51a0e3372bbff20e508302ad78f7bd";
/// Its dashboard assets — one static page, no web build step.
const LDAP_AUTH_ASSETS: &[&str] = &["configPage.html"];

/// The JavaScript Injector plugin repository.
const JAVASCRIPT_INJECTOR_REPO: &str =
    "https://github.com/n00bcodr/Jellyfin-JavaScript-Injector.git";
/// The pinned revision its vendored settings page is copied from (tag 4.2.0.0).
const JAVASCRIPT_INJECTOR_REV: &str = "1bfbce1cd4aa8f9297705b6bb0f210da20c9e4f9";
/// Its dashboard assets, no web build step: the page, its stylesheet, and the
/// CodeMirror 5 editor files the plugin serves from `/JavaScriptInjector/vendor/`.
/// The page and stylesheet sit in `Configuration/`, the editor files in
/// `Configuration/vendor/codemirror/`; all are vendored side by side.
const JAVASCRIPT_INJECTOR_ASSETS: &[&str] = &[
    "configPage.html",
    "configPage.css",
    "codemirror.min.js",
    "codemirror.min.css",
    "javascript.min.js",
    "matchbrackets.min.js",
    "closebrackets.min.js",
    "active-line.min.js",
    "material-darker.min.css",
    "lint.min.js",
    "lint.min.css",
    "javascript-lint.min.js",
    "jshint.min.js",
];

/// The SmartLists plugin repository.
const SMART_LISTS_REPO: &str = "https://github.com/jyourstone/jellyfin-smartlists-plugin.git";
/// The pinned revision its vendored settings page is copied from (tag
/// v12.3.1.0, `docs/PLUGINS_UPSTREAM.md`).
const SMART_LISTS_REV: &str = "157205362688658d14e765d797eac25d87dee36a";
/// Its dashboard assets, no web build step: the admin page and every script
/// and stylesheet its `GetPages` registers (`Plugin.cs`), and the user page
/// `UserPagesController` serves (`user-playlists.html`), all in
/// `Configuration/`.
const SMART_LISTS_ASSETS: &[&str] = &[
    "config.html",
    "user-playlists.html",
    "config-core.js",
    "config-formatters.js",
    "config-schedules.js",
    "config-images.js",
    "config-sorts.js",
    "config-multi-select.js",
    "config-multi-select.css",
    "config-searchable-select.js",
    "config-user-select.js",
    "config-rules.js",
    "config-lists.js",
    "config-templates.js",
    "config-filters.js",
    "config-bulk-actions.js",
    "config-status.js",
    "config-api.js",
    "config-init.js",
];

/// Ferrofin's "Use Ferrofin branding" checkbox for that page: a fragment of
/// its own beside the vendored files, which a refresh does not overwrite.
const JAVASCRIPT_INJECTOR_LOGO_SETTING: &str = "ferrofin-logo-setting.html";

/// What names the vendored page's block the checkbox goes after: the
/// "Allow external script URLs" checkbox (`Configuration/configPage.html:45`
/// at the pinned rev).
const JAVASCRIPT_INJECTOR_LOGO_ANCHOR: &str = "id=\"allowExternalUrlsCheckbox\"";

fn main() {
    println!("cargo:rerun-if-env-changed=FERROFIN_REFRESH_PLUGIN_ASSETS");
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let refresh = env::var_os("FERROFIN_REFRESH_PLUGIN_ASSETS").is_some();

    vendor_plugin_assets(
        &manifest,
        &out_dir,
        refresh,
        "introskipper",
        INTRO_SKIPPER_ASSETS,
        build_intro_skipper_assets,
    );
    vendor_plugin_assets(
        &manifest,
        &out_dir,
        refresh,
        "filetransformation",
        FILE_TRANSFORMATION_ASSETS,
        build_file_transformation_assets,
    );
    vendor_plugin_assets(
        &manifest,
        &out_dir,
        refresh,
        "mergeversions",
        MERGE_VERSIONS_ASSETS,
        build_merge_versions_assets,
    );
    vendor_plugin_assets(
        &manifest,
        &out_dir,
        refresh,
        "ldapauth",
        LDAP_AUTH_ASSETS,
        build_ldap_auth_assets,
    );
    vendor_plugin_assets(
        &manifest,
        &out_dir,
        refresh,
        "javascriptinjector",
        JAVASCRIPT_INJECTOR_ASSETS,
        build_javascript_injector_assets,
    );
    vendor_plugin_assets(
        &manifest,
        &out_dir,
        refresh,
        "smartlists",
        SMART_LISTS_ASSETS,
        build_smart_lists_assets,
    );
    insert_javascript_injector_logo_setting(&manifest, &out_dir);
}

/// Inserts Ferrofin's branding checkbox into the staged JavaScript Injector page,
/// after the `<div>` that holds [`JAVASCRIPT_INJECTOR_LOGO_ANCHOR`]. The
/// vendored file is left as upstream ships it. Fails the build when a page
/// lacks the anchor, so a refresh to a page without it is noticed.
fn insert_javascript_injector_logo_setting(manifest: &Path, out_dir: &Path) {
    let fragment = manifest
        .join("assets/javascriptinjector")
        .join(JAVASCRIPT_INJECTOR_LOGO_SETTING);
    println!("cargo:rerun-if-changed={}", fragment.display());
    let fragment = fs::read_to_string(&fragment)
        .unwrap_or_else(|e| panic!("read {}: {e}", fragment.display()));
    let page_path = out_dir.join("javascriptinjector/configPage.html");
    let page = fs::read_to_string(&page_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", page_path.display()));
    let missing = || {
        panic!(
            "the JavaScript Injector settings page has no `{JAVASCRIPT_INJECTOR_LOGO_ANCHOR}` \
             inside a <div>: Ferrofin's \"Use Ferrofin branding\" checkbox goes after that block; \
             find its new place and change JAVASCRIPT_INJECTOR_LOGO_ANCHOR in build.rs"
        )
    };
    let anchor = page
        .find(JAVASCRIPT_INJECTOR_LOGO_ANCHOR)
        .unwrap_or_else(missing);
    let block = page[..anchor].rfind("<div").unwrap_or_else(missing);
    // Past the block's own `</div>`: the tags after its start balance there.
    let mut depth = 0usize;
    let mut at = block;
    let end = loop {
        let open = page[at..].find("<div").map(|i| at + i);
        let close = page[at..].find("</div>").map_or_else(
            || panic!("the JavaScript Injector settings page does not close the <div> that holds `{JAVASCRIPT_INJECTOR_LOGO_ANCHOR}`"),
            |i| at + i,
        );
        if let Some(open) = open.filter(|&open| open < close) {
            depth += 1;
            at = open + "<div".len();
        } else {
            depth -= 1;
            at = close + "</div>".len();
            if depth == 0 {
                break at;
            }
        }
    };
    let page = format!("{}\n{}{}", &page[..end], fragment.trim_end(), &page[end..]);
    fs::write(&page_path, page).unwrap_or_else(|e| panic!("write {}: {e}", page_path.display()));
}

/// Stages one plugin's assets into `OUT_DIR/{name}` for `include_bytes!`: from
/// the committed `assets/{name}` copies when present (the hermetic path), else
/// by fetching + building via `build` (which must also mirror into `assets/`).
fn vendor_plugin_assets(
    manifest: &Path,
    out_dir: &Path,
    refresh: bool,
    name: &str,
    assets: &[&str],
    build: fn(&Path, &Path, &Path),
) {
    let vendored = manifest.join("assets").join(name);
    let staged = out_dir.join(name);
    fs::create_dir_all(&staged).expect("create staged asset dir");

    for asset in assets {
        println!("cargo:rerun-if-changed={}", vendored.join(asset).display());
    }

    let complete = assets.iter().all(|a| vendored.join(a).is_file());
    if complete && !refresh {
        for asset in assets {
            fs::copy(vendored.join(asset), staged.join(asset))
                .unwrap_or_else(|e| panic!("copy vendored asset {asset}: {e}"));
        }
        return;
    }

    build(out_dir, &staged, &vendored);
}

/// Clones the plugin repo at the pinned rev, runs its web build, and installs
/// the assets into both the staged (`OUT_DIR`) and vendored (`assets/`) dirs.
fn build_intro_skipper_assets(out_dir: &Path, staged: &Path, vendored: &Path) {
    let clone = out_dir.join("intro-skipper-src");
    if clone.exists() {
        fs::remove_dir_all(&clone).expect("clear stale plugin clone");
    }
    fs::create_dir_all(&clone).expect("create plugin clone dir");

    // Fetch exactly the pinned revision (GitHub allows fetch-by-sha).
    run("git", &["init", "-q"], &clone);
    run(
        "git",
        &[
            "fetch",
            "-q",
            "--depth",
            "1",
            INTRO_SKIPPER_REPO,
            INTRO_SKIPPER_REV,
        ],
        &clone,
    );
    run("git", &["checkout", "-q", "FETCH_HEAD"], &clone);

    // Build the dashboard app (vite writes into IntroSkipper/Configuration/).
    let web = clone.join("web");
    run("npm", &["install", "--no-fund", "--no-audit"], &web);
    run("npm", &["run", "build"], &web);

    let built = clone.join("IntroSkipper").join("Configuration");
    fs::create_dir_all(vendored).expect("create vendored asset dir");
    for asset in INTRO_SKIPPER_ASSETS {
        let src = built.join(asset);
        assert!(
            src.is_file(),
            "plugin web build did not produce {}",
            src.display()
        );
        fs::copy(&src, staged.join(asset))
            .unwrap_or_else(|e| panic!("stage built asset {asset}: {e}"));
        fs::copy(&src, vendored.join(asset))
            .unwrap_or_else(|e| panic!("vendor built asset {asset}: {e}"));
    }
}

/// Clones the File Transformation repo at the pinned rev and installs its
/// static settings page into the staged (`OUT_DIR`) and vendored (`assets/`)
/// dirs — a fetch + copy, since the page has no web build step.
fn build_file_transformation_assets(out_dir: &Path, staged: &Path, vendored: &Path) {
    let clone = out_dir.join("file-transformation-src");
    if clone.exists() {
        fs::remove_dir_all(&clone).expect("clear stale plugin clone");
    }
    fs::create_dir_all(&clone).expect("create plugin clone dir");

    run("git", &["init", "-q"], &clone);
    run(
        "git",
        &[
            "fetch",
            "-q",
            "--depth",
            "1",
            FILE_TRANSFORMATION_REPO,
            FILE_TRANSFORMATION_REV,
        ],
        &clone,
    );
    run("git", &["checkout", "-q", "FETCH_HEAD"], &clone);

    let built = clone
        .join("src")
        .join("Jellyfin.Plugin.FileTransformation")
        .join("Configuration");
    fs::create_dir_all(vendored).expect("create vendored asset dir");
    for asset in FILE_TRANSFORMATION_ASSETS {
        let src = built.join(asset);
        assert!(src.is_file(), "plugin repo is missing {}", src.display());
        fs::copy(&src, staged.join(asset))
            .unwrap_or_else(|e| panic!("stage plugin asset {asset}: {e}"));
        fs::copy(&src, vendored.join(asset))
            .unwrap_or_else(|e| panic!("vendor plugin asset {asset}: {e}"));
    }
}

/// Clones the Merge Versions repo at the pinned rev and installs its static
/// settings page into the staged (`OUT_DIR`) and vendored (`assets/`) dirs — a
/// fetch + copy, since the page has no web build step.
fn build_merge_versions_assets(out_dir: &Path, staged: &Path, vendored: &Path) {
    let clone = out_dir.join("merge-versions-src");
    if clone.exists() {
        fs::remove_dir_all(&clone).expect("clear stale plugin clone");
    }
    fs::create_dir_all(&clone).expect("create plugin clone dir");

    run("git", &["init", "-q"], &clone);
    run(
        "git",
        &[
            "fetch",
            "-q",
            "--depth",
            "1",
            MERGE_VERSIONS_REPO,
            MERGE_VERSIONS_REV,
        ],
        &clone,
    );
    run("git", &["checkout", "-q", "FETCH_HEAD"], &clone);

    let built = clone
        .join("Jellyfin.Plugin.MergeVersions")
        .join("Configuration");
    fs::create_dir_all(vendored).expect("create vendored asset dir");
    for asset in MERGE_VERSIONS_ASSETS {
        let src = built.join(asset);
        assert!(src.is_file(), "plugin repo is missing {}", src.display());
        fs::copy(&src, staged.join(asset))
            .unwrap_or_else(|e| panic!("stage plugin asset {asset}: {e}"));
        fs::copy(&src, vendored.join(asset))
            .unwrap_or_else(|e| panic!("vendor plugin asset {asset}: {e}"));
    }
}

/// Clones the LDAP-Auth repo at the pinned rev and installs its static
/// settings page into the staged (`OUT_DIR`) and vendored (`assets/`) dirs — a
/// fetch + copy, since the page has no web build step.
fn build_ldap_auth_assets(out_dir: &Path, staged: &Path, vendored: &Path) {
    let clone = out_dir.join("ldap-auth-src");
    if clone.exists() {
        fs::remove_dir_all(&clone).expect("clear stale plugin clone");
    }
    fs::create_dir_all(&clone).expect("create plugin clone dir");

    run("git", &["init", "-q"], &clone);
    run(
        "git",
        &["fetch", "-q", "--depth", "1", LDAP_AUTH_REPO, LDAP_AUTH_REV],
        &clone,
    );
    run("git", &["checkout", "-q", "FETCH_HEAD"], &clone);

    let built = clone.join("LDAP-Auth").join("Config");
    fs::create_dir_all(vendored).expect("create vendored asset dir");
    for asset in LDAP_AUTH_ASSETS {
        let src = built.join(asset);
        assert!(src.is_file(), "plugin repo is missing {}", src.display());
        fs::copy(&src, staged.join(asset))
            .unwrap_or_else(|e| panic!("stage plugin asset {asset}: {e}"));
        fs::copy(&src, vendored.join(asset))
            .unwrap_or_else(|e| panic!("vendor plugin asset {asset}: {e}"));
    }
}

/// Clones the JavaScript Injector repo at the pinned rev and installs its
/// static settings page, stylesheet and editor files into the staged
/// (`OUT_DIR`) and vendored (`assets/`) dirs — a fetch + copy, since the page
/// has no web build step.
fn build_javascript_injector_assets(out_dir: &Path, staged: &Path, vendored: &Path) {
    let clone = out_dir.join("javascript-injector-src");
    if clone.exists() {
        fs::remove_dir_all(&clone).expect("clear stale plugin clone");
    }
    fs::create_dir_all(&clone).expect("create plugin clone dir");

    run("git", &["init", "-q"], &clone);
    run(
        "git",
        &[
            "fetch",
            "-q",
            "--depth",
            "1",
            JAVASCRIPT_INJECTOR_REPO,
            JAVASCRIPT_INJECTOR_REV,
        ],
        &clone,
    );
    run("git", &["checkout", "-q", "FETCH_HEAD"], &clone);

    let page_dir = clone
        .join("Jellyfin.Plugin.JavaScriptInjector")
        .join("Configuration");
    fs::create_dir_all(vendored).expect("create vendored asset dir");
    for asset in JAVASCRIPT_INJECTOR_ASSETS {
        let src = if asset.starts_with("configPage.") {
            page_dir.join(asset)
        } else {
            page_dir.join("vendor").join("codemirror").join(asset)
        };
        assert!(src.is_file(), "plugin repo is missing {}", src.display());
        fs::copy(&src, staged.join(asset))
            .unwrap_or_else(|e| panic!("stage plugin asset {asset}: {e}"));
        fs::copy(&src, vendored.join(asset))
            .unwrap_or_else(|e| panic!("vendor plugin asset {asset}: {e}"));
    }
}

/// Clones the SmartLists repo at the pinned rev and installs its static admin
/// page, scripts and stylesheet into the staged (`OUT_DIR`) and vendored
/// (`assets/`) dirs — a fetch + copy, since the page has no web build step.
fn build_smart_lists_assets(out_dir: &Path, staged: &Path, vendored: &Path) {
    let clone = out_dir.join("smart-lists-src");
    if clone.exists() {
        fs::remove_dir_all(&clone).expect("clear stale plugin clone");
    }
    fs::create_dir_all(&clone).expect("create plugin clone dir");

    run("git", &["init", "-q"], &clone);
    run(
        "git",
        &[
            "fetch",
            "-q",
            "--depth",
            "1",
            SMART_LISTS_REPO,
            SMART_LISTS_REV,
        ],
        &clone,
    );
    run("git", &["checkout", "-q", "FETCH_HEAD"], &clone);

    let page_dir = clone
        .join("Jellyfin.Plugin.SmartLists")
        .join("Configuration");
    fs::create_dir_all(vendored).expect("create vendored asset dir");
    for asset in SMART_LISTS_ASSETS {
        let src = page_dir.join(asset);
        assert!(src.is_file(), "plugin repo is missing {}", src.display());
        fs::copy(&src, staged.join(asset))
            .unwrap_or_else(|e| panic!("stage plugin asset {asset}: {e}"));
        fs::copy(&src, vendored.join(asset))
            .unwrap_or_else(|e| panic!("vendor plugin asset {asset}: {e}"));
    }
}

/// Runs `program args…` in `dir`, panicking with a diagnosable message on
/// failure — a failed asset build must fail the crate build loudly, not bake in
/// stale or missing pages. (Requires `git`, `node`/`npm`, and network on the
/// *first* build or a forced refresh only; committed `assets/` keep normal
/// builds hermetic.)
fn run(program: &str, args: &[&str], dir: &Path) {
    let status = Command::new(program)
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "failed to spawn `{program}` (needed to build vendored plugin web assets; \
                 install it or restore the committed assets/ dir): {e}"
            )
        });
    assert!(
        status.success(),
        "`{program} {}` failed in {} (building vendored plugin web assets)",
        args.join(" "),
        dir.display()
    );
}
