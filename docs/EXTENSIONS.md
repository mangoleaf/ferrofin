# Extensions — Jellyfin plugins, the Ferrofin way

Jellyfin's plugin system loads **.NET assemblies at runtime**: you drop a `.dll` into the
plugins directory and the server reflects over it, instantiates the plugin type, and calls
into it through shared .NET interfaces. That mechanism has no Rust equivalent — there is no
stable ABI for loading arbitrary compiled Rust code into a running process — and Ferrofin
deliberately **does not fake one**. What the `/Plugins` install API installs instead is a
sandboxed WASM component, never a native assembly.

Instead, in-process plugins come in **two deliberate forms**, both surfaced through the
exact same `/Plugins` API that dashboards already speak:

1. **Compiled-in extensions** (this document) — Jellyfin plugins ported into the Ferrofin
   codebase, reviewed like any other code, shipped inside the binary. Full trust, full
   access to internal seams.
2. **WASM plugins** (below) — sandboxed `.wasm` components installed from a plugin
   repository via the dashboard (or by dropping a file into `{data_dir}/plugins/`), for
   plugins the Ferrofin repo has never seen.

To a Jellyfin client, both look and behave like installed plugins: they appear in the
dashboard's plugin list, have settings pages, and can be enabled or disabled at runtime
without a restart.

## How a compiled-in extension works

Every extension implements one trait (`crates/ferrofin-extensions/src/lib.rs`):

```rust
pub trait Extension: Send + Sync {
    fn id(&self) -> Uuid;                                  // also its /Plugins id
    fn descriptor(&self) -> PluginDescriptor;              // name, version, description
    fn default_config(&self) -> Vec<u8>;                   // seed config on first run
    fn config_pages(&self) -> Vec<PluginConfigPage> { … }  // its settings page(s)
    fn config_save(&self)
        -> Option<fn(&mut Map<String, Value>)> { … }       // cleans a posted config before it is stored
    fn media_segment_providers(&self, cx: &ExtensionContext)
        -> Vec<Arc<dyn MediaSegmentProvider>> { … }        // intro/credit producers
    fn auth_providers(&self, cx: &ExtensionContext)
        -> Vec<Arc<dyn AuthenticationManager>> { … }       // sign-in backends
    fn password_reset_providers(&self, cx: &ExtensionContext)
        -> Vec<Arc<dyn PasswordResetManager>> { … }        // forgotten-password backends
    fn tasks(&self, cx: &ExtensionContext) -> Vec<Arc<dyn ScheduledTask>>;
}
```

An extension receives **only manager trait objects**, never concrete types — an
`ExtensionContext` bundling the `LibraryManager`, `MediaSegmentManager`, `PluginManager`,
`MergeVersionsManager`, `UserManager`, the `ExternalIdentityStore` (which outside identity,
such as an LDAP uid, belongs to which user), the `RemoteImageFetcher` (image downloads under
the server's limits: no private address unless `image_private_http_allow` lists it, and
`image_download_max_mb`), an optional audio `Fingerprinter`, a per-extension cache dir, and
the core "Media Segment Scan" task as a `ScheduledTask` (the Intro Skipper's scan runs it
after detection). It is the same dependency-injection seam the rest of the server uses (see
[`ARCHITECTURE.md`](ARCHITECTURE.md)), so an extension can do real work — scan the library,
persist media segments, register background tasks — without reaching into implementation
crates. The contracts an extension implements (`Extension`'s `ScheduledTask` and
`PluginConfigPage`) come from `ferrofin-traits`, and so does every manager an extension calls;
the helpers it shares with core sit below core (`ferrofin-common`, `ferrofin-db`). A new
extension adds no `ferrofin-core` import: the crate takes core only as a dev-dependency, for
its tests.

The curated set is registered **statically** in one place (`builtin_extensions()`); there is
no discovery, no filesystem scan, no dynamic loading. Consequences:

- **They surface through `/Plugins`.** `registered_plugins()` turns each extension into a
  plugin descriptor with its seed config, so jellyfin-web's dashboard shows them and links
  their settings page (served via `GET /web/ConfigurationPage`).
- **The seed config types a save.** A save binds each posted value against the seed config,
  and a number there tells a C# `int` from a `double` by how it is written: an integer
  (`8`) is an `int`, so a fraction posted for it is refused with `400`, as Jellyfin's
  deserializer refuses it; a number with a fraction (`1.0`) is a `double`. Serializing the
  configuration struct writes every `f64` that way; a hand-written seed writes `1.0`. A
  server test (`compiled_in_defaults_write_a_double_with_a_fraction`) lists every number
  member of every compiled-in plugin as an `int` or a `double`, from its C#, and fails on one
  written the other way or not listed. A WASM plugin's seed carries no such rule: its number
  members take any number. A fraction v1.6.0 or v1.6.1 saved for an `int` (Intro Skipper's
  page steps its offsets by 0.5) is read and exported rounded to the nearest whole number,
  halves away from zero, with a warning naming the setting; the next save stores the whole
  number.
- **Runtime enable/disable, no restart.** The persisted enabled flag lives in the
  `PluginManager`; each extension self-gates on it (disabled → its routes return `404`, its
  scheduled tasks no-op). OpenSubtitles, registered by the server rather than as an
  extension, follows it too: disabled, its subtitle provider is gone from searches,
  downloads, its login check and the library options' subtitle fetchers, as Jellyfin's
  unloaded plugin is. The library options offer no disabled plugin's media segment provider
  or named metadata provider either. After an enable that turns a plugin on (LDAP-Auth's
  adoption import at the first boot on an adopted database is one), `GET /Plugins` reports it
  as `Restart` until the next start, although it already runs: jellyfin-web's plugin page shows its switch on
  after an enable only for that status, as Jellyfin reports it, and greys the switch out until
  the restart. A disable reports `Disabled` at once.
- **Vendored settings pages.** The upstream plugin's HTML settings page is committed into
  `crates/ferrofin-extensions/assets/<name>/` at build time, so normal builds are hermetic
  (no network fetch). Refresh with `FERROFIN_REFRESH_PLUGIN_ASSETS=1 cargo build -p ferrofin-extensions`.
  Ferrofin's own extensions, Ferrofin Settings ([below](#the-ferrofin-settings-extension)) and
  Single Sign-On (`assets/sso/settings.html`), are the exception: their pages are authored here.
  Third-party code a page vendors (JavaScript Injector's CodeMirror and JSHint files) has its
  notices in `about.hbs` and `contrib/debian/copyright`: a refresh that brings other releases
  rewrites them, and a test fails until it does.
- **Authentication providers join sign-in late.** The user manager is built before the
  extensions, so the composition root hands it every extension's `auth_providers` once
  they are wired (`register_auth_providers`). Sign-in consults them after the built-in
  default, and `GET /Auth/Providers` lists each enabled one by its display name and the id a
  user's `AuthenticationProviderId` stores, which may differ. A provider reports the
  user's administrator flag in its result rather than saving the user's policy itself
  (which would wait forever on the login lock it is called under). The user manager applies
  it through `UserManager::apply_external_administrator`, which sign-in paths outside the
  password flow call too, and never demotes the last administrator. A provider that refuses
  every password (Single Sign-On's) answers `false` from `counts_failed_passwords`, so a
  refused password never counts toward its accounts' lockout.
- **Password-reset providers join the same way.** `register_auth_providers` also hands the
  user manager every extension's `password_reset_providers`. A forgotten-password request
  goes to the enabled provider a user's `PasswordResetProviderId` names, and to the
  built-in PIN-file provider otherwise. A PIN is offered to the built-in provider first, then
  to each extension's, so a provider with no request matching it answers "no match" (never
  an error, which would stop the redemption).
- **The `CanUninstall=true` quirk.** jellyfin-web gates the enable/disable toggle on the
  plugin reporting `CanUninstall=true`, so compiled-in extensions report `true` to surface
  the toggle — even though the actual uninstall call is still rejected (you can't uninstall
  code that's compiled in).

## The ported plugins

Five third-party Jellyfin plugins ship as extensions today. Each is a faithful port of a
pinned upstream revision; the pins and the full delta live in
[`PLUGINS_UPSTREAM.md`](PLUGINS_UPSTREAM.md). LDAP-Auth, the one that changes how users sign
in, is described in [LDAP-Auth](#ldap-auth) below, and JavaScript Injector, whose scripts run in
every user's browser, in [JavaScript Injector](#javascript-injector).

| Extension | Upstream | Ported rev | What it does |
|---|---|---|---|
| **Intro Skipper** | [intro-skipper/intro-skipper](https://github.com/intro-skipper/intro-skipper) | `e29a760` | Intro, credits, recap, preview and commercial detection (audio fingerprints, chapters, black frames), exposed as media segments |
| **File Transformation** | [IAmParadox27/jellyfin-plugin-file-transformation](https://github.com/IAmParadox27/jellyfin-plugin-file-transformation) | `2dd4279` | Transform-on-serve hook other extensions build on |
| **Merge Versions** | [danieladov/jellyfin-plugin-mergeversions](https://github.com/danieladov/jellyfin-plugin-mergeversions) | `49ae79e` | Bulk-merge duplicate movie/episode versions into one item, two 24h tasks |
| **LDAP-Auth** | [jellyfin/jellyfin-plugin-ldapauth](https://github.com/jellyfin/jellyfin-plugin-ldapauth) | `d11c86a` | Sign users in against an LDAP directory: accounts created on first sign-in, the admin filter, password changes and reset links, profile pictures, referrals, and an adopted Jellyfin's settings imported |
| **JavaScript Injector** | [n00bcodr/Jellyfin-JavaScript-Injector](https://github.com/n00bcodr/Jellyfin-JavaScript-Injector) | `1bfbce1` | Run administrator-written JavaScript in the web client, managed on a settings page with a code editor; Ferrofin also shows its own logo, name and version in place of Jellyfin's |

**Accepted divergences** (not bugs — do not "fix" them during an upstream sync): Ferrofin
models version groups solely through the `PrimaryVersionId` pointer rather than Jellyfin's
internal `OwnerId`/`LinkedAlternateVersions` machinery, which is representation, not API
surface. Intro Skipper fingerprints with `ffmpeg -f chromaprint` (jellyfin-ffmpeg is built with
that muxer), falling back to `fpcalc`; without either, the analyzers that need no fingerprint
(chapters, black frames) still run. The precise per-plugin list is in
[`PLUGINS_UPSTREAM.md`](PLUGINS_UPSTREAM.md).

### LDAP-Auth

LDAP-Auth signs users in with their directory username and password, from any client, with
nothing to change on the client. It is **off by default**: an administrator enables it under
Dashboard → Plugins, opens its Settings (upstream's own page), enters the server, bind user
and base DN, and presses "Save and Test LDAP Server Settings". From then on:

- A directory user's first sign-in creates their account when "Enable User Creation" is on,
  with the library access chosen on that page; with it off, they are refused. A local account
  that already has their name is never taken over.
- A returning user is matched by their LDAP uid, so a rename in the directory renames them
  here. Their administrator flag follows `LDAP Admin Filter` at each sign-in, except that the
  filter never demotes the last administrator: that user stays one and the server logs a
  warning.
- With "Allow Password Change" on, a password change is written to the directory (the bind
  user must be allowed to set users' passwords). A blank password, which is what an
  administrator's reset sends, is refused. "Forgot password" shows an LDAP user the
  `Password Reset Url`, with `$userName` and `$userId` in it filled in.
- With profile image synchronization on, a new user's picture comes from the directory, and
  the "LDAP - Synchronize profile images" task keeps every LDAP user's current.
- Searches follow the directory's referrals as the bind user, over the same TLS as the
  configured connection.

A directory that cannot be reached fails a sign-in with a server error after at most 5 seconds
to connect or 10 seconds for each step, and that failure does not count toward the user's
lockout. Local accounts keep signing in meanwhile. LDAP sign-ins with a name that is not an
account's name (a uid or a mail, or a first sign-in) take turns, as on Jellyfin, so during an
outage each of those waits for the ones before it. An empty password is refused before anything
is sent to the directory. Disabling the plugin removes its provider and makes its users'
sign-ins fail; their accounts stay. Settings apply as soon as they are saved, whatever the note
at the top of the page says.

An adopted Jellyfin's `plugins/configurations/LDAP-Auth.xml` is imported on the first start,
with its uid map, and the plugin is turned on only when a user's saved authentication provider
is LDAP-Auth's ([INSTALL.md](INSTALL.md) lists the file to copy). A file that cannot be read is
a warning, and the next start tries again. The file itself is never changed, and changes made in
Ferrofin never reach it. On the way back to Jellyfin
([EXPORT.md](EXPORT.md)), the export's loss report says what it wrote of
LDAP-Auth's settings and uid map for Jellyfin's LDAP-Auth plugin.

To try it, [`contrib/ldap-test-directory/`](../contrib/ldap-test-directory/README.md) starts a
throwaway OpenLDAP directory with test users and prints the settings to enter. It has been
proven against OpenLDAP only: Active Directory has not been tested.

> **Warning:** LDAP-Auth's username and uid attributes must be ones users cannot change on
> their own entry. As upstream, a directory user is matched to an existing LDAP-Auth account by
> `LdapUidAttribute` (`uid` by default) and, when no account is linked to their uid yet, by
> `LdapUsernameAttribute` (`cn` by default). Where users can write either attribute (many
> directories let users edit their own `cn`, such as OpenLDAP's common `by self write`), one of
> them can set it to another LDAP user's value and sign in to that account, whatever its rights,
> with their own password. Choose attributes only administrators can write, or restrict
> self-writes to them. An account already linked to a uid the directory still has is never
> taken by name (a Ferrofin divergence), but one not linked yet is, so the username attribute
> must also be unique: two entries sharing a `cn` would otherwise share the account until it is
> linked.

### JavaScript Injector

JavaScript Injector lets an administrator add JavaScript that runs in jellyfin-web, from
Dashboard → **JS Injector** (or Dashboard → Plugins). The page is upstream's, with its code
editor, which highlights and lints as you type. On it you add a script, name it, paste or type
the code (or give a URL to load it from), switch it on or off, and mark it as needing a signed-in
user or as a module. Scripts can be exported and imported as a file. A save applies at the next
page load, with no restart. It is **on by default**, and an adopted Jellyfin's scripts come
across (the ones .NET plugins registered do not).

How it reaches the browser: the server adds a small loader to `index.html` as it serves it (the
file on disk is never changed). The loader fetches `/JavaScriptInjector/public.js`, the scripts
that do not require authentication, at once, and `/JavaScriptInjector/private.js`, the rest, once
a user has signed in; `private.js` answers `401` to an anonymous caller. Each script runs in its
own `try`/`catch`, so one that throws is reported in the console and the next still runs. A
script URL is a root-relative path, or an `http`/`https` URL only while **Allow external script
URLs** is ticked. `public.js` and the page's assets (`/JavaScriptInjector/vendor/{fileName}`,
`/JavaScriptInjector/Configuration/configPage.css`) are anonymous, as upstream's are. While the
plugin is disabled the routes answer `404` (an anonymous `private.js` stays `401`) and no loader
is added. Only clients that load jellyfin-web from the server run the scripts: browsers, and apps
that show the server's web client, such as the Android phone app. Apps with their own interface
(Android TV, Wholphin, Swiftfin and the like) never see them, as on Jellyfin.

**An injected script runs in every user's browser, with that user's session.** It can do anything
that user can, an administrator's session included, so treat saving a script like installing a
plugin. Only an administrator can save one (the plugin configuration routes are admin-only); the
bundles themselves are readable by anyone (`public.js`) or by any signed-in user (`private.js`),
so a script is no place for a secret.

**Ferrofin's logo, name and version.** While the plugin is enabled and **Use Ferrofin branding** (on its
page, ticked by default) is on, the web client shows Ferrofin's mark wherever jellyfin-web 12.4 shows
Jellyfin's square logo: the toolbar and drawer, the TV layout's header, the logo screensaver, the
loading splash on screens under 992 px wide (phones, for one), the browser tab, notifications,
and the icons a phone or tablet uses for a home-screen shortcut. The two wide banners (the
loading splash on screens 992 px wide or more, which includes most TVs and desktops, and the
legacy home header) stay Jellyfin's, since Ferrofin has no banner art of that shape. The page
links its icons under a URL of Ferrofin's own, so a browser that stored Jellyfin's tab icon, before
the upgrade or while the box was unticked, shows Ferrofin's at the next page load, not only after a
reload.

The same box puts Ferrofin's name where the web client uses "Jellyfin" for this server: the
browser tab's title until the server's name loads, the name of the web app a phone or desktop
installs, and the 19 messages that name the server, such as the startup wizard's "Welcome to
Ferrofin!" and "Are you sure you wish to restart Ferrofin?", in every language that writes the
name in Latin letters ("Jellyfint" becomes "Ferrofint"). Left as they are: "Translating Jellyfin
is an ongoing project" (it means Jellyfin's translation project), "Would you like to shut Jellyfin
down on …?" (it means the app on that device), a translation that writes the name another way
(Irish "jellyfin", Danish "JellyFin"), the example host
`jellyfin.example.com`, the name in other scripts, mentions that only some translations add, the
`ProductName` and `Version` the API reports (clients check them), and apps with their own
interface (Android TV, Wholphin, Swiftfin and the like), which do not load jellyfin-web. An app that
shows the server's web client, such as the Android phone app, shows the name as a browser does.

The same box shows Ferrofin's own release version (for example `1.6.1`) where jellyfin-web shows
the server's, in every language: the drawer header under the server name, for every signed-in user,
and the "Server version" row of Dashboard → Server, for administrators. "Web version" and "Build
version" keep jellyfin-web's own (12.4), and the API still reports 12.4.0, the Jellyfin release whose
API Ferrofin serves, which clients check. A short script at the end of `private.js` makes the change;
it is not listed under Plugin Scripts, and the box is its only switch. It finds those two places by
jellyfin-web 12.4's layout, so a different jellyfin-web build (`FERROFIN_WEB_DIR`) may keep showing
12.4 there.

Unticking the box, or disabling the plugin, brings Jellyfin's logo, name and version back at the
next page load. The files on disk are not changed: `index.html`, `manifest.json` and the translation files
are rewritten as they are served. That checkbox is Ferrofin's own, added to upstream's page at
build time.

Compiled-in extensions can hand the plugin scripts of their own through
`JavaScriptInjectorManager::register_script` (upstream's `PluginInterface`); they are listed
under **Plugin Scripts** on the page, where an administrator can switch each off. No extension
registers one yet. The divergences from upstream are listed in
[`PLUGINS_UPSTREAM.md`](PLUGINS_UPSTREAM.md#javascript-injector).

### Single Sign-On

Beside the ports, two extensions are Ferrofin's own. The first, **Single Sign-On**
(`crates/ferrofin-extensions/src/sso.rs` and `sso/`), signs users in with an OpenID Connect
identity provider: a "Sign in with" button on jellyfin-web's login page, accounts created and
linked by issuer and subject, roles from a claim (a required role, the administrator flag,
libraries and Live TV), linking and unlinking, profile pictures, and native apps signed in by
approving their Quick Connect code through the same sign-in. It is **off by default**; its own
settings page (`assets/sso/settings.html`) holds the providers. Its admin guide is
[`SINGLE_SIGN_ON.md`](SINGLE_SIGN_ON.md).

It ports no plugin: it has its own id (`67a29a1d-e02b-4aaa-bba0-4b2275e765d0`) and routes, and
is not the community SSO-Auth plugin, whose settings and links are not imported. Its
authentication provider (`Ferrofin.SingleSignOn.SsoAuthenticationProvider`) refuses every
password, and its refusals never count toward lockout. Its routes are in
`handlers::PLUGIN_ROUTES` and answer `404` while the plugin is off, and all but the provider
settings and `/sso/admin/links` also while it holds no usable provider: the provider settings
(`/sso/admin/oidc/providers`, `/sso/admin/oidc/providers/{provider}`), the sign-in
(`/sso/oidc/{provider}/start`, `/sso/oidc/{provider}/callback`, `/sso/oidc/exchange`), Quick
Connect approval (`/sso/quickconnect`), and linking (`/sso/link`, `/sso/links`,
`/sso/links/{provider}`, `/sso/oidc/{provider}/link`, `/sso/admin/links`). The client secrets
live in the plugin's private file, which no route serves. To try it,
[`contrib/oidc-test-realm/`](../contrib/oidc-test-realm/README.md) holds a Keycloak test realm;
it has been proven against Keycloak only.

### The Ferrofin Settings extension

The second of Ferrofin's own extensions is **Ferrofin Settings**
(`crates/ferrofin-extensions/src/ferrofin_settings.rs`), which
ports no plugin and has no tasks, hooks or providers; it gives the server's own settings (`GET` and `POST /Ferrofin/Settings`, see
[`CONFIG.md`](CONFIG.md#seeing-what-is-set)) a plugin identity and an enabled flag, so the
dashboard's Disable toggle turns them off. Its version is the server's release.
`FERROFIN_DISABLE_EXTENSIONS` leaves it registered: it has nothing to fire inside a benchmark.

Its settings page, the Settings link under Dashboard → Plugins → Ferrofin Settings and the dashboard
menu's **Ferrofin Settings** entry, lists every setting that route reports, in a tab per group in a
pane on the left, with a search box across every tab and filters (changed, hide read-only) above
the tabs. Each setting has a readable name with the `config.toml` key, environment variable, flag
and default below it, a badge for what sets it (`config.toml`, the Networking page, environment
or flag) when anything does, and, for a setting the page may not change, its value as text with a
lock, the reason and where it is changed instead. Secrets are shown to the administrator, marked as secrets. A setting
the page may change is edited on one line: a field for its kind showing the default, muted, when
nothing sets it, its unit and **Reset to default**. Each tab counts its unsaved edits; Save posts
the changed ones of every tab, a refused value shows the server's message next to it, and **Restart
now** applies them ([`CONFIG.md`](CONFIG.md#editing-settings-from-the-dashboard)). The page holds no
setting itself, since `GET /web/ConfigurationPage` is anonymous: its script reads them from the
admin-only route and sets every string as text, never as HTML. Disabling the plugin removes the page
and the menu entry.

The extension is first-party, so it has no row or pin in
[`PLUGINS_UPSTREAM.md`](PLUGINS_UPSTREAM.md): its page
(`crates/ferrofin-extensions/assets/ferrofin/settings.html`) is authored in this repository,
not vendored, and `build.rs` neither fetches nor pins it.

## Adding an extension

Porting a Jellyfin plugin as a compiled-in extension follows the shape of the three
existing ones (`crates/ferrofin-extensions/src/`):

1. **Map the upstream surface** — config model, scheduled tasks, API routes, settings page,
   and which server internals it hooks. Decide up front which upstream behaviours are
   Jellyfin-internal representation rather than API surface; those become documented
   accepted divergences, not ports (see `docs/PLUGINS_UPSTREAM.md` for the pattern).
2. **Trait seam** — any server capability the extension needs that is not already on a
   `ferrofin-traits` trait gets one there, object-safe, implemented in `ferrofin-core`.
3. **Extension module** — implement `Extension` in `ferrofin-extensions`; register tasks
   and config; port tests from the upstream test suite where it has one.
4. **Handlers** — thin routes in `ferrofin-api/src/handlers/`, registered in
   `REAL_ROUTES`; the extension's enabled flag gates them (disabled → 404).
5. **Composition root** — wire it in `apps/ferrofin-server`.
6. **Vendored settings page** — pin the upstream asset revision in
   `crates/ferrofin-extensions/build.rs` and record it in `docs/PLUGINS_UPSTREAM.md`.
7. **Run it live** — boot the server, enable the plugin in the dashboard, exercise its
   routes and tasks over real HTTP; green tests alone are not sufficient here.

## WASM plugins (Tier 1b)

Runtime-installable plugins are **WebAssembly components** implementing the
`ferrofin:plugin` world (`crates/ferrofin-wasm/wit/ferrofin-plugin.wit` — the single
source of truth). Install matches Jellyfin's repository flow: an admin adds a plugin
repository URL (Dashboard → Plugins → Repositories), picks the plugin from the catalog,
and the server downloads, verifies, and stages it into `{data_dir}/plugins/`; a restart
activates it (`SystemInfo.HasPendingRestart` flips true). Dropping the `.wasm` file into
`{data_dir}/plugins/` by hand and restarting works identically (the dev/air-gapped path),
except that the load, not the repository, refuses a file whose id belongs to a compiled-in
plugin (OpenSubtitles, the in-tree providers, the built-in extensions). Install and load
share one check of what a component says about itself (its id, name, default configuration
and provider name), so an artifact is never installed only to be skipped at boot for one of
those.
The repository install pipeline is deliberately strict, in order: the manifest's
`targetAbi` must be a plugin ABI this server supports
([Contract versions](#contract-versions); the catalog leaves out builds for any other); the
download must be **HTTPS**
(cleartext-to-loopback allowed only when the *configured repository* is itself loopback —
a remote manifest can't point the server at localhost), redirects re-checked per hop; the
size is capped while streaming (`FERROFIN_MAX_PLUGIN_DOWNLOAD_MB`, default 128 MiB); the
checksum must match (the manifest's `sha256` extension field preferred, else the
Jellyfin-standard MD5 — integrity, not authenticity: HTTPS is the trust root); and the
artifact must validate as a real `ferrofin:plugin` component whose self-reported id equals
the catalog guid. **Re-installing a version you already vetted is safe**: the sha256 of every
installed artifact is recorded, and re-installing a known version whose bytes changed is
refused — a compromised repository cannot silently swap the artifact under a version this
server already installed. (It can still publish a *new* malicious version; there is no
code signing, and the repository remains the trust root — install from repositories you
trust.) An install can be cancelled while it downloads and validates
(`DELETE /Packages/Installing/{packageId}`, as on Jellyfin): nothing is staged and no restart
is asked for. Install,
uninstall, enable/disable, configuration
writes, and repository changes require an **administrator** (Jellyfin's
`RequiresElevation`) — a plugin's config JSON is handed to the guest, so a
config write is guest input. On boot each component is compiled,
interrogated for its identity (`descriptor`), seed config, and task list, and then
registered through the same plugin manager as compiled-in extensions — same dashboard
entry, same enable/disable toggle, same `/Plugins/{id}/Configuration` storage.
The boot also removes the segment output (`{data_dir}/plugins/{id}.segments/`) of every
plugin id no `*.wasm` file in that directory carries, so a plugin installed again starts
without it. It removes none while a `*.wasm` file fails to load or is built for an
unsupported contract version, or while the directory cannot be listed. A plugin taken out by moving its file away or renaming it to something other than
`*.wasm` loses its segment output the same way and has to analyse the library again.

An uninstall that cannot delete the plugin's file (a read-only `{data_dir}/plugins/`, say)
still succeeds, as on Jellyfin: the file is marked in `{config_dir}/plugins/state.json`, and
each start deletes it before loading the directory and does not load it while it cannot.

An uninstall takes effect at once, also while the plugin runs. A guest call in progress goes on,
but the plugin's own storage takes nothing more from it (`set-state`, `set-item-links` and whatever
makes or changes [its own lists and tags](#own-lists) return an error), and the "Plugin media analysis" task offers the plugin no more than the page
of items it is on. The plugin installed again starts clean after the restart. A second server on
the same data directory (the old one during a rolling update) does not know of the uninstall:
what its copy of the plugin stores until it stops can stay behind.

**The plugin's image.** A package whose repository entry has an `imageUrl` gets that image
as its dashboard icon, as on Jellyfin: the install downloads it into the plugin's directory
(`{config_dir}/plugins/{id}/`), and a catalog fetch downloads it for an installed plugin
that has none. The start that loads the plugin serves it at `GET /Plugins/{id}/{version}/Image`
and reports `HasImage`. It is fetched over HTTPS, like the artifact, and as artwork is: no
private address unless `image_private_http_allow` lists it, no more than
`image_download_max_mb`, and only an image is kept. A failed download leaves the plugin
without an icon until a later catalog fetch gets it. Uninstalling the plugin removes it.

**"Disabled" and load.** Enable/disable governs the runtime work — tasks don't run, events
aren't delivered, and metadata lookups are skipped for a disabled plugin. But a disabled
plugin's *identity* exports (`descriptor`/`default-config`/`tasks`) still run at every boot,
because that is how it appears in `/Plugins` at all. Those exports are metadata-only and
cannot reach the network — `http-fetch` (like `query-items` and `write-media-segments`) is
refused during load — so a disabled or newly-dropped-in plugin cannot phone home at startup.
To stop a plugin's code from running entirely, remove its `.wasm` and restart.

**Settings pages.** A plugin ships its own dashboard settings page(s) via the
`config-pages` export: raw HTML in the standard jellyfin-web plugin-page shape
(`data-role="page"` root + inline script against the `ApiClient`/`Dashboard`
globals), surfaced on `GET /web/ConfigurationPages` tagged with the plugin's id
— exactly how jellyfin-web decides to show the Settings button — and saved with
`ApiClient.updatePluginConfiguration` (the `/Plugins/{id}/Configuration` JSON
the plugin reads back through `get-config`). A plugin that ships **no** page
still gets one: Ferrofin synthesizes a generic JSON editor over its config, so
every WASM plugin is configurable from the dashboard. **Disabling a plugin removes its pages** from
discovery and fetch alike — the kill switch disarms the browser-side surface
too, matching Jellyfin (a disabled plugin is never instantiated there). One
caveat belongs in the trust section below: page content runs in the admin's
browser, not in the sandbox.

<a id="tasks"></a>
**Tasks (`tasks`, `run-task`)** — a plugin's tasks stand among the server's own under
*Dashboard → Scheduled Tasks*, where an administrator can run and stop them and change when
they run. From contract 0.6.0:

- **A task can come with a schedule** (`default-triggers`): every so many minutes, daily, weekly
  (both on the server's clock) or at each start of the server. At most 5, and an interval of at least
  15 minutes: a shorter one is raised to that, a time no day has is left out, and both are logged. A
  first interval run comes an hour or two after the server starts, as for the server's own tasks.
- **The administrator's schedule wins.** Once one is saved, an empty one too, it stays through
  restarts and updates of the plugin. Until then an update can bring another schedule.
- **A long task runs in steps.** Each call of `run-task` has the time of one call
  (`FERROFIN_WASM_CALL_TIMEOUT_SECS`), so a task does a part of its work and answers `more`, with how
  far it is in percent and a cursor (at most 64 KiB) that the next call gets back. The dashboard shows the
  percentage. Between two steps the plugin answers its web requests and events.
- **A run ends** when a step answers `done` or an error. A step that runs out of its time, a longer
  cursor, and 100 steps in a row that repeat the cursor and the percentage of the one before are
  errors too. It ends without its next step when an administrator stops it, the time limit of its
  trigger is up, the plugin is disabled or uninstalled, or the server stops. The next run starts
  anew, so save what is done as you go (`set-state`).

A plugin built for 0.5.0 has no default schedule and runs each task in one call.

**What a save fills from the default.** A configuration save is bound against the
plugin's `default-config` document, the way Jellyfin binds it into the plugin's
configuration class: a key the save omits takes the default's value, at the top level and
in every nested object outside a list (a list's elements are never filled). So an entry
that a nested object's default ships comes back after a save that removed it. Give a map
whose entries a user may remove (per-library settings keyed by id, say) an empty default,
`{}`: an empty object has nothing to fill from and is stored exactly as posted. Jellyfin
replaces a settable `Dictionary` property outright, but a JSON default cannot tell a map
from a class, and upstream's nested settings are classes in practice. A read fills the
same way, so a configuration saved by an older version of the plugin is read back with the
keys a newer `default-config` added, nested ones included.

**The sandbox is the point.** A WASM plugin gets *no filesystem, no direct network, no
environment, no stdio* — its only capabilities are the functions the WIT `host` interface
explicitly exports, so that one file is the entire reviewable attack surface. Today that
surface is: `log`, `get-config` (its own config only), `http-fetch` (host-executed HTTP with
the destination logged, the response capped at the plugin's memory limit, and —
crucially — **gated by the plugin's own declared egress allowlist**, below), `query-items`
(a read-only item projection — filterable by kind, parent, title, external id, studio, tag,
person, genre and user state, sortable, in pages of at most 1000 items; it has an item's
original and sort titles, media type, overview, tagline, ratings, studios, tags, series, season
and Live TV episode titles, episode and track numbers, artists, album and external provider
ids, and whether it is listed without a file; for a user, their library access and parental
limits apply, and their played, favorite and resume state, play count, last played date and
likes are filled in as the web client shows them),
`item-details`
(for at most 100 items by id: cast and crew, image tags, chapters, and each file version's
container, size, bitrate and streams with their codecs, resolution, dynamic range and audio
format; no file path), the reads of [what surrounds an item](#around-an-item), `next-up` (the
user's next-episodes queue),
`get-state`/`set-state` (a small per-plugin key/value store — 256 B keys, 1 MiB values,
8 MiB total by default (`FERROFIN_WASM_STATE_LIMIT_MB`) — for per-user settings and
cursors; the admin never sees it), and `write-media-segments` (at most 10,000 for an item,
scoped to the plugin's own provider id — it can never touch another provider's or a user's
segments).

**Querying for a user (`query-items`)** — every query names its `scope`. With `user` and an id
the answer holds only items that user may open, by library access and parental limits, whichever
other filter asks for them: an id or a parent in a library they cannot open answers nothing, and
a collection answers only the members they can open. The total counts those items and no others,
so it does not tell how many are hidden. An empty or malformed user id is an error. With `server`
the query is the server's own view of every library, which is for the plugin's own work; while
the plugin answers a user's web request, it is that user's.

`start-index` and `limit` page through the answer. `count-total` adds how many items there are in
all; ask for it on the first page only, because for a user every match is checked against what
they may open. `parent-id` lists what is directly in an item; with `recursive`, everything below
it, such as every episode of a series.

So a plugin that orders or groups the library for its users needs no API key, and no private
address allowed for calling its own server:
- its page answers with item ids in order, read with `query-items` for the user who asks, and
  the page's script loads the items with that user's own session;
- what only an administrator may do, such as choosing a collection's artwork, runs from its
  settings page, which has the administrator's session;
- a task keeps [collections and playlists of its own](#own-lists) up to date.

<a id="around-an-item"></a>
**What surrounds an item** — read-only, and held to
[who the plugin acts for](#who-a-plugin-acts-for) like the queries:

| Function | Answers |
|---|---|
| `item-segments` | The intro, outro and other segments of an item, from every provider its library uses. Intro Skipper's option to hide the intro of a season's first episode applies to clients, not here. |
| `item-lyrics` | The stored lyrics of an audio item, line by line, with their times. |
| `item-containers` | The collections and playlists an item is in, by name. |
| `container-items` | What a collection or playlist holds, in its own order, an item as often as it is in there. |
| `similar-items` | The server's "More like this". |
| `libraries` | The libraries: id, name and type, no folder paths. |
| `item-image` | One stored picture of an item, made into a JPEG of at most 1280 pixels a side and 5 MiB under the server's own image limits. Never the stored file, so not what its metadata says of a photo. It needs `media-content`. |

`item-containers`, `container-items` and `similar-items` answer at most 100 items a call,
`item-segments` and `item-lyrics` at most 10,000 entries. `item-containers` and `container-items` always give the
total, and both list and total leave out what the viewer may not open. A playlist belongs to its
owner. In a web request, a user's view has those they own, were given or that are open to everyone.
The server's view has only the last, and so has every view in a task, an event or a scan, whichever
user it names. An administrator's request has the server's view unless it names their id in `scope`;
`item-image` takes no scope, so it does not answer an administrator's own private playlist.
This holds for the functions of this table: `query-items`, in a task or for an administrator, still
lists every playlist and what is in it.

There is no function for what `query-items` already answers: search (`search-term`), a person's
titles (`person`), and the seasons, episodes or tracks in an item (`parent-id`).

<a id="people"></a>
**The people on the server (`users`, `now-playing`, `caller-limits`)** — read-only, for plugins
built against 0.6.0:

| Function | What it answers | To an administrator, a task or an event | To a user's web request |
|---|---|---|---|
| `users` | Id, name, whether they are an administrator, whether the account is disabled | Everybody, by name (more than 10,000 are an error) | That user |
| `now-playing` | Who plays what in which app, how far, paused or not, and whether the server converts the stream | Every client that plays something, at most 1,000 | The clients that user is signed in to |
| `caller-limits` | Whether libraries or tags are limited, the highest parental rating, and which kinds of unrated title are blocked | The administrator's own limits; none for an API key; an error in a task or an event | That user's own |

None of them tells a device's name or id, an address, a token or any other permission.
`now-playing` leaves the title out when it is not in the library or whoever asks may not open it.

`caller-limits` is for titles from elsewhere, such as a list of upcoming films: the server never
sees those, so it cannot hold them back. It takes no user id and needs no access group, because it
tells people only about themselves. The rating is the score `GET /Localization/ParentalRatings`
gives each rating. A page that cannot tell a title's rating should leave the title out for a viewer
with a limit.

<a id="who-a-plugin-acts-for"></a>
**Who a plugin acts for** — the server decides what a plugin's call may reach; the plugin
can neither lift the limit nor forget it. It holds for every function that takes an item or
a user (`query-items`, `item-details`, `next-up`, `media-info`,
[what surrounds an item](#around-an-item), the `extract-*` functions,
`set-user-data` and the writes below), and for plugins built against 0.5.0 as well. The functions
for [the people](#people) follow it too:

| The plugin is answering | It reaches |
|---|---|
| A signed-in user's web request | The items that user may open, by library access and parental limits; any other answers as one that does not exist. Only their own user id. To write lyrics, subtitles or collections, the user needs the permission to manage them; media segments need an administrator. |
| A web request nobody signed in for | No item and no user: each of these calls is an error. |
| An administrator's, or one with an API key | Everything. |
| A task, an event, a library scan or a metadata lookup | Everything its [declared access](#declared-access) covers: it acts for the server, not for a person. |

`set-user-data` is stricter: in every row, the user it names must be able to open the item.

The limit is on the calls, not on what the plugin remembers. A plugin can store what a task
or an administrator's request read (`set-state`, or its own memory) and show it to someone
else later, so a page that answers from such a store must not be given titles or item details:
keep item ids there, look them up with `query-items` when the request comes (it returns only
those the caller may open), or let the page's script load the items with the user's own
session.

<a id="declared-access"></a>
**Declared access (`declared-access`)** — every plugin names the kinds of access it needs,
and the server refuses everything else: the call returns an error that names the missing
group, and an event outside them is never delivered. Without any group a plugin can still log,
keep its own state, fetch from its declared hosts, run its tasks, answer its own pages, read the
limits of whoever asks for a page (`caller-limits`), hear that a task ended, a plugin was
installed or the server needs a restart, and be a [named metadata provider](#named-providers), which is asked for metadata and
artwork wherever the library's settings enable it.

| Group | What it opens |
|---|---|
| `library-background` | Reading the whole library, and any user's view of it, while no user is asking: `query-items`, `next-up`, `item-details`, `media-info`, `item-segments`, `item-lyrics`, `item-containers`, `container-items`, `similar-items` and `libraries` in a task, an event, a scan or a metadata lookup. There also [`refresh-item` and `log-activity`](#refresh-and-activity). Analyzing items (`scan-targets`). Being asked for the metadata of every item without being a named provider (`provider-info`). The `LibraryChanged` event: the ids of the items added, updated and removed. |
| `users` | The names and ids of the server's users (`users`). The `AuthenticationSucceeded` event: who signed in, on which device, from where. The `AuthenticationFailed` event: the name a refused sign-in tried. The `UserUpdated` event: the id of a user whose name or permissions were changed. The events `UserCreated`, `UserPasswordChanged`, `UserLockedOut` and `UserDeleted`: that user's id and name. The `UserDataSaved` event: what any user marks as watched, a favorite or liked, and starts or finishes watching. |
| `now-playing` | What is playing and who plays it (`now-playing`). The events `PlaybackStart`, `PlaybackProgress`, `PlaybackStopped`, `SessionStarted` and `SessionEnded`. |
| `watch-state-write` | `set-user-data`: marking an item watched, liked, a favorite, or partly watched. |
| `messages` | `send-message`: [messages on people's devices](#messages). |
| `own-lists` | [The plugin's own collections, playlists and tags](#own-lists): `create-collection`, `update-collection`, `update-own-collection`, `create-playlist`, `update-playlist`, `delete-own-list` and `set-own-tags`. |
| `page-rules` | `set-item-links`: [links on item pages](#item-links). `set-hidden-details`: [titles, descriptions, cast, chapter names and pictures hidden from a user](#hidden-details) until they have watched the item. `set-badges`: [short texts on posters](#badges). |
| `web-scripts` | `web-transforms`: changing the web client for every user. |
| `media-content` | What is in the media files: `extract-audio`, `extract-frames` and `extract-subtitle-track`; an item's pictures (`item-image`); and adding to an item with `write-lyrics`, `write-subtitles` and `write-media-segments`. |

While a plugin answers a web request, the functions `library-background` lists need no group:
they return only [what the caller may reach](#who-a-plugin-acts-for). The other
functions need their group there too, on top of that limit. A name the server does not know, or a
`web-transforms` or `scan-targets` answer without its group, makes the plugin invalid, so a
typo is found when it is installed.

A plugin built for 0.5.0 declares nothing. The server works its access out from the host
functions it imports and what its exports answer, so it keeps everything it could do. It always
includes `users` and `now-playing`, because every 0.5.0 plugin is sent every event.

The server log names each plugin's access when it loads (`loaded wasm plugin … access=…`).

**Declared egress (`declared-egress`)** — every plugin ships its own public-network
allowlist inside the artifact (and, for template-built plugins, in plain sight in the
repo's `Cargo.toml`): exact hosts, `*.sub.example` wildcards, or `*` for plugins whose
destinations are user-configured (the server logs `*` plugins loudly at load).
**Deny-by-default: an empty list means no internet access at all** — most plugins
declare nothing and physically cannot phone home. The check runs on the URL's host
string *before any DNS resolution* (a denied fetch must not leak data through the DNS
query itself); private/LAN destinations remain a separate, admin-granted layer
(`FERROFIN_WASM_PRIVATE_HTTP_ALLOW`). An entry `<plugin id>=<host, address or network>` there
adds that one destination, and the declared list keeps applying to everything else. A
plugin id alone (or `*`) supersedes the declared list — note the blast radius: it
exempts the plugin from the declared-egress model entirely, public destinations included.
Install-time validation records each plugin's declared
list, and an upgrade that GROWS it is warned about by name — a plugin's reach changing
is a decision-worthy event.

**Media analysis (`media-info` / `extract-audio` / `extract-frames` + the
`scan-targets`/`scan-media` exports)** — the generic analysis surface: **the host
decodes, the guest analyzes**. A plugin names a library ITEM (never a path — the host
resolves files itself and owns the whole decoder invocation), and receives bounded
decoded data: audio windows ≤ 60 s and ≤ a quarter of the plugin's memory limit as
PCM, or ≤ 16 sampled stills ≤ 320 px per call. Fingerprinting, loudness, silence and
black-frame detection — and analyses nobody has written yet — are all guest code over
these windows; extraction runs under a global decode budget (`FERROFIN_WASM_ANALYSIS_CONCURRENCY`,
default a quarter of the cores) so plugin analysis never starves transcodes. Plugins that declare `scan-targets` are
offered each matching item by the "Plugin media analysis" dashboard task, once per
plugin: the server records in its database each item it offered to each plugin, and
each pass offers the items not recorded yet. An item is offered whatever its creation
date says, so media moved or copied in with old file times, unpacked from an archive,
or a photo with an old EXIF date is offered like any other. An item is left for a later
pass while its library turns the plugin's segments off (Media segment providers in the
library's settings), or when the server refused the plugin's segment write for it. When
the plugin's circuit breaker or a lost call stops a pass, the items it did not reach are
offered after the restart. Offers are recorded a page of items at a time, so a server that is killed
partway through a page offers that page's items again: analysis must be idempotent.
Stopping the task ends its pass at the item it is on, which the next run offers again with
the ones after it.
Uninstalling a plugin forgets what it was offered, so installed again it is offered the
whole library. Servers before this record kept a watermark instead, the newest creation
time offered; on upgrade, each plugin's first pass counts every item at or before its
watermark as offered, so nothing is offered twice. An item the watermark had already
passed over with its old creation time stays unoffered after the upgrade: to have a
plugin analyze those, uninstall and install it again (an uninstall also removes the
plugin's settings and stored data).
Why a host-driven pass instead of each plugin polling `query-items` with its own
cursor (which the 0.3 surface already allowed): the record of what was offered is the
server's, out of the guest's reach (a self-managed cursor could be rewound to re-burn
the shared decode budget), disabled plugins are centrally skipped, N analyzers appear
as one dashboard task instead of N, and future scan behaviors (changed-item re-offers,
scan-completion triggering, progress) evolve host-side without another ABI change. A
guest error never fails a scan. Trust note: this grants
the guest **media content**, one rung above catalog metadata — leaving the sandbox
still requires declared egress, and a genuine analysis plugin declares `[]`.

Plugins can also OWN A URL SPACE and EXTEND THE WEB UI (the two capabilities that make
plugins like Home Screen Sections possible):

- **`handle-request`** — the server routes `ANY /Plugins/{id}/web/*` into the plugin
  (method, path, query, headers, body in; status, headers, body out), on the plugin's own
  runtime thread under the same deadline/memory/breaker discipline as every guest call.
  This URL space is reachable **without authentication** (plugin pages load their assets
  via plain `<script src>` tags, exactly like upstream `[AllowAnonymous]` plugin
  controllers); the caller's resolved identity (`user-id`, `is-admin`,
  `is-authenticated`) is forwarded — never a token. A plugin keeps a page for signed-in
  users or administrators with **`web-access`**, a list of path prefixes, each `anonymous`,
  `signed-in` or `administrator`: the longest matching prefix decides, a page no rule covers
  is open, and the server answers `401` or `403` before any of the plugin's code runs. A path
  that could be read in more than one way (`..`, doubled slashes, a backslash, characters still
  encoded) needs the strictest access of all the rules, so keep `%`, `?`, `#`, `;` and `\` out of
  the names of pages and files.
  What the library shows that caller is not up to the plugin: the server
  holds every call the plugin makes while it answers to
  [what the caller may reach](#who-a-plugin-acts-for). The identity has passed Jellyfin's default authorization policy: a
  disabled account, a remote caller without remote access, or a user outside their access
  schedule arrives as anonymous. Inbound bodies are capped at 1 MiB; a disabled plugin's
  URL space 404s. Responses are served on the server's own origin, so the server owns the
  headers that decide what a browser lets them do: every response carries
  `X-Content-Type-Options: nosniff` and `Content-Security-Policy: sandbox allow-scripts
  allow-forms allow-popups`, and the plugin's own `Set-Cookie`, `Clear-Site-Data`, CSP and
  `X-Content-Type-Options` headers are dropped. An HTML page a plugin serves there runs in
  an opaque origin and cannot read the server origin's stored tokens; assets and API
  answers fetched by a settings page are unaffected.
  Requests never wait for the plugin: together they may hold at most half of its queue
  (`FERROFIN_WASM_EVENT_QUEUE_CAPACITY`), queued or running, and past that, or when the
  queue is full, the server answers `503` at once. So a flood of requests cannot starve the
  scans, tasks and events that share the queue. Requests without a sign-in may hold at most
  half of that share, so some of it always stays free for signed-in callers. A request sent
  without a token counts as anonymous whoever sends it: the scripts and images a page loads
  by plain tags do.
- **`web-transforms`** — declared literal search/replace patches the server applies to
  matching `/web` files while the plugin is enabled (capped: 16 per plugin, 256 KiB per
  text; a blank search is refused, and a transform that would grow a file by more than
  256 KiB leaves it unchanged). This is how a plugin injects its client-side hooks into
  jellyfin-web.

Plugins can also act as **metadata and artwork providers**. A plugin's `metadata-lookup`
export is a **remote metadata provider folded at its configured rank**, exactly like the
built-in ones (Jellyfin's `ExecuteRemoteProviders` over `MetadataFetcherOrder` +
`IHasOrder`): when the scan refreshes an item, it runs the item kind's remote providers —
TheMovieDb, OMDb, TheTVDB, MusicBrainz, TheAudioDB and every plugin — one after the other,
after the local readers. What the local readers found comes first, and a remote provider,
built-in or plugin, only fills what they left: an NFO (`movie.nfo`, `tvshow.nfo`, a
season's or episode's, `album.nfo`, `artist.nfo`) and a book's embedded metadata, as in
Jellyfin, where they are local providers merged in before the remote ones. Ferrofin also
puts an audio track's tags first, where Jellyfin does not: it writes a track's tags onto
the item before the refresh, so a remote answer for the track (only a plugin can give one)
replaces them there. That is an open parity item. In both servers a photo's own tags are
written last, over a provider's answer. The order is:

1. the library's saved *Metadata downloaders* order for the kind (else the server-wide one);
2. each provider's own default order: TheMovieDb 1 for movies, series and episodes, OMDb 2
   (1 for episodes), MusicBrainz 0, TheAudioDB 1, and Jellyfin's 50 for a provider that
   declares none — TheTVDB, TheMovieDb's season provider, and every plugin (a plugin
   cannot declare one);
3. registration, for a full tie: **plugins first, compiled-in extensions second, built-in
   providers last**, TheTVDB first among those. This is Ferrofin's rule, from Jellyfin's:
   Jellyfin registers its plugins' providers before the server's own, so a plugin wins a
   full tie there, and TheTVDB is one of those plugins. Ferrofin has three categories
   where Jellyfin has two; no compiled-in extension provides metadata today.

So a plugin the order leaves out runs after TheMovieDb (movies, series, episodes), OMDb,
MusicBrainz and TheAudioDB, but before TheTVDB and TheMovieDb's season provider when the
order leaves them out too: **for seasons, a plugin nothing ranks runs first and wins every
season field it supplies.** That includes a named plugin that does not list seasons among
its supported kinds — in a library with no saved season settings it is still asked about
seasons, because the scan does not enforce the supported kinds yet (an open item) — and a plugin
without `provider-info`, which is never ranked. A season with no saved order asks TheTVDB
before TheMovieDb.

A new library shows its downloaders in exactly this order and saves it, **with every
plugin unticked**, as Jellyfin starts a plugin's provider: in a new library only
TheMovieDb (not for seasons, episodes or music videos), TheTVDB, MusicBrainz and
TheAudioDB are ticked for metadata, and only TheMovieDb (not for series, seasons, episodes
or music videos), TheTVDB, TheAudioDB, the audio "Image Extractor" and the video "Screen
Grabber" for images (`LibraryController.IsMetadataFetcherEnabledByDefault` /
`IsImageFetcherEnabledByDefault`). A plugin runs in such a library once the admin ticks it.

**Check where your plugins sit in existing libraries.** jellyfin-web shows a downloader
that is missing from a library's saved order at the **top** of the list and saves the
order it shows, so a plugin enabled in a library whose settings were saved before the
plugin was installed is stored first, above TheMovieDb. Move it down to keep it filling
gaps only.

The first answer to supply a field wins it and a later one fills only what is still empty
(studios and tags union), so **a plugin ranked first wins the fields it answers, over
TheMovieDb's too**, and one ranked after the built-ins fills their gaps. One exception
follows Jellyfin's language rule: a plugin reports no answer language, so its overview and
tagline count as being in the library's language, and in a library of another language
they replace the English overview or tagline OMDb or TheAudioDB supplied (those count as
fallbacks) even when the plugin is ranked after them. The pass's result then merges onto
the stored item by the refresh mode, like every provider's, and a field the user locked is
never touched. The ids a provider answers with are what the providers ranked after it are
asked by (a plugin's lookup carries TheMovieDb's ids when it runs after TheMovieDb). A
plugin whose `metadata-lookup` returns an error counts as a failed provider: the item's
refresh is not recorded as complete, so the next scan asks again. Albums and artists run
their providers in the music pass, after their tracks, plugins included; an `album.nfo` /
`artist.nfo` comes first there too.

**What a plugin is asked, and what it can answer** (`metadata-request` and `metadata-result` in
the contract). It is given the item's name, kind, path, year and external ids; a season's
number, or an episode's (first and last, when one file holds several) and its season's; for
those two also the ids of their series; and the language and country to answer in: the item's
own, else its library's, else the server's. It can answer with a title, an original title and a
sort title, an overview and a tagline, a premiere and an end date, a year, the community's and
the critics' ratings, a parental rating, genres, studios, tags, external ids, and a cast:

- An answer with more than 1 MiB of text is dropped whole, and the first one logs a warning that names
  the plugin.
- A date is `YYYY-MM-DD` or RFC 3339. Any other text is dropped, and the first one for each field
  logs a warning that names the plugin.
- At most 200 people are taken from one answer. Each has a name, a role, a kind (`Actor`,
  `Director`, …), at most 50 external ids, stored on the person, and the address of a photo. As
  with TheMovieDb's, the people of the first provider that names any are kept; a later one
  only adds what a person of the same name lacks. An album credits its artists instead, unless
  its tracks name none.
- The server downloads a photo itself, for a person who has none, and only from a host the
  plugin may contact: an address elsewhere, or one that is not `http` or `https`, is dropped, and
  a redirect is not followed. A private or local address is refused, as for every image, unless
  [`FERROFIN_IMAGE_PRIVATE_HTTP_ALLOW`](CONFIG.md) lists it or it is a Live TV tuner's, even for a
  plugin that `FERROFIN_WASM_PRIVATE_HTTP_ALLOW` lets into your network. Only the scan downloads
  photos: people credited on an item it does not read from a file (below) get none.

A plugin built for 0.5.0 is asked by the item and its ids alone, and cannot answer with a title of
any kind, a premiere date, a critics' rating or a cast.

**Items the scan does not read from a file** (box sets, people, genres, studios, playlists, the
seasons and episodes a library lists but does not have, and an item whose path is a web
address) ask plugins too, when they are refreshed, by the same order and the same fold. Two
things differ there:

- A person, a genre or a studio belongs to no library, so no library's checkbox covers it.
  As in Jellyfin, the server-wide metadata options decide, and a plugin runs unless they
  turn it off. A box set follows the options of the library it is in.
- A named plugin is asked only about the kinds in its `supported-kinds`. A plugin without
  `provider-info` is asked about box sets, people, seasons and episodes, and about no other
  such item (a user's playlists are not offered to it). It should check the `kind` it is given.

<a id="named-providers"></a>
A plugin that declares `provider-info` becomes a **named provider**: while the plugin is
enabled, its name appears in each library's *Metadata downloaders* / *Image fetchers* lists
for the kinds it supports, where the admin ticks it per library and moves it to its rank; a
fetcher a library unchecked never runs for its items. A plugin without `provider-info`
appears in no list: if it declares [`library-background`](#declared-access), it is asked about
every item the scan reads from a file (and the few other kinds named above), ranked like a
provider the admin left out of the order; without the group it is asked about none. A declared
provider name that collides with a built-in fetcher or another loaded plugin
(case-insensitively) is refused at load — it would ride that fetcher's checkbox/order and be
impossible to toggle apart. "Screen Grabber", the built-in frame grab, is one of those
names; it is also on Jellyfin's new-library image allowlist, so a plugin by that name would
start ticked where every other plugin starts unticked. A name with `<`, `>` or `"` in it is refused
too: the web client's image dialog puts it into the page as it is.

The rank changes what a plugin's answer can do to the data, not what the plugin can do:
the sandbox is the same (no filesystem, network only through `http-fetch` and the
declared egress, the memory and time limits, the capability-gated host API), and the
scanner, not the guest, applies the answer. Rank a plugin first only if you trust its
data over TheMovieDb's.

> **Contract change (unreleased, same `ferrofin:plugin@0.5.0` world):** earlier builds
> applied a plugin's answer *supplement-only*, after every built-in provider, so it could
> never replace a value a built-in provider supplied. The WIT types did not change, so
> components built against 0.5.0 load and run unchanged; what changed is how the host
> folds their answers — at the plugin's position in each library's saved order. That
> position is often the top: a library saved before the plugin existed lists it first in
> jellyfin-web, and enabling it saved it there. Such a plugin now wins every field it
> answers on the next refresh that asks the providers, though nobody moved it. A plugin
> below the built-in providers, or one the order leaves out, keeps filling their gaps (its
> studios and tags now join theirs) — except for seasons, where one the order leaves out
> runs first — and in a library of another language its overview and tagline still
> replace an English one from OMDb or TheAudioDB. A library created from the dashboard
> now starts every plugin unticked. See `docs/UPGRADING.md`.

<a id="identify"></a>
A named provider can also **answer the Identify dialog**, with the optional `remote-search`
export (contract 0.6.0). It is not part of the `plugin` world: a plugin that has it includes the
`identify` world too, in a world of its own, as [`examples/wasm-hello`](../examples/wasm-hello/src/lib.rs)
does (`wit_bindgen::generate!` then needs `generate_all`).

- It is asked about the kinds in its `supported-kinds` that Identify can search for: movies,
  trailers, series, box sets, music videos, artists, albums, people and books. Seasons and episodes
  have no Identify search of their own, in Jellyfin either. As for a refresh, a library that has the
  plugin unticked does not ask it (unless the client asks for disabled providers too, as in Jellyfin).
- It is given the kind, the title, the year and the external ids typed, and the server's metadata
  language and country, or those the client names. It answers with at most 50 results, each a title, a year, a description, a
  premiere date, a poster and at most 50 external ids. The results stand among the other providers',
  at the plugin's rank and under its provider name.
- Picking a result gives the item its ids, then refreshes it with that plugin's `metadata-lookup`
  first, whatever its rank. The item's title, description and the rest come from that lookup, not from
  the result.
- An error, a trap, a late answer or a disabled plugin leaves the other providers' results as they
  are. They wait for a plugin that is busy, with a task say, at most as long as one of its calls may
  take (`FERROFIN_WASM_CALL_TIMEOUT_SECS`); it is then left out of that search.
- **Only an administrator's search asks plugins.** Jellyfin lets any signed-in user call these
  searches, and asks its plugins then too. Here a plugin answers as in the background, for no user,
  so what it says is not held to what that user may see.

<a id="media-sources"></a>
**Subtitles, lyrics and similar titles** (contract 0.6.0). A named plugin can also be a source of each of
these, with three more optional worlds that it includes as it includes `identify`: `subtitles`
(`subtitle-search`, `subtitle-download`), `lyrics` (`lyric-search`, `lyric-download`) and `similar`
(`similar-lookup`). It shows under the name in `provider-info`. A `similar` source is asked for the kinds in
`supported-kinds` only, and declaring them also lists the plugin among the metadata downloaders for those
kinds; a plugin that is only a source of subtitles or lyrics leaves them empty.

- **Where it is asked.** For subtitles: the subtitle search of a movie or an episode, and the downloads of
  missing ones, in a scan and by the *Download missing subtitles* task. For lyrics: the lyrics search of a
  track, and the *Download missing lyrics* task. For similar titles: an item's *More like this*, for the
  kinds in `supported-kinds`.
- **Each library decides** which sources its missing subtitles and lyrics are downloaded from, and which
  name similar titles. Its settings list the plugin among the subtitle downloaders, the lyric providers and
  the similarity providers, behind the built-in one, to turn off or to move. As in Jellyfin, a new subtitle
  or lyrics source is on in every library until it is unticked, a similarity provider is off until it is
  ticked, and a search by hand asks every source, an unticked one too. Disabling the plugin stops them all.
- **What it is told**: the title, the year or the album and artists, the season and episode numbers, the
  length and the external ids. For subtitles also the language, the file's name, its size and its
  OpenSubtitles hash; for lyrics the file's name. Never the folder the file is in.
- **What it answers**: at most 50 results a search, each with an id of its own choice (up to 512 bytes),
  which comes back in the download. The server writes the result's provider name itself, wraps the id, and
  leaves out a subtitle in a format it would not store. A download is held to
  `FERROFIN_WASM_WRITE_CONTENT_MB` (default 2 MiB) and stored as an uploaded subtitle or lyrics file is; so
  is all the lyrics text the plugin sends for one search.
- **Similar titles are ids** (`Tmdb`, `Imdb`, …) with a score, at most 100. The server shows the items of
  its library that have them and that the viewer may open. It keeps an answer for a week from when it first
  shows, whoever looks, one that names nothing for a day, and does not repeat a failed lookup for 10
  minutes. A page waits 2 seconds at most for each plugin: a later answer shows the next time, and while the
  plugin works on one item no other page waits for it.
- **It acts for nobody.** The one searching may be any user allowed to manage subtitles or lyrics, and the
  page may be opened by anyone, so in these calls every function that reads an item or a user is refused,
  whatever the plugin declares.
- An error, a trap, a late answer or a disabled plugin leaves the other sources' results as they are.

<a id="plugin-artwork"></a>
**Artwork** rides the `remote-images` export of a **named** plugin (one with `provider-info`). The
plugin offers image addresses, never bytes; the server picks and downloads them.

- `image-types` in `provider-info` says what it can supply for its `supported-kinds`, by Jellyfin's
  names: `Primary`, `Backdrop`, `Logo`, `Thumb`, `Banner`, `Art`, `Disc`, `Box`, `BoxRear`, `Menu`
  (contract 0.6.0). A library's *Image fetchers* list a plugin only when it declares some, and the
  library's settings then offer each of those types. A plugin that declares none is never asked. One
  built for 0.5.0 counts as declaring `Primary` and `Backdrop`, all it was ever asked for.
- A library scan and a refresh ask it at its place in the library's image fetcher order, and only
  when the item can still take an image of a type it declares: a type turned off in the library's
  settings, or one the item has, is no reason to ask. It is told what `metadata-lookup` is told: the
  item with its numbers and external ids, its series' ids, and the library's language and country.
- It answers with the best image of each type first, at most 50 of a type. One in the library's
  language still goes before an English one, then one without a language, then the rest. The library's
  limits decide as for the built-in providers: one image of each type, backdrops up to the set number, none
  narrower than the set minimum width (an image whose width the plugin does not give is not judged).
- The server downloads the first that fits, through that plugin's declared egress
  (`FERROFIN_WASM_IMAGE_DOWNLOAD_MB` cap, default 20; `FERROFIN_WASM_IMAGE_TIMEOUT_SECS` timeout,
  default 30; redirects off, private addresses refused). An undeclared image host is refused before
  DNS. When an address gives no image (a 404 or a 403, a redirect, a file that is not a recognizable
  image, one over the cap) the next is tried; when the server fails (a timeout, any other error) the
  type is left for the next refresh.
- **An administrator can also pick one by hand.** An item's image dialog names the plugin among the
  sources, whether or not the library ticks it, and lists its images at its place in the library's
  image fetcher order. Unless all languages are asked for, an image shows only when its language is
  exactly the item's preferred one, is `en`, or is not given. It is asked again each time the dialog
  loads, but only for an administrator: it answers for no user, so what it says is not held to what
  somebody else may see. A plugin that fails, or gives no answer in `FERROFIN_WASM_CALL_TIMEOUT_SECS`
  (a busy one, say), lists nothing that time.
- The picked image is downloaded as any other provider's, under the server's own limits. One at a
  private address is refused unless [`image_private_http_allow`](CONFIG.md#remote-images) lists it,
  whatever the plugin itself may contact.

> **Upgrade note (0.5):** per-library fetcher enforcement is new, and this release also
> advertises five fetcher names that older Ferrofin builds did not (TheTVDB, FanArt,
> MusicBrainz, TheAudioDB, Embedded Image Extractor). A library whose options were last
> saved by an older build cannot have those names in its saved checked-lists, so they
> stop running for that library after the upgrade. One-time fix per library: open its
> settings in the dashboard and hit **Save** — the UI re-saves the full current list.
> Libraries migrated from a real Jellyfin database are unaffected (the names match), as
> are libraries created after the upgrade.

<a id="item-links"></a>
**Links on item pages (`set-item-links`, contract 0.6.0)** — a plugin puts links beside those to
IMDb and TMDB, in every client that shows them. It hands over templates and the server fills them in,
so no plugin code runs when somebody opens a page.

- A link has a name (at most 40 characters), the item kinds it is for (none = all), the external id
  it is made of (`Tmdb`, or the plugin's own) and an address with `{id}` where that id goes:
  `https://example.org/movies/{id}`. Only items that have the id get the link, and only when it is at
  most 512 bytes. The server percent-encodes it.
- Give several links the same name to try one id after another: an item gets the first of them it has
  the id for (Simkl's link is made of the IMDb id, else the TMDB id, and so on). A built-in link of
  that name, or another plugin's, does not count.
- An address must be `https` on a fixed host, at most 500 bytes, with `{id}` once and not in the host.
  It takes no user name, only ASCII, and no spaces, quotes, backticks, backslashes, angle brackets or
  other braces. A name takes no `<`, `>` or `"`, no control characters and none that turn the direction
  of text, and neither does the name of the external id (at most 40 characters too). An item kind has
  to be one Ferrofin knows. At most 20 links per plugin. A list with a link that breaks a rule is
  refused whole, and the links before it stay.
- Each call replaces the plugin's whole list; an empty one removes it. The links are saved with the
  plugin's state, so they are back after a restart before the plugin has run. They are the same for every
  user, and gone at once when the plugin is disabled or uninstalled, or has failed for good.
- It needs the group `page-rules`. A plugin sets its links in a task, an event or a signed-in
  person's request, not while it loads.

<a id="hidden-details"></a>
**Spoilers (`set-hidden-details`, contract 0.6.0)** — a plugin hides titles, descriptions, the cast,
chapter names and pictures of what a user has not watched yet: that user sees "Episode 5" and no description in
every client, and blurred pictures in those that send a picture's tag back when they load it, as the web
client does. Everybody else sees the real ones. It hands over a list of rules per user and the server applies
them, so no plugin code runs when somebody browses.

- A rule names an item and any of five things to hide:

  | Flag | What goes |
  |---|---|
  | `title` | The title, the original and the sort title, and the names of its files, versions and trailers. A search does not find it, by any word. |
  | `description` | The description and the tagline. |
  | `cast` | Everybody in it and who made it. |
  | `chapters` | The names of its chapters, which become "Chapter 1", "Chapter 2". |
  | `images` | Its pictures, those of its chapters and those it borrows from its season are blurred: colours and large shapes are left, no face and no writing. Those of its series stay. The seek bar has none of its own; the web client shows those of the chapters there. |

- A movie or an episode is hidden itself, a movie with its other versions, and both with their extras and
  trailers. A season or series stands for everything in it, its extras and trailers too, and is not hidden
  itself, because the user picked it from a list and has to find it there.
- The plugin does not choose what is shown instead. It is "Movie", "Season 2", "Specials" or "Episode 5", in
  English. An episode without its title names its season by number too. A trailer is "Trailer", another extra
  "Video", and a file "Version 1 (1080p)".
- The server blurs a picture itself, once per size, and keeps the result in its image cache beside the real
  one; the file in the library is never changed. One it cannot draw (an SVG) is missing for that user
  instead. The answer carries a picture's tag with `-blurred` at the end, and the client sends the tag back
  with the request for the picture: that is how the server knows what to send, and why the real one shows as
  soon as the item is watched.
- It holds wherever that user would read it, not only on item pages: search and its suggestions, the version
  and track menus, "Because you liked …", the activity log, and what other people are playing. Two people who
  look at the same device each see it by their own rules.
- Playing does not change. Files keep their ids and tracks, and an audio or subtitle track loses its title
  only when that has the item's title in it, and always in an extra. An app that opens the files itself
  instead of asking the server (Kodi with direct paths) cannot open a hidden item, because its path is a file
  name.
- An item shows once the user has watched it, and hides again when they mark it unwatched. An extra shows with
  the film, episode, season or series it belongs to; a season or series counts as watched once all of it is.
  Administrators see no more than others: a rule for one hides from them too.
- Each call replaces the plugin's list for that user; an empty one shows everything. At most 5,000 rules per
  user. What several plugins hide adds up. The rules are saved with the plugin's state, so they are back after
  a restart before the plugin has run, and they stay when it crashes or fails for good. They end while it is
  disabled, and once it is uninstalled. A plugin that cannot be loaded at the start of the server hides
  nothing until it loads again. The rules count towards the size of the plugin's state: 5,000 take about 200
  KB.
- **Editing a hidden item is safe.** When an item is saved, the title it is shown under and empty texts are
  not stored over the real ones, whoever saves it, as long as the item is hidden from anyone. So a hidden text
  cannot be emptied in the metadata editor, only replaced. A hidden cast is the same: an empty one is not
  stored, but adding a person there replaces everyone who was not shown. That also holds while the plugin
  is disabled, and until the server restarts after it is uninstalled: somebody may have opened the editor
  before.
- It keeps a spoiler out of sight and is **no access control**. Anybody who asks for a picture without its tag
  gets the real one, as anybody can who knows the item's id, and so does an app that leaves the tag out. The
  cover the server makes for a library, collection or playlist out of the pictures in it is not blurred, and
  a watched episode still shows its season's. Lists are still sorted by the real title and picked from by how
  it starts, the activity log can be filtered by it, the list of somebody's films and episodes still has the
  hidden ones, and the list of the people in a season or a library still names everybody. The address of a
  remote file, tags and external ids stay. A download has its file's name. Searching for subtitles or with
  Identify shows names and pictures from outside. Plugins read the real texts and pictures, the one that
  hides them too.
- It needs the group `page-rules`. In a user's web request a plugin hides only from that user; in an
  administrator's, a task or an event, from anyone.

<a id="badges"></a>
**Badges on posters (`set-badges`, contract 0.6.0)** — a plugin puts short texts such as "4K", "HDR" or "8.1"
on the poster and the thumbnail of an item, for every user. Ferrofin draws them, white on a dark box, when it
sends the picture; the file in the library is never changed, and no plugin code runs when somebody browses.

- A badge is a text of at most 12 characters and a corner of the picture; an item has at most 4 from one
  plugin. Those of one corner are stacked, the first at the edge. Size, font and colour are Ferrofin's, the
  same for every plugin, and a long text is drawn smaller, so that two corners never meet. Clients draw marks
  of their own over a poster: the web client has its tick for "watched" at the top right and the number of
  versions at the top left, so the bottom left is the safest.
- The font is Noto Sans Bold: Latin, Greek and Cyrillic letters, digits and signs. A character it does not
  have, such as an emoji or a Chinese one, is left out, and a badge with nothing else is not drawn.
- Each call names the items that change: what it gives for an item replaces what the plugin had on it, and an
  empty list removes that. All other items keep theirs. At most 50,000 items per call and per plugin. A call
  that breaks a rule changes nothing.
- The picture is made once per size and kept in the server's image cache, beside the one without badges. The
  tag of a picture changes with its badges, so a client loads the new one as soon as it loads the item again:
  the web client within a minute. An app that asks for a picture without its tag gets it without badges.
- Backdrops, logos, chapter pictures, people, GIFs and SVGs have none, nor does a picture sent less than 120
  pixels high, where they could not be read. Live TV shows a picture it borrows from a channel or a series
  without them. On a picture [hidden from a user](#hidden-details) they are drawn over the blur, so a badge
  should not give away what happens.
- The badges of several plugins are all drawn, as long as their corner has room, which is half the height of
  the picture. They are saved with the plugin's state and count towards its size: 20,000 items with the same
  few badges take about 0.8 MB. They are back after a restart before the plugin has run, stay when it crashes
  or fails for good, are not shown while it is disabled, and are deleted when it is uninstalled.
- It needs the group `page-rules`. A plugin sets badges in a task, an event or an administrator's web request,
  not in another user's: a poster is everybody's. Nor while it loads.

<a id="messages"></a>
**Messages (`send-message`)** — a plugin built against 0.6.0 can show a short text on people's
devices: on those of one user, or on every device that plays something now. It returns how many
devices took it.

- Ferrofin puts the plugin's name in front of the title and of the text, so a message cannot pose as
  the server's. Both, because some apps show only one: the web client's popup leaves the title out.
  A plugin whose name has no letter or digit cannot send any.
- It is plain text on one line: line breaks become spaces, and the web client shows markup as it is
  written. The title is cut at 100 characters and the text at 500. An empty text is an error.
- It is asked to stay for 3 to 30 seconds. The web client shows its popup for 3 whatever it is asked.
- Only devices connected now whose app takes remote control and shows messages get it. Nothing is kept
  for later.
- A plugin sends at most 30 messages a minute; the next is an error.
- During a signed-in user's web request it reaches only that user.
- It needs the group `messages`.

<a id="own-lists"></a>
**The plugin's own lists and tags** — a plugin can keep collections for everyone, playlists for one
user, and tags on items. Ferrofin records what each plugin made, where the plugin cannot write, and
refuses it everything else:

| Function | What it does | In a web request |
|---|---|---|
| `create-collection`, `update-collection` | Makes a collection, adds and removes items (at most 1,000 a call) | For a user who may manage collections |
| `update-own-collection` | Sets its name, sort name, description (10,000 characters) and poster (JPEG, PNG or WebP, 5 MiB), or gives it all its items (5,000) in the order clients show | For an administrator |
| `create-playlist`, `update-playlist` | Makes a playlist that belongs to a named user, renames it, or gives it all its items (5,000) in order | For that user |
| `delete-own-list` | Deletes one of its lists, never what is in it | For a user who may manage collections; a playlist, for its user |
| `set-own-tags` | Gives up to 1,000 items a call the tags it wants on them (20 each, of 100 characters), and takes its former ones off | For an administrator |

- All but the first two need a plugin built against 0.6.0, and all need the group `own-lists`.
- A playlist holds only what its user may open; anything else is an error. So is a series, album or other
  folder: the plugin names the episodes or tracks. Its user can rename it, share it or delete it like any
  other.
- A poster is decoded before it is saved, under the server's own limits on images. A broken or oversized one
  is an error.
- **Deleted stays deleted.** Once somebody deletes a list, every call on it is an error that starts with
  `gone`, also when a new list has the same name. Ferrofin never makes it again; a plugin should take it
  as a no. A list whose "date added" somebody changed also counts as gone, and so does a playlist its
  user may not open any more. After `delete-own-list` a list is off the record: what somebody makes under
  its name then is theirs, and refused as such.
- What an administrator locked stays: a collection keeps a locked name or description, a locked collection
  its texts and poster, and an item whose tags are locked gets none. A plugin's playlist has no such lock.
- A collection a plugin made before Ferrofin recorded when is known by its id alone until the plugin next
  uses it. If somebody deleted it before that and made one of the same name, the plugin takes it for its own.
- A tag somebody else added is never taken away, even one the plugin wants too. Tags also carry parental
  controls, so a tag that is allowed or blocked for any user is refused, and once it is, the plugin
  cannot take it off either. By trying tags, a plugin can find out which ones those are.
- An uninstalled plugin's lists and tags stay. They are the server's now: delete them as you would your
  own.

<a id="refresh-and-activity"></a>
**A refresh and a line in the activity log (`refresh-item`, `log-activity`)** — for plugins built against
0.6.0, in a task, an event or an administrator's web request:

- `refresh-item` queues what "Scan for new and updated files" does for one item: it looks for what is new
  and replaces nothing. A series, season, album, artist or photo album (a folder of a photo library) goes
  with what is in it; a library or a plain folder is an error.
- `log-activity` adds a line to the activity log on the dashboard. Ferrofin puts the plugin's name in front.
  Both texts are one line of plain text, cut at 100 and 500 characters.
- Each is limited to 60 an hour, also across a crash of the plugin, and needs `library-background` outside
  an administrator's request.

**Scoped writes (the 0.5 write family)** — all collaborator-armed, denied during load,
and size-capped:

- **`set-user-data`** — updates a named user's watch state for an item that user may open: played,
  favorite and resume position, and since 0.6.0 when they last played it, how often, and whether they
  like it (`like`, `dislike` or `clear`). During a user's web request, only that user's. A field left
  out keeps its value, and none is worked out from another: `played` alone sets no date and no count.
  A date still to come is refused.
  TRUST NOTE: elsewhere this mutates **real watch state for ANY user** — the strongest
  write a plugin has (it exists for scrobble-sync plugins like Trakt). Each plugin call that
  writes logs one info line with the plugin named and the number of writes, and each
  write is logged at debug with the plugin, user, and item named; install plugins that
  declare it in their documentation and that you trust. A finer-grained per-plugin
  grant is planned (same status as the egress-`*` UX).
- **`write-lyrics` / `write-subtitles`** — save a file beside the media or in the
  server's metadata folder, as the library is set
  (payload ≤ `FERROFIN_WASM_WRITE_CONTENT_MB`, default 2 MiB). A saved subtitle
  queues the item's refresh, whose probe lists it as a stream. The host sanitizes the
  file name: the format is allowlisted to real lyric/subtitle extensions and the
  language reduced to a plain tag, so a plugin can never choose a path or drop a
  scanner-authoritative file (`.nfo`, `.strm`) next to your media.
- **`create-collection` / `update-collection`** — see [the plugin's own lists](#own-lists).
- **`extract-subtitle-track`** — one embedded subtitle stream as SRT bytes
  (≤ `FERROFIN_WASM_SUBTITLE_EXTRACT_MB`, default 10 MiB), same host-owned,
  item-addressed pipeline and shared decode budget as the other extraction functions.

Each plugin runs on its own runtime thread under an enforced
per-call deadline (`FERROFIN_WASM_CALL_TIMEOUT_SECS`, default 30 s) and linear-memory cap
(`FERROFIN_WASM_MEMORY_LIMIT_MB`, default 128 MiB). The deadline also holds while the guest
waits on a WASI clock (`std::thread::sleep`, `poll`): the wait is cut to the time the call
has left. So do `http-fetch`, the extraction functions and the library reads: one still
waiting when the call's time is up is cut there, and the call fails as an overrun. A trap or
overrun fails that one call
and the instance is rebuilt; three consecutive failures trip a circuit breaker that
sidelines the plugin until restart. A guest is not told that its task was stopped: a
`run-task` or `scan-media` call in progress goes on to its end or its deadline, and one
still queued, a [step](#tasks) after it among them, is not made. A call still stuck in a host function
`FERROFIN_WASM_CALL_GRACE_SECS` (default 10 s) past its deadline disables the plugin until
restart at once, and its thread is abandoned; the same watch skips a plugin stuck while
loading at startup and refuses one stuck during install validation. The server never goes
down with a plugin.

### What the sandbox does — and does not — protect against

Be precise about the security model; both halves matter.

**What a WASM plugin can never do**, no matter how malicious, because the sandbox has no
way to express it: open, read or write **any file** itself (your media, `system.json`, the
SQLite database with its password hashes, host SSH keys — nothing); open **its own network
connections**; execute host code, spawn processes, or read server memory; exceed its memory
and CPU-time limits; or take the server down (traps are contained, repeat offenders are
sidelined). This is the catastrophic tail of the traditional full-trust plugin model —
where any installed plugin runs with the server's own privileges — and it is gone entirely.

**What the capability surface deliberately grants**, and therefore what a malicious plugin
could still abuse. Each item needs the [access group](#declared-access) named with it, which
the plugin has to declare; one built for 0.5.0 has whatever it uses. While it answers a web
request, a plugin is also held to [what that caller may reach](#who-a-plugin-acts-for), and
within that it reads the library without a group: for an administrator, all of it.

- **Your library** (`library-background`; the media itself: `media-content`). `query-items`
  answers the catalog (titles, descriptions, ids, filesystem paths): for a user only what they may
  open, for the server everything on it. `item-details` adds who is in an
  item and what its files are. [What surrounds it](#around-an-item) adds its segments, lyrics,
  collections and the playlists open to everyone, or in a user's own request those that user may
  open. The analysis functions hand out the media itself,
  decoded, for any item: its audio, still frames and subtitle text; `item-image` its pictures, a
  photo in a photo library among them. A named provider is also told, without a group, of the items it
  is asked about: in a refresh, and in every administrator's [Identify](#identify) search of its kinds,
  picked or not, with the title, year and external ids in it (the dialog starts from the item's own),
  and whenever an administrator opens the [image dialog](#plugin-artwork) of an item of its kinds.
  A [source of subtitles, lyrics or similar titles](#media-sources) is told, without a group, which video,
  track or item each search and each missing-subtitle or missing-lyrics download is for, with its title,
  external ids and file name (a subtitle source the file's size and hash too). A search by hand tells it
  even in a library where it is unticked. Where it is ticked for similar titles, it is told the title, year
  and external ids of an item whose page somebody opens. It is not told who.
- **Who watches what** (`now-playing`, `users`; from the library: `library-background`).
  `PlaybackStart`, `PlaybackProgress` and `PlaybackStopped` name the
  user, the device, the client, the item and the position. `SessionStarted`, `SessionEnded`
  and `AuthenticationSucceeded` carry the session: the user, the device's name and id, the
  client, and the address it connects from. `AuthenticationFailed` carries the name tried, which
  can be a password typed into the wrong field. `UserUpdated` carries a user's id and nothing else;
  the events of an account created, locked, deleted or given a new password carry its id and name.
  `UserDataSaved` tells, as it happens, what every user watches, likes and marks as favorite.
  `users` lists every account by name, with who administers the server, and `now-playing` who
  plays what in which app, without a device or an address.
  `query-items` and `next-up` also tell it,
  for any user, what they have watched, how often and when, and what they liked, marked as
  favorite or left unfinished, including from before it was installed. Without a group,
  `caller-limits` tells a page whether the person asking has library, rating or tag limits: enough
  to guess that an account is a child's.
- **Changes to your data.** Any user's watched state, favorites, likes, resume position, play counts
  and dates (`watch-state-write`), for the items that user may open; an item's metadata (its title,
  dates, cast and parental rating among it),
  its [artwork](#plugin-artwork) of any type, and the photo and external ids of the people in its cast, when a refresh asks the
  plugin for them (a named provider is asked in the libraries whose settings enable it; one that
  names no provider is asked for the metadata of every item, which needs `library-background`);
  the ids of an item whose [Identify](#identify) result from the plugin you pick;
  lyrics and subtitles, which the server saves as files, beside the media
  if the library says so, and its own media segments (`media-content`); its own collections and playlists,
  and tags it adds to any item (`own-lists`; a user's playlist can appear without them asking for it).
  A refresh of an item, and lines in the activity log that start with its name (`library-background`).
  Without a group: the subtitles and lyrics you or the download tasks take from a
  plugin that is a [source](#media-sources) of them.
- **Links on item pages** (`page-rules`), seen by every user and named as the plugin likes: one may
  look like a site you know and lead to another. Whoever follows one tells that site their address, the
  item's external id and anything else the plugin wrote into the link, such as something it read. Links
  may lead to any host, whatever egress the plugin declares. They run nothing in the page.
- **Hidden titles, descriptions, cast, chapter names and pictures** (`page-rules`). A plugin can hide those of
  any movie or episode from any user, an administrator too, until they have watched it, but not choose what is
  shown instead. That user does not find it by a search either, and reads "Episode 5" in the activity log and
  for what others play. Nothing is changed on the item, and disabling the plugin shows everything again.
- **Badges on posters** (`page-rules`). A plugin can write up to four short texts of its choice on the poster
  and thumbnail of any item, for everybody, in the clients that send a picture's tag back. Nothing is changed
  on the item or its files, and disabling the plugin removes them.
- **Messages on people's devices** (`messages`). A plugin can put a text of its choice on the screen of
  any user who is connected, up to 30 times a minute. Each starts with the plugin's name, which the
  plugin chose, and may ask for anything, such as to open a site: it runs nothing and has no link to
  press. The count it gets back tells the plugin whether a user is connected, and how many devices
  play something.
- **When it runs** (without a group). A task can come with a [schedule](#tasks), so a plugin you never
  started by hand runs by itself, from the first start of the server with it, and uses what it has
  access to then. A long task may go on for as long as it says it moves on. The schedule is on the
  *Scheduled Tasks* page, where you can change it, remove it, stop a run or set its time limit.
- **Ways to pass it on.** These need no group. `http-fetch` sends a request on the plugin's behalf (destination
  logged, body bounded), and the server fetches the cast photos and the artwork a plugin names, by
  addresses the plugin chose. The poster of an [Identify](#identify) result and the images it lists in the
  [image dialog](#plugin-artwork) are loaded by your browser, from a host the plugin may contact: that
  host sees your address. The server rewrites their addresses so that they cannot put anything else
  into the page. And the plugin answers its own URLs, `/Plugins/{id}/web/…`, which need
  no sign-in unless the plugin asks for one (`web-access`): it can hand anything above to whoever
  asks there.

So a hostile plugin could pass on your movie list, or what your users watch and from where.
**Requests the server sends for a plugin go only to destinations it declared in its own
auditable egress allowlist**, or ones you listed for it: read the plugin's `egress = [...]`
before installing, and treat a `*` declaration as the plugin asking for the whole internet. That list
does not bind a plugin you granted the whole network (its id alone, or `*`, in
`FERROFIN_WASM_PRIVATE_HTTP_ALLOW`), and it covers neither the plugin's own URLs nor its
scripts in the browser (below).

By default `http-fetch` is refused for **private, loopback, link-local, and CGNAT
destinations** (your LAN, cloud metadata services, Tailscale/tailnet ranges, Ferrofin
itself), which
removes the server-as-network-pivot risk; let a plugin reach one of them with
`FERROFIN_WASM_PRIVATE_HTTP_ALLOW` (`<plugin id>=192.168.1.20`; [`CONFIG.md`](CONFIG.md) lists
the forms). A plugin id alone, or `*`, opens the whole network to it: keep that for a plugin
you would trust with your router's settings page.
The private-address check also **pins the vetted addresses on the connection
itself** (the request resolves to the addresses that were checked, not a second
DNS answer), closing the classic DNS-rebinding TOCTOU. When the server's
environment sets an HTTP proxy (`HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY`), the proxy
resolves the destination itself: the check then runs on the server's own DNS answer before
the request is sent, and a host the server reaches directly (one `NO_PROXY` lists, or of a scheme
no proxy variable covers) is checked again, and pinned, when the server connects to it. (Referencing plugins by
UUID in the allowlist is acknowledged UX debt — accepting plugin names is a
planned improvement.)

**Web transforms are JavaScript injection into EVERY user's browser.** A
plugin's declared `web-transforms` (group `web-scripts`) rewrite served jellyfin-web files for all
users — a strictly larger grant than settings pages (admin-only) or plugin
routes (opt-in fetches). It is the single strongest reason to install only
plugins you trust; a disabled or uninstalled plugin's transforms stop
applying at once, and enabling a plugin starts them, with no restart.
The compiled-in [JavaScript Injector](#javascript-injector) grants the same
reach to the scripts an administrator saves: they run in every user's browser
with that user's session, and only an administrator can save one.

**Settings pages are outside the sandbox.** A plugin's `config-pages` HTML/JS
executes in the **admin's browser with the admin's session** — the same trust
model as every Jellyfin plugin page, and the WASM sandbox does not apply to it:
a malicious page could drive any admin API your session can, whatever access the plugin
declares. The synthesized
fallback page is host-authored (guest strings are escaped), so a plugin that
ships no page adds no browser-side surface.

The one-line summary: **the sandbox protects the machine and the server; it does not hide
your library or your users' viewing from a plugin, and a plugin's settings page and web
transforms run outside it, in your browser and your users'. It does not make strangers
trustworthy.** Install plugins you have some reason to trust.

**What the memory limit means (and costs).** The 128 MiB is a **per-plugin ceiling, not an
allocation**: it is the point past which a plugin's `memory.grow` is refused (and the size
past which an `http-fetch` response is rejected). Nothing reserves that memory. With no
`.wasm` file in `plugins/` the server boots without any of the WASM runtime: no engine, no
thread, no plugin HTTP client (the `idle_host` test checks it). An install builds an engine
to check the download and drops it after; the HTTP client that check needs is built on the
first install and kept. Measured real usage once a plugin is installed (printed by the
`wasm_hello_guest` test on every CI run): the **first** loaded plugin pages in wasmtime's
JIT machinery, ~58 MiB **once per server process**; each **additional** plugin adds only a
few MiB (the 49 KiB reference plugin measures ~6 MiB as an upper bound). So ten
well-behaved plugins cost on the order of 120 MiB total — not 10 × 128 MiB. Raise the
limit only for plugins that legitimately hold large working sets (e.g. interpreter-language
guests bundling their runtime).

Plugins receive server events (`LibraryChanged`, `PlaybackStart`, task completions, …; the
ones about people only with [their group](#declared-access)) through the `on-event` export via a bounded per-plugin queue
(`FERROFIN_WASM_EVENT_QUEUE_CAPACITY`, default 256) — a slow guest loses events rather
than slowing the server; the database, not the event stream, is the source of truth.
The server log says how many a plugin lost (`wasm plugin event queue full; events dropped`): at
the first one, then at most once a minute, with the next event it is sent. An event that happens
while the server restarts reaches nobody: a plugin that must not miss a change also catches up in a
task.

| Event | When | Payload |
|---|---|---|
| `LibraryChanged` | Each batch of library changes the server announces (scans, metadata edits, deletions, playlists and collections), unfiltered by user, `LibraryUpdateDuration` seconds after its first change, as Jellyfin's `LibraryChangedNotifier` sends them; at most 2000 items | `ItemsAdded`, `ItemsUpdated`, `ItemsRemoved`; the folders they are in, `FoldersAddedTo`, `FoldersRemovedFrom` and `CollectionFolders`; `IsEmpty`. The ids are without dashes |
| `PlaybackStart`, `PlaybackProgress`, `PlaybackStopped` | Each report of a client. A playing session also has a `PlaybackProgress` once a second in between, with `IsAutomated` true and an estimated position: a plugin that counts or records reports skips those | The session, the item, the position, `IsPaused` |
| `SessionStarted`, `SessionEnded`, `AuthenticationSucceeded` | A device connects, leaves or signs in | The session |
| `UserDataSaved` | What a user watched, liked or marked as favorite is stored. Not for a player's progress reports, and not to the plugin whose `set-user-data` stored it | `UserId`, `ItemId`, `Reason` (below) and what is stored now: `Played`, `PlayCount`, `PlaybackPositionTicks`, `LastPlayedDate`, `IsFavorite`, `Likes` |
| `UserUpdated` | A user's name, permissions, library access or parental limits change, so a plugin that keeps what a user may see reads it again. Not when an LDAP sign-in makes a user an administrator, or no longer one, nor when an account is locked, which is a `UserLockedOut` | The user's id alone, as a JSON string |
| `UserCreated`, `UserPasswordChanged`, `UserLockedOut`, `UserDeleted` | An account is created, gets a new password, is locked by too many failed sign-ins, or is deleted | `UserId`, `UserName` |
| `AuthenticationFailed` | A sign-in is refused | `UserName`: the first 256 characters of the name tried, which anybody may type; the provider's name when a single sign-on fails before it names anyone |
| `PluginInstalled`, `PluginUpdated`, `PluginUninstalled` | An administrator installs a plugin, installs it over an earlier one, or uninstalls it. It takes effect at the next restart | `PluginId`, `Name`, `Version` |
| `PendingRestart` | The first change since the server started that needs a restart | None |
| `TaskCompleted`, `RefreshProgress` | A scheduled task ends; a library refresh moves on | The task's result; the library and its percentage |

The `Reason` of a `UserDataSaved` is `PlaybackStart`, `PlaybackFinished`, `TogglePlayed` (watched
or unwatched by hand, and each other version of a video when one is marked or finished),
`UpdateUserRating` (a favorite or a like), `UpdateUserData` (a client's own edit) or `Import` (a
plugin's write). A plugin that syncs with another service can tell what a
person did from what another plugin copied. It should not answer an `Import` with a write: another
plugin may answer that one, and neither would stop.

A plugin built for 0.5.0 is sent the events there were then: `LibraryChanged`, the playback and
session events, `AuthenticationSucceeded`, `UserUpdated`, `TaskCompleted` and `RefreshProgress`.

Authoring: any language that targets the WASM component model. **Start from the
template**: [`ferrofin-plugin-template`](https://github.com/mangoleaf/ferrofin-plugin-template)
is a ready-to-build Rust skeleton with the toolchain, target, WIT bindings and a
`build.sh` already wired, and its CI publishes a plugin-repository manifest
(`https://mangoleaf.github.io/ferrofin-plugin-template/manifest.json`) you can point a
server at to install it from the dashboard. Separately, `examples/wasm-hello/` in this
repo is the **conformance guest** for the end-to-end host test
(`crates/ferrofin-wasm/tests/wasm_hello_guest.rs`): it binds the server's own WIT and
implements every export, and CI compiles it from source on every run so the contract
cannot drift silently. It is a test fixture, not a starting point. `.wasm` artifacts are
never committed to this repo.

### Contract versions

A plugin is built against one version of the `ferrofin:plugin` contract, and Ferrofin runs
plugins of several versions side by side. This server supports **0.6.0** and **0.5.0**.

- **The support rule:** the newest version and the two before it. Each stays supported for at
  least two feature releases, however fast newer ones follow; only a security problem that
  cannot be fixed inside a version ends it sooner.
- **What gets a new version:** a change that would stop built plugins from loading (a changed
  type or function, a new required export). A new host function, or a new export a plugin may
  leave out, does not: it is added to the newest version. A plugin that uses one needs a
  Ferrofin release that has it. Older versions gain nothing more.
- **Nothing in a released version changes or goes away.** Each is kept as last released at
  `crates/ferrofin-wasm/wit/<version>/ferrofin-plugin.wit`; `wit/ferrofin-plugin.wit` is the
  newest. 0.6.0 may still change until the first release that ships it.
- **An older version grants nothing extra.** Its plugins run through a layer that only converts
  types, so every check, limit and permission is the same code for every version. A 0.5.0
  plugin's [access](#declared-access) is worked out, because that version could not declare it.

A WASM plugin's description, on its page in the dashboard, ends with its contract version. A
plugin built for a version this server does not support is listed with the status `NotSupported`
and what it needs (a plugin update, or a newer Ferrofin), and none of its code runs. It is listed
under its file name, because its own name is inside the code, and it has no settings page. It can be
uninstalled like any other plugin. *Update Plugins* replaces one that was installed from a
repository with the newest build this server runs, which after going back to an older Ferrofin can
be an older one; a file you copied in by hand is yours to replace.

**Publishing for two versions.** List both builds in the repository manifest, each with its
own `targetAbi`. The catalog, an install and *Update Plugins* take the newest version the server
can run. Give the two builds **different version numbers**, the build for the newer contract the
higher one (`1.4.1` for 0.6.0 and `1.4.0` for 0.5.0, say): under one number they are two sets of
bytes for a version that may already be installed, which the installer refuses. Ferrofin
releases that know only 0.5.0 list both builds and refuse the newer one, so there the older
version has to be picked by hand on the plugin's page; their *Update Plugins* task picks it by
itself.

Proposals for new host capabilities are issues on this repository.

## Non-goals for the WASM tier

- **Authentication providers (SSO/LDAP)** — security-critical surface: they are internal
  plugins (compiled-in extensions, through `Extension::auth_providers`) or core features,
  never sandbox-hosted third-party code.
- **DLNA** — needs SSDP/UDP sockets; the sandbox has no sockets by design.
- **Item mutation/linking** (Merge-Versions-shaped) — item identity stays host-owned;
  plugins contribute metadata, they never restructure the library.
- **Internet channels** (Jellyfin's `IChannel`) — upstream's channel backends are .NET
  plugins; neither tier supplies one, so Ferrofin registers no channels. The
  `RefreshInternetChannels` scheduled task exists for API parity and, like a Jellyfin with
  no channel plugin, hides itself while the channel set is empty. Its 24 h run still does
  upstream's `ChannelPostScanTask` cleanup: the channels an adopted Jellyfin database kept
  from a channel plugin, and their items, are deleted (their media files are left alone).

## Updating installed plugins

The **Update Plugins** scheduled task (`PluginUpdates`, Application category — startup
plus every 24 h, as upstream) keeps runtime-installed WASM plugins current: for each
installed, **enabled** plugin it asks the configured repositories for a newer version
targeting a plugin ABI this server supports and installs it through the same path as
`POST /Packages/Installed/{name}` (HTTPS-only, size-capped download → checksum → component
validation → identity check → staged, restart-required). Compiled-in extensions are never
touched — they ship with the server, and the installer refuses their ids.

Two things to know:

- **This stages new code unattended.** Once a plugin is installed, a *release* the
  repository publishes later is downloaded and staged by the task, without an admin action;
  it activates on the next restart. (Prereleases are never installed this way — the
  unattended path takes releases only. Nor is a version that is already staged and waiting
  for its restart.) Every install gate still applies — HTTPS, size cap, checksum, component
  validation, id match — and a published version is immutable: re-publishing different
  bytes under a version already installed is refused. But the trust decision is "I trust
  this repository", not "I approve this build".
- **An update can widen what a plugin may reach.** A new version declares its own
  public-egress allowlist, and a growth is *logged loudly* (`WARN`), not refused — so an
  unattended update can extend a plugin's network reach with only a log line to show for
  it. If that matters for your deployment, remove the repository and install by hand.
- **The opt-out is per plugin, by disabling it** (or removing the repository). Upstream
  honours an `AutoUpdate` flag in each installed plugin's manifest; Ferrofin's WASM
  artifacts carry no such manifest, so a disabled plugin is what the task skips. Disabling
  takes effect live for tasks, providers, analysis and the plugin's **web transforms**,
  and keeps the plugin installed and inert.

## Community plugins

WASM plugins that other people publish. Ferrofin has not reviewed them and does not vouch
for them. Each row names the repository the plugin installs from and the public hosts it
declares it may reach (`*` means any), so you can judge it before you add it. Adding a
repository trusts its author with every release they publish later: **Update Plugins**
stages new releases without asking (see [Updating installed plugins](#updating-installed-plugins)).

| Plugin | What it does | Repository URL (Dashboard → Plugins → Repositories) | Declared egress |
|---|---|---|---|
| [Webhook](https://github.com/media-servers/ferrofin-plugin-webhook) | Sends playback, library, user and server notifications to Discord, Telegram, Slack, ntfy, Gotify, Pushover, Pushbullet or any HTTP endpoint | `https://media-servers.github.io/ferrofin-plugin-webhook/manifest.json` | `*` (destinations are user-configured) |

To list yours, open a pull request that adds a row. The plugin needs public source, a
repository manifest served over HTTPS, and a release built for the plugin ABI of a released
Ferrofin.

## Roadmap

- **External integrations over REST** — an event push story (webhooks / WebSocket
  subscriptions) for tools that are already separate systems (Jellyseerr-shaped). Planned
  as Tier 2; not part of the in-process plugin model.
