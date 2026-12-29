# Feature status

**Parity: 236 / 412 operations deep-verified against Jellyfin v12.4** (`83d0d0e7f7`), plus
2 compared against an earlier release and owed a re-check, 40 subsystem rows (as of 2026-12-25;
the `contract_superset` test prints the current line).
**Live parity:** the latest release's overview, how many of the requests jellyfin-web makes
Ferrofin answers the way Jellyfin does (identical, in another order, a known difference, filed, new), is in
the root README's [Results](../README.md#answering-like-jellyfin), and every API area on the release's page there.

Ferrofin implements the Jellyfin server API surface, not a subset of it. Every one of the
**412 operations** in the vendored OpenAPI contract is wired to a real handler — there are
**no `501` stubs**. What varies is verification depth and, for a handful of operations, how
faithfully an edge case matches Jellyfin.

**"Deep verified" means the Ferrofin implementation was compared against the upstream
Jellyfin C# for behavioral equivalence.** The record lives in the source:
`handlers::VERIFIED` (one row per operation) and `handlers::VERIFIED_SUBSYSTEMS` (one row per
shared subsystem, which operation rows reference) beside `REAL_ROUTES`, validated by
`crates/ferrofin-api/tests/contract_superset.rs`, which prints the line above
(`cargo test -p ferrofin-api --test contract_superset verified_rows -- --nocapture`). The
release compared against is `UPSTREAM_TAG` / `UPSTREAM_COMMIT` in
`crates/ferrofin-api/src/handlers.rs`, the latest Jellyfin release when the release branch was
cut (the branch keeps it until its release); rows compared
against an earlier pin are listed in `VERIFIED_AGAINST_EARLIER_PIN` until re-checked.

That record is early, so the tiers below remain the broader picture until its count
replaces them. They were last derived from the v2 parity ledger, retired with the v2 suite
on 2026-09-02 (recoverable from git history), which diffed responses at runtime against
Jellyfin 10.11.8: a weaker bar than the C# comparison above.

Transliterated upstream unit tests are a second measure: `scripts/transliteration-coverage.py`,
with `FERROFIN_UPSTREAM_DIR` naming a Jellyfin checkout at `UPSTREAM_COMMIT`, prints per
upstream test project the Ferrofin rstest cases that cite an upstream test next to that
project's `[InlineData]` count (1,833 cases against 2,677 at v12.2, as of 2026-10-19).

Separately, [`gates/bench/`](../gates/bench/README.md) compares response *shapes* against the Jellyfin
release `UPSTREAM_TAG` names each run, on a generated library scanned by a real Jellyfin. That is supporting
evidence, not the parity number — it covers 28 requests and only the fields those requests
happen to exercise.

## Implemented & verified

Checked against a real Jellyfin server by the retired v2 runtime diff:

- **Authentication & users** — `AuthenticateByName`, token auth, QuickConnect, API keys,
  password/policy management, user lockout, PBKDF2 hashes byte-compatible with Jellyfin.
  As in Jellyfin 12, Emby-era credentials (`X-Emby-Authorization`, `X-Emby-Token`) need
  `EnableLegacyAuthorization`, off by default ([UPGRADING.md](UPGRADING.md)).
- **Library** — scan/refresh, **live filesystem watching** (inotify) with debounced,
  path-scoped ingest; virtual folders; item read + write/edit + delete (a delete removes the
  item's files exactly as Jellyfin does — a video's own folder, prefix-matched sidecars —
  only for an account allowed to delete it: Dashboard → Users → Profile → "Allow media
  deletion from", All libraries or the item's library; on read-only media it fails and
  none of the media is deleted). Deep-verified for
  `movies` / `tvshows` / `music` / `homevideos` / `musicvideos` / `mixed` / untyped
  libraries; `books` is scanned too but is **not** deep-verified — see the entry below.
  A `boxsets` library resolves only its box sets: each `… [boxset]` folder in
  `{data}/collections`, or each folder there holding a `collection.xml`, as Jellyfin's
  `BoxSetResolver` does (their members are curated through the collection API). A rescan reprocesses only what changed: see
  [What a library scan does](#what-a-library-scan-does) below, and
  [`gates/verify/`](../gates/verify/README.md) to check it against any running server. Movie and
  episode probes download missing subtitles in the library's configured languages,
  respecting existing subtitles and provider settings.
- **Browse & query** — the full `Items` query surface (filters, sorting, paging, fields),
  DTO shaping, genres/studios/persons/years, suggestions, InstantMix.
- **Images** — item/user/artist images, all image types, resize/crop/format, blurhash tags,
  the immutable-tagged-image caching contract. A user's profile image is stored where
  Jellyfin stores it, `{config}/users/{Username}/profile{ext}`.
  - **Accepted divergence (a fix, not a gap):** renaming a user moves their profile image
    to the new name's folder. Jellyfin leaves it, so a new user who takes the old name
    overwrites the renamed user's image on upload and deletes it on removal.
  - **Accepted divergence (a fix, not a gap):** an item's images of one type (its
    backdrops) list in the order they were added, and keep that order when the item is
    saved again; a new one goes last. Jellyfin lists them by a random id it draws again on
    every save, so its backdrop order reshuffles. An item adopted from Jellyfin can show
    its backdrops in a different order once.
  - **Accepted divergence (a fix, not a gap):** a tuner's or guide's artwork must be an
    `http` or `https` URL, and any other value is ignored. Jellyfin also accepts a local
    path there. Logos set in the metadata editor, and the ones an adopted Jellyfin database
    downloaded, keep working.
- **Sessions & playback** — sessions, playstate reporting, remote control, capabilities, and
  the **WebSocket push** messages clients rely on (`UserDataChanged`, session updates, …).
- **Playlists & collections** — create/edit/reorder/share and membership, in Jellyfin's
  `LinkedChildren` table. A playlist's owner and shares live in Ferrofin's permission tables,
  imported once from Jellyfin's `Data` JSON and written back to it on every change.
  - **Accepted divergence:** a playlist's items listing and a reorder leave out a member from a
    library the user was not given, where Jellyfin lists it and hides only what the member's
    rating or tags rule out. Library access is a boundary here. What is stored stays: adding
    still stores an item from such a library, and `GET /Playlists/{id}` still lists every
    member in `ItemIds`.
  - **Accepted divergence (a fix, not a gap):** a reorder counts positions among the members
    the user can see, as Jellyfin's `MoveItemAsync` does, but Jellyfin anchors on the list
    before the moved entry is taken out and lands it one place short when it moves down past
    a member hidden from that user. Ferrofin puts it at the position asked for.
  - **Accepted divergence (a fix, not a gap):** deleting a user hands over or deletes only
    the playlists that user owned, once the delete has succeeded, and never hands one to a
    user who no longer exists. Jellyfin also takes from their owners the playlists that were
    shared with or open to the deleted user, skips one the user owned but could not see past
    a parental limit, gives away or deletes the playlists even when it then refuses to delete
    the last user or administrator, and can hand a playlist to a deleted user.
- **Playback delivery** — direct play, and **live HLS transcode** including subtitle burn-in
  and fMP4 HEVC/AV1.
  - **Accepted divergence (a fix, not a gap):** when a *half top-and-bottom* 3D source is
    transcoded to a requested width, Jellyfin's software scaler carries an unbalanced
    bracket (`scale=(iw*2):ih)`), which ffmpeg's expression parser rejects, so the
    transcode never starts. Ferrofin emits the balanced form, which Jellyfin's own image
    extraction has used since 12.3.
  - **Accepted divergence (a fix, not a gap):** a video rotated by 90 degrees (a portrait
    phone video) is sized at its displayed size. Jellyfin sizes it at its stored, landscape
    size: asked for a bitrate at or above the source's with no size, it shrinks a
    1080x1920 video to 606x1080, and its playlist `RESOLUTION` reads landscape (720x405
    for a 720x1280 encode). Ferrofin keeps the 1080x1920 and reports the size it encodes.
- **Hardware transcoding** — **NVENC, VAAPI, QSV and VideoToolbox**. Decode, scale, deinterlace, rotate,
  HDR→SDR tonemap and subtitle compositing all run on the GPU where the driver supports
  it, with the pipeline chosen from a runtime probe of the device rather than from
  configuration. NVENC is verified on real hardware; VAAPI and QSV are verified against
  the upstream argument shapes (except QSV's HLS keyframes, forced as IDR frames like
  NVENC's) but **have not yet been run on an Intel or AMD GPU**. VideoToolbox (macOS)
  follows Jellyfin's Apple chain, verified against the upstream argument shapes but
  **not yet run on a Mac**, and encodes H.264 and HEVC with `h264_videotoolbox` and
  `hevc_videotoolbox`. It decodes AV1 on Apple Silicon newer than M1 and M2 and makes
  trickplay frames on the GPU; Intro Skipper's scans decode on it too.
  **AMF, RKMPP and V4L2M2M are not supported** — see the note in
  `CLAUDE.md`; selecting one falls back to a software transcode and logs a warning.
  - **Accepted divergence (a fix, not a gap):** Jellyfin puts the configured VAAPI device
    path into the `-init_hw_device` string unquoted, so a path with a space or quote breaks
    the command line. Ferrofin quotes such a path; an ordinary one (`/dev/dri/renderD128`)
    is passed exactly as Jellyfin passes it.
- **Live TV** — M3U **and HDHomeRun** tuners + XMLTV **and Schedules Direct** guides,
  channels/programs, DB-backed DVR timers & recordings, with each recording folder a library of
  its own: a recording is the library item of its file, which `/LiveTv/Recordings` lists. A
  recording in progress joins its library as it starts, playable while it grows, and is probed
  when it ends. The first tune of a channel's stream waits about 3 seconds for the stream to
  fill, then probes it for its video and audio, as Jellyfin does. Later tunes of that stream
  (each of an HDHomeRun channel's profiles is a stream of its own) reuse what the probe found for
  up to 30 days, also after a restart: it is kept in `mediainfo/` in the cache directory, where
  Jellyfin keeps it too. Delete that directory to have a channel whose format changed probed
  again. The Schedules Direct provider is a
  port of Jellyfin 12.2's `SchedulesDirect` (login, lineups, the station map, schedules,
  program details and artwork, SD's error codes and daily limits), with what Jellyfin added after
  12.4: the pauses when SD is offline or refuses a login, the image rules (image downloads
  stop when SD says the day's limit is reached, and an image SD says does not exist is not asked
  for again), and guide refreshes that download only the days and the lineup SD says have changed.
  It is verified against
  Jellyfin's own JSON fixtures and a fake SD API, and **has not been run against a real
  Schedules Direct account**. The HDHomeRun backend is a port of Jellyfin's `HdHomerunHost`:
  `discover.json`/`lineup.json`, UDP device discovery, the per-channel HTTP stream with
  its transcode profiles, and the legacy binary control protocol. **No physical HDHomeRun
  has been run against it** — it is verified against Jellyfin's own JSON fixtures, against
  a fake device on the parity lab's compose network that both servers consume (it answers
  the UDP discovery broadcast as well as the three HTTP documents, so `Detect my devices`
  is differentially diffed too), and (for the legacy control path) at the byte/CRC level
  plus a fake device that speaks the protocol back. Live TV as a whole is deep-verified at the API level only — **not yet
  exercised end-to-end with a real tuner/guide by a human**; treat as less battle-tested
  than the rest of this list.
- **SyncPlay** — groups, playback-command relay, time sync.
- **Scheduled tasks** — 20 of Jellyfin's scheduled tasks (including the Live TV guide
  refresh and the hidden channel refresh) plus the trigger scheduler. "Clean up
  collections and playlists" is gone, as in Jellyfin 12, and Jellyfin 12's "Refresh
  upcoming and missing episodes (TheMovieDb)" is there.
- **Missing and unaired episodes** — the TMDb settings page's options from Jellyfin 12:
  for the TV libraries opted in, a series refresh adds a virtual entry for each episode
  TheMovieDb lists that has not aired yet and/or each aired one the library lacks (and a
  virtual season when the library has nothing of a season), keeps them in step with
  TheMovieDb, and removes them once a file arrives, they age out, or the option is turned
  off. Off by default, as in Jellyfin.
- **Observability** — Prometheus `/metrics` (Jellyfin-parity names), OTLP traces (opt-in).
- **Media detail** — trickplay, chapters, lyrics, media segments.
  - **Departure from Jellyfin: trickplay images are replaced, not deleted first.** "Replace
    existing trickplay images" makes each width's new images before it swaps them in for the
    old ones, so a video keeps its preview (apart from the moment between two folder
    renames) and a failed Replace keeps the old images; Jellyfin deletes them all first.
    After the trickplay widths (`WidthResolutions`) or the chroma (`FullChroma`) change, the
    next Generate Trickplay Images run replaces the images that no longer match the same way,
    then removes the widths no longer selected that Ferrofin made, once the selected ones
    exist: those of earlier runs, and those a library scan or an item refresh made after a
    change; Jellyfin keeps old images until a Replace. Only that run reads the existing
    tiles, and it counts as done only when every video's images match, so an interrupted
    run, or one that could not replace a set, checks again next time. A run with no width
    selected checks nothing, and the next change still removes the old widths. A `Qscale` or JPEG
    quality edited by hand still needs a Replace, as in Jellyfin. Upgrading records the
    current settings and replaces nothing.
  - **Departure from Jellyfin: wider trickplay sets get a smaller tile grid.** The configured
    Tile width and Tile height are the grid at 320. Above that, each is multiplied by
    320 / width, rounded down, at least 1 (640 gets 5 x 5 at the default 10 x 10), so a tile
    holds no more pixels than a 320 tile until the grid is down to 1 x 1. Clients decode a
    whole tile to show one preview, and Wholphin was seen decoding a 6400 x 3600 tile at 640
    again on every scrub. Jellyfin uses the configured grid at every width. The next Generate
    Trickplay Images run replaces sets made at the old grid.
  - **Departure from Jellyfin: trickplay sizes are listed largest first.** An item's
    `Trickplay` field lists its preview sizes from the widest down, in the same order every
    time; Jellyfin lists them smallest first in practice. With Preview Size set to Both, apps
    that use the first size listed (Wholphin, and the Jellyfin Android TV and Android apps)
    then show the sharper 640 previews. jellyfin-web picks a size by screen width either way.
  - **Accepted divergence (a fix, not a gap):** Jellyfin passes every 3D scaler unquoted
    (`-vf {3}`), and those graphs contain spaces, so the command line is split apart and
    no 3D layout gets chapter or thumbnail images. Ferrofin quotes the filter graph.
- **Photos & books** — a home-videos library resolves its images into `Photo` items with
  their EXIF read off the file (camera, exposure, GPS, orientation, date taken); a books
  library resolves `.epub`/`.cbz`/… into `Book` items with `ComicInfo`/`ComicBookInfo`/OPF
  metadata and the cover extracted from the archive: a comic's from a ZIP, 7z, tar or RAR
  archive whatever its extension (RAR through an external `7z` or `bsdtar`).
- **Item links & id fields** — the "Links" row (IMDb/TMDB/MusicBrainz/…) and the per-kind
  external-id fields the Identify dialog offers.
- **Backup & restore.**

## Implemented, less battle-tested / known partial

Wired and working, with a documented limitation or lighter verification:

- **Adopting a Jellyfin database, and going back** — a 10.11.8 to 12.4 database adopted in place
  ([adoption gate](../gates/adoption/README.md)); `ferrofin-server export-jellyfin` copies a
  stopped data directory into one that Jellyfin 12.4's docker image starts on, checked on 22
  synthetic libraries before every release ([round-trip gate](../gates/roundtrip/README.md)).
  The export writes the docker layout only, for Jellyfin 12.4 only; its other limits, and
  what is not tested, are in [Export to Jellyfin](EXPORT.md).
- **PostgreSQL instead of SQLite** — Ferrofin's own, with no Jellyfin counterpart: the server runs on
  a PostgreSQL 17 (or later) server you provide, `ferrofin-server database copy` moves the database there
  and back, and the dashboard's backups restore on either. One running Ferrofin per database. SQLite stays
  the default ([`POSTGRESQL.md`](POSTGRESQL.md)).
- **Ferrofin settings page** — Ferrofin's own, with no Jellyfin counterpart, so checked in
  jellyfin-web only. Dashboard → Plugins → **Ferrofin Settings** → Settings, or the dashboard menu's
  Ferrofin Settings entry, lists every Ferrofin setting in ten tabs in a pane on the left, with a
  search across them, grouped by tab, and filters for changed settings and read-only ones. Each has
  a readable name with its key, variable, flag and default below, what sets it (`config.toml`,
  the Networking page, environment variable or flag), and, for each one the page may not change,
  its value with a lock, why and where it is changed instead. Secrets are shown to administrators, marked as secrets,
  but for the database password, which only says that it is set. The
  rest are edited there, each on one line with its default shown while unset: Save writes the
  changes of every tab to `config.toml`, a refused value shows the server's message next to it,
  Reset to default removes the key, and Restart now applies them, all but the few that need a full
  process restart, which say so ([`CONFIG.md`](CONFIG.md#editing-settings-from-the-dashboard)). The
  Trickplay tab's Preview Size and Image Quality are the dashboard's own `TrickplayOptions` instead:
  Save writes them to the server configuration and they apply at once, Reset puts back a new
  server's value, and a value typed on the dashboard that fits no option shows as Custom
  ([`CONFIG.md`](CONFIG.md#trickplay)). Disabling the Ferrofin Settings plugin hides the page.
- **LDAP sign-in** — Jellyfin's LDAP-Auth plugin (v24), compiled in and off until an
  administrator enables it under Dashboard → Plugins ([`EXTENSIONS.md`](EXTENSIONS.md#ldap-auth)).
  Directory users sign in from any client with their directory password: accounts created on
  first sign-in, renames followed, the administrator flag kept in step with an LDAP filter,
  password changes written to the directory, reset links, profile pictures, referrals, and an
  adopted Jellyfin's LDAP-Auth settings and users carried over. Compared against the plugin's C#,
  and run against OpenLDAP from jellyfin-web, a client library and a data directory adopted from
  Jellyfin 12.4 with the plugin. **Active Directory has not been tested.** The accepted
  divergences (off by default, an outage not counted toward lockout, the last administrator
  never demoted, timeouts, a blank reset refused, among others) are listed in
  [`PLUGINS_UPSTREAM.md`](PLUGINS_UPSTREAM.md#ldap-auth).
- **JavaScript Injector** — the community JavaScript Injector plugin (4.2.0.0), compiled in and on
  by default ([`EXTENSIONS.md`](EXTENSIONS.md#javascript-injector)). Administrators add JavaScript
  that runs in jellyfin-web, on upstream's settings page with its code editor (Dashboard → JS
  Injector): scripts for everyone or only after sign-in, inline or from a URL, exported and imported
  as a file, applied at the next page load. Ferrofin adds its own logo in place of Jellyfin's square
  one, its name where the web client names this server, and its own release version on Dashboard →
  Server and in the drawer (the API still reports 12.4.0), with one checkbox to turn them off; the
  two wide banners stay Jellyfin's. An adopted Jellyfin's
  scripts come across, and the export writes the administrator's scripts into Jellyfin's settings
  file for the plugin; Jellyfin's plugin reading them is not tested ([`EXPORT.md`](EXPORT.md)).
  Compared against the plugin's C# and run from jellyfin-web 12.4; apps with their own interface
  never load the scripts, as on Jellyfin. The accepted divergences (nothing written to the web directory,
  `DisableScriptInjectionMiddleware` stored with no effect, registration as a trait for compiled-in
  extensions, among others) are listed in
  [`PLUGINS_UPSTREAM.md`](PLUGINS_UPSTREAM.md#javascript-injector).
- **Smart playlists and collections** — the community SmartLists plugin (12.3.1.0), compiled in and off until an
  administrator enables it under Dashboard → Plugins ([`EXTENSIONS.md`](EXTENSIONS.md#smartlists)).
  Playlists and collections made from rules over the library (genres, years, people, play state, ratings, streams
  and more), sorted and limited, for one user or several, and kept up to date by hand, on a
  schedule, or as the library and users' play state change, from upstream's settings page, and
  by each user, for their own lists, from upstream's user page.
  An adopted Jellyfin's lists and the plugin's settings come across, and the export writes them
  back. Compared against the plugin's C# and run over HTTP. External lists, images,
  backups and four sort orders are open items
  ([`PLUGINS_UPSTREAM.md`](PLUGINS_UPSTREAM.md#smartlists)). Its code is under the AGPL-3.0.
- **Single Sign-On (OpenID Connect)** — Ferrofin's own internal plugin, compiled in and off
  until an administrator enables it under Dashboard → Plugins ([`SINGLE_SIGN_ON.md`](SINGLE_SIGN_ON.md)).
  Jellyfin has no counterpart, so there is nothing to compare against. A "Sign in with" button on
  jellyfin-web's login page for each provider; accounts created at a first sign-in or linked by
  hand, matched by issuer and subject; a required role, and role sync for the administrator flag,
  libraries and Live TV; linking at `/sso/link`; profile pictures from the `picture` claim; native
  apps signed in by approving their Quick Connect code at `/sso/quickconnect`. Proven against
  Keycloak 26.7 by the `#[ignore]`d live test and from jellyfin-web 12.4. **Not tried yet: other
  identity providers, a real native app approving its Quick Connect code (only the requests an app
  makes), native apps' login screens, the Android app, and a private certificate authority.**
  Nothing of the community SSO-Auth plugin is imported.
- **`LiveTv/Programs` filter params** — a few query params (3 ops) are accepted but not yet
  honored as filters.
- **Similar items** — the local weighted genre/tag/people scorer always runs; the remote
  providers (TMDB recommendations, ListenBrainz similar artists) run only for a library
  that ticked them under "Similarity providers", and resolve against items already in the
  library. The local scorer is a single query rather than upstream's six per-kind
  providers, which are identical in behaviour.
- **Remote metadata providers** (TMDB / OMDb / TVDB / MusicBrainz / AudioDb / fanart / Studio Images)
  — compiled in and **on by default** with built-in keys, gated per library by the
  "Metadata downloaders" / "Image fetchers" checkboxes. OMDb uses Jellyfin's shared
  key unless `FERROFIN_OMDB_KEY` (config `omdb_api_key`) supplies an override.
- **DLNA** — the profile / `StreamBuilder` logic is ported (used for transcode decisions), but
  there is no DLNA **server** side.
- **Books / audiobooks** — a `books` library resolves documents (`.azw .azw3 .cb7 .cbr .cbt
  .cbz .epub .mobi .pdf`) to `Book` and audio files to `AudioBook`, and serves them through
  `/Items/{id}/File` + `/Items/{id}/Download`, which is what jellyfin-web's epub/comic/pdf
  readers fetch. Verified against Ferrofin over real HTTP and in unit tests, but **not
  diffed against a live Jellyfin server** — treat it as the least-verified entry here.
  Notable behaviours and divergences:
  - **Accepted divergence (ahead of the contract):** name / series / index / year come from
    `Emby.Naming.Book.BookFileNameParser`, which is on upstream `master` and **not** in the
    pinned 10.11.8 contract. Against 10.11.8 a book is named from its bare filename; Ferrofin
    parses `A Study in Scarlet (Sherlock Holmes, #1) (1887)` into its parts.
  - **Faithful upstream limitation:** a multi-file audiobook is **one item per file**, not one
    stacked item. `AudioResolver` skips stacked results outright ("until multi-part books are
    handled"), and `ResolvePaths` then falls back to per-file resolution — Ferrofin reproduces
    that rather than inventing stacking Jellyfin clients have never seen.
  - **Flattening divergence:** upstream turns a folder it cannot resolve to a book into a
    `Folder` item and parents the books under it; Ferrofin parents every book directly to the
    collection folder, exactly as the movie scan does. This scanner materializes no
    intermediate `Folder` rows.
  - **Naming divergence at the library root:** a books library whose *root* holds exactly one
    audio file is named after the **library folder** by Jellyfin (and dated from it) — an
    artefact of the root going through the multi-item resolver. Ferrofin names it from the
    file, with no year. Naming a book after the library it sits in is an upstream wart, not
    behaviour worth reproducing; every other shape matches upstream exactly.
  - Metadata comes from the file itself: `ComicInfo.xml` (inside the archive or beside it),
    the ComicBookInfo JSON in a `.cbz`'s archive comment, and EPUB/OPF Dublin Core + Calibre
    fields, with the cover extracted from the archive. There is still no *remote* book
    provider — that is the third-party Bookshelf plugin.
  - A book's runtime is its pages × 10000 ticks, as Jellyfin 12's probe sets it, so reading
    progress shows as a share of the pages: a comic counts its archive's entries other than
    folders (ZIP, 7z or tar, read from the archive's directory only), a PDF its page tree's
    count as PDFium reads it for Jellyfin: opened with the empty user password when it is
    encrypted, its cross-reference table rebuilt from a scan of the file when the offsets are
    wrong (not for a PDF over 128 MiB, which Jellyfin still scans), and its page tree walked when
    `/Count` is implausible. A PDF with another user password is not counted, as in Jellyfin. It
    is counted when the book is added, when its file changes and when its metadata is refreshed,
    as Jellyfin does, and also on any scan while a `.cbz`, `.cb7`, `.cbt` or PDF still has one
    second, so books added by an older release are counted by the next scan. An `.epub`
    has one second, as upstream. A RAR `.cbr` is not counted yet, though its cover is read
    (below); a new one has one second. **Accepted divergence:** `.mobi`, `.azw` and `.azw3` keep one second
    where upstream gives them no runtime, because with none every stop marks the book played
    and clears its position.
  - **`.cbr` / `.cb7` / `.cbt`** yield no embedded metadata, as upstream reads the archive's
    `ComicInfo.xml` and ComicBookInfo comment only from a `.cbz`; a sidecar still applies.
    A comic's cover is read from what its content is, whatever its extension says: a ZIP, 7z
    or tar archive in process, a RAR one through `7z` found on `PATH` (`bsdtar` when 7z is
    absent or cannot decode RAR). The Docker image ships 7z with its RAR plugin; without a
    tool, a RAR comic gets no cover and the server logs that once
    ([`INSTALL.md`](INSTALL.md#rar-comics) for bare metal).
- **Photo keywords** — a photo's comment (its `Overview`) is the first of its XMP packet's
  (`dc:description`, else `exif:UserComment`), its IPTC caption's, its EXIF comment's, then a JPEG's
  COM segment's or a PNG's `Description` or `Comment` text, as Jellyfin's is. Its other fields come
  from the EXIF alone (a PNG's software from its text too), where Jellyfin takes an XMP or IPTC
  value first, and `Genres` and `Tags` are not set: Jellyfin empties a photo's genres and
  makes its XMP or IPTC keywords its tags. A photo whose XMP packet, IPTC caption or PNG text
  chunk Jellyfin's tag library cannot read is left alone there, its EXIF fields too; Ferrofin
  reads the rest of such a photo.
- **Photo tags removed from the file** — when a photo is read again (its file changed, or a
  metadata refresh), its stored position, camera, software, orientation, exposure time, focal
  length, ISO, comment and rating go if the file no longer holds them, as in Jellyfin. The
  aperture, shutter speed, title and dates stay, as they do there. A camera, software,
  orientation, exposure, focal length, ISO or rating the file's XMP packet still names stays as
  well, as Ferrofin does not read it there yet. **Accepted divergence:** an overview the user
  locked stays too; Jellyfin overwrites it.
- **Damaged photo EXIF** — of a JPEG, TIFF or CR2 whose EXIF is damaged, the fields Jellyfin
  reads are stored: those in the IFDs and values that are whole. **Accepted divergences:** a
  number cut short by the end of the EXIF is none, where Jellyfin makes one up, and a text
  stops there, where Jellyfin adds what follows it in a JPEG; a photo with an EXIF field of a
  kind Jellyfin's tag library does not implement (a double-precision number, say), and a PNG
  cut short after its EXIF, are read, where Jellyfin leaves them alone.
- **Photo comment character sets** — **Accepted divergence:** a photo's EXIF comment
  (its `Overview`) reads as Jellyfin reads it where Jellyfin's text is readable, and as the
  text where it is not. Jellyfin 12.4 reads a comment under the `ASCII` or the all-zero code
  as Latin-1, so UTF-8 `café` shows as `cafÃ©`, and one under `UNICODE` as UTF-8, so the
  UTF-16 that ExifTool and Exiv2 write shows empty or cut to its first letter. Ferrofin reads
  UTF-8 when the text is valid UTF-8, else Latin-1 as Jellyfin does; under `UNICODE` it reads
  UTF-8 only when the text also holds no NUL, and UTF-16 in the EXIF block's byte order
  otherwise, unless a byte-order mark says which. So UTF-8 padded with a NUL under `UNICODE`,
  which Jellyfin reads, comes out garbled. The texts that name no character set follow the same
  rule, UTF-8 when valid, else Latin-1: an IPTC caption, which Jellyfin reads as Latin-1, and a
  JPEG COM segment or a PNG text chunk, which it reads as UTF-8 (a Latin-1 `é` shows as `�`).
  A PNG `iTXt` comment reads as its text; Jellyfin's tag library keeps four NUL characters before
  it, a bug not ported.
- **Photo EXIF in WebP, AVIF and PNG** — **Accepted divergence:** Ferrofin reads the EXIF a
  WebP, an AVIF or a PNG's `eXIf` chunk holds (date taken, title, caption, rating, camera,
  GPS, exposure). Jellyfin 12.4 lists these formats as photos, but its tag library cannot
  open a WebP or an AVIF, so it keeps none of those fields for them, and never reads a PNG's
  `eXIf` chunk, so a PNG keeps only what its text chunks or XMP hold. The camera, GPS and
  exposure go again once the file has lost them.
- **Playlist files are read, never written** — a library scan makes a playlist of each
  `.m3u`/`.m3u8`/`.pls`/`.wpl`/`.zpl` file in a music or untyped library and of each folder
  named `… [playlist]` or holding a `playlist.xml` (members from the file, or from the
  folder's `playlist.xml`), as Jellyfin's `PlaylistResolver` does. A playlist file belongs to
  nobody and is open to everyone, so, as on Jellyfin, no user may edit it. An API key can
  remove its entries: Jellyfin then rewrites the file, Ferrofin never does. Where Jellyfin 12.2
  saves XML metadata into the library (a library whose metadata savers are unset), the
  `<name>.xml` sidecar it writes beside a playlist file hides the file's entries and the
  playlist stays empty; Ferrofin always reads the entries and neither
  reads nor writes that sidecar.
- **A playlist's file may name tracks the server does not have yet** (a library added later, a
  file copied in after the playlist). Ferrofin remembers such an entry: it stays in the
  `playlist.xml` Ferrofin writes, and a scan of the playlist's library adds it, at its place in
  the file, once the track is stored. Members removed or moved by hand stay removed or moved,
  and a playlist whose metadata is locked is left as it is. Jellyfin drops the entry when it reads
  the file, and from a `playlist.xml` it writes back. For a playlist an earlier Ferrofin version
  read, this starts when its file changes or the playlist gets a full refresh.
- **A playlist folder's `playlist.xml`** is read as Jellyfin reads it, when it changes or on a
  full refresh: its title, overview, lock, locked fields, genres, studios, tags, dates and
  ratings, its media type, its shares (who may see and edit the playlist) and, for a folder in
  a media library, its members. Shares merge as Jellyfin merges them: a scan or refresh that
  replaces takes the file's (an empty `<Shares />` removes every share), "Search for missing
  metadata" adds the file's to the stored ones. Ferrofin writes the file as Jellyfin writes it,
  with the owner, the members and the shares, on every change to the playlist and every
  refresh that saves it: always for a playlist made in Ferrofin (`{data}/playlists`), and for a
  playlist folder in a media library only when that library opts in, as for a box set below.
  The first start of a version with this writes the file of every playlist in `{data}/playlists`
  from the database, so a file Jellyfin wrote before the database was adopted cannot bring back
  a share, name or lock changed in Ferrofin since.
  A file that a failed write or a killed server left older than the database is written again by
  the next refresh, scan or start, not read, as is a box set's `collection.xml`; an edit made in
  such a file by hand meanwhile is written over. That holds where Ferrofin may write the file: in
  a library that does not opt in, an old file stays and is read.
  A collection made in Ferrofin gets
  Jellyfin's `{data}/collections/<name> [boxset]` folder (ones made before 1.4.0 get it, and the
  id it derives, at the first boot of 1.5.2 or later), and its membership lives in the
  `LinkedChildren` table, as Jellyfin 12 keeps it. A scan of the Collections library stores a box
  set for each such folder that has none and removes the box sets whose folder is gone, as
  Jellyfin's does; one the boot repair could not give a folder stays. A box set's
  `collection.xml` is written into its folder as Jellyfin writes it (on every member added or
  removed, every metadata edit and every refresh that downloads metadata), and read back when it
  changes or on a full refresh: its title, overview, locks, display order, ratings, dates,
  genres, studios, tags, people and provider ids. Its members are read only for a box set
  outside the data directory, as on Jellyfin 12; in `{data}/collections` the `LinkedChildren`
  table decides, so, as on Jellyfin 12, a box set stored again from its folder (after the
  library was removed and made again) gets its title and metadata back but comes back empty.
  The file is written into a box-set folder inside a media library only when that library opts
  in: it lists its metadata savers and "Emby Xml" is among them, or, without such a list, it
  saves metadata into its media folders ("Save artwork into media folders"). Otherwise a file
  already there is left as it is; in a library without a saver list Jellyfin rewrites it.

## Not implemented (by design)

Precise about what's absent — this is what keeps the rest of the matrix credible:

- **.NET-style native plugin loading** — never (no stable Rust ABI; full-trust loading is
  rejected by design). In-process plugins ship as compiled-in extensions (Tier 1a) or
  sandboxed, runtime-installed WASM components (Tier 1b) — see
  [`EXTENSIONS.md`](EXTENSIONS.md). WASM plugins install from configured plugin
  repositories over the dashboard's catalog (download → verify → stage → restart,
  Jellyfin's flow); uninstalling a compiled-in plugin is still rejected.
- **DLNA server discovery (SSDP)** — no SSDP broadcast/discovery.

## What a library scan does

A scan decides, item by item, what changed since the item was last saved, and does only
that work. The decision is a port of Jellyfin's own (`MetadataService.RefreshMetadata`), so
the three choices of jellyfin-web's **Refresh metadata** dialog do what they do on
Jellyfin. Every scan still walks the library's folders, which is how new files are found and
deleted ones removed; the walk is the cheap part. On the 20,497-item benchmark library
(remote metadata downloaders off), a scan of an unchanged library takes about 2 s, with no
ffprobe run and no item written (151 s before 1.3.0, which re-probed and re-saved every item
on every scan). With downloaders checked, which is the default, a scan also pays for the
re-asking described below: a 14,098-item library on network storage, with its downloaders
checked, took 133–158 s per scheduled scan on 1.3.2.

### The three choices

The dialog opens from **Scan library** on a library's card under **Dashboard → Libraries**,
and from **Refresh metadata** in an item's or folder's menu, where it covers that item and
everything under it.

- **Scan for new and updated files** (the dialog's default):
  - A new file is added: probed with ffprobe, its NFO read, the library's checked
    **Metadata downloaders** asked in their order, and its artwork downloaded.
  - An item already in the library is processed again only when something about it
    changed:
    - its file's or folder's modification time moved by more than a second: it is
      processed in full, a media file probed again, its NFO read again and its downloaders
      asked again;
    - its NFO was saved more than a minute after the item was: the NFO is read again;
    - the subtitle or audio files beside a video changed, or the item has no media
      information yet: the file is probed again;
    - the library's **Automatically refresh metadata from the internet** interval is set
      and has passed since the item's last refresh: as for a changed file.

    What is read or fetched then replaces the item's unlocked values.
  - Every other item is only checked, a stat and a comparison: no probe, no provider
    request, no write. Artwork files next to the media are checked on every scan, so a new
    `poster.jpg` is found; artwork is downloaded only for new items and items never
    refreshed before.
  - One exception is Ferrofin's own rule, which Jellyfin does not have: a movie or series
    with no overview, no trailer or (with OMDb checked) no Rotten Tomatoes score, and an
    episode with no overview or only a placeholder title, has its downloaders asked again
    on every scan. The exact checks depend on which downloader comes first. Such an answer
    only fills empty fields, and the item is saved only when it fills something.
- **Search for missing metadata**: every media file is probed again, every NFO read again
  and every checked downloader asked, and every item is saved. Values only fill empty
  fields, so edits stay, unlocked ones included. The exception is the cast: as in Jellyfin,
  a provider that credits someone replaces an item's unlocked cast. Artwork is downloaded
  for items that have none; with **Replace existing images** ticked it is downloaded again
  over what they have, except artwork stored next to the media.
- **Replace all metadata**: as **Search for missing metadata**, but the NFO's and the
  providers' values replace the item's unlocked values, and an unlocked field none of them
  supplies is cleared (except an episode's and a season's number, and the air date of an
  episode named by its date, see **Accepted divergences** below). When a provider failed and
  none answered (none could be reached, say), nothing is cleared: the NFO's values still
  replace, and the rest stays. With **Replace existing images** ticked, the item's artwork
  is removed first, so the refresh supplies it afresh: the copies in Ferrofin's metadata
  folder, and the artwork beside the item where Ferrofin saves it (beside a box set,
  playlist, genre, person or studio, and in the media folder of a library that saves artwork
  into media folders, except a home-video library with photos). A file beside the item that
  it does not list stays.

Locks hold under all three choices. A field unticked under the metadata editor's **Enabled
Fields** keeps its value. An item with **Lock this item to prevent future metadata
changes** ticked reads no NFO and asks no metadata provider. Its file is still probed when
it changed and under the two full choices, and those two can still download its artwork
(when it has none, or with **Replace existing images** ticked).

**Scan All Libraries**, the **Scan Media Library** scheduled task (every 12 hours by
default) and `POST /Library/Refresh` run **Scan for new and updated files** over every
library.

### Changes on disk and `*arr` webhooks

With **Enable real time monitoring** ticked in a library's settings, Ferrofin watches the
library's folders and processes a change once they have been quiet for
`LibraryMonitorDelay` seconds. That is a server setting, 60 by default, with no field in
jellyfin-web: it is set through `POST /System/Configuration`. The `*arr` webhooks
(`POST /Library/Media/Updated`, `/Library/Series/Updated`, `/Library/Movies/Updated`) wait
for the same delay, with or without real time monitoring. Sonarr and Radarr send camelCase
keys (`{"updates":[{"path":…}]}`); request bodies bind in any letter case, as Jellyfin's do.
Either way, as Jellyfin's `FileRefresher` does, the scan starts at the nearest item already
in the library and runs **Scan for new and updated files** on it. For a new episode in a
season folder that is its season: the episode is added, the season is checked and left as
it was (a folder item stores no modification date, as in Jellyfin, so a change to its folder
does not make it due for a refresh), the season's other episodes are checked but not probed
or saved unless they changed too (a lone episode counts as changed once a second joins its
folder, which changes its shared-folder flag, `IsInMixedFolder`), and nothing else in the
library is walked. For an episode in the series
folder itself (no season folders) it is the series. The series' **Date Episode Added** moves at once,
where Jellyfin waits for the series' own next refresh. Measured with every Series, Season
and Episode downloader off: a new episode appears about `LibraryMonitorDelay` seconds after
its file lands (5.1 s with a 5 s delay), and the scan itself takes about 50 ms. Provider
requests come on top: the new episode's first refresh asks every checked downloader
(TheMovieDb's requests for an episode are under its season's path, `/tv/{id}/season/{n}`).
The season's own providers are not asked because of the new episode.

### Accepted divergences (fixes, not gaps)

- **An image uploaded while its item is being refreshed stays**, also under "Replace all
  images", which replaces the images the item had when the refresh started. Jellyfin replaces
  an upload that lands before the refresh downloads an image of the same type. Still open: an
  upload made while a scan draws a collage or library tile, or fetches a studio's first thumb
  or a person's photo, for that same item (gl-2317).
- **An episode's season and episode numbers are read only from its path below the library
  folder.** Jellyfin reads the whole path, so a folder above the library named like
  `media-v12-2` or `disk1-2` puts an episode whose own name has no numbers (a bonus video,
  say) into season 12 or 1. In Ferrofin that episode stays in the unnumbered season, and a
  video loose in a TV library's own folder whose name reads as no episode takes no numbers
  from that folder's path.
- **"Replace all metadata" and Identify keep an episode's number, or the air date in its
  name.** When neither a provider nor the NFO names one, the episode takes its number from
  the file name again (for a file of several episodes, the first and the last), or keeps the
  one it had when the name does not read as an episode. A season keeps its number too.
  Jellyfin leaves both without one.
  An episode named by its date (`Daily 2024-03-01.mkv`) takes its air date and year from the
  file name again in the same way, where Jellyfin leaves it without them. "Replace all
  metadata" on the show also gives an episode back what an earlier version erased.

### Known limits

- **A file that disappears takes its item's user data with it.** A deleted, renamed or moved
  file's item is removed with its watched state, resume position and favourite, and a
  renamed or moved file comes back as a new item. Jellyfin keeps that data for when the
  file returns; porting that is open work. A scan never removes anything under a library
  location that is missing, empty or cannot be listed (an unmounted drive or share).
- **Artwork is downloaded only for an item that has none.** Jellyfin also downloads each
  missing image type of an item that has some, such as a backdrop beside an existing poster.

### After an upgrade or an adoption

- The first scan after upgrading from 1.2.x or earlier is one full pass: those versions
  kept no record of when an item was last refreshed. See
  [UPGRADING](UPGRADING.md#130--library-scans-process-only-what-changed).
- The first scan after adopting a Jellyfin database saves every item once, because
  Ferrofin stores some values differently from Jellyfin. It probes no file and asks no
  provider, with two exceptions: the re-asking above, and an item Jellyfin never finished
  refreshing (no `DateLastRefreshed`), which is refreshed in full, probe and providers
  included. Later scans of an unchanged library save nothing. See the same section.
- With metrics on (`FERROFIN_ENABLE_METRICS=true`), `ferrofin_library_scan_items_total`
  counts each scan's items by outcome (`created`, `updated`, `unchanged`, `removed`, `skipped`),
  `ferrofin_media_probe_total` its ffprobe runs and
  `ferrofin_metadata_provider_requests_total` its provider requests; the
  [Library scans dashboard](../contrib/metrics/README.md#library-scans-dashboard) plots them.

## Regenerating this

`docs/FEATURES.md` is written by hand. Per-operation verification tracking is
`handlers::VERIFIED` — add a row there when you have compared an operation against the
upstream C#, and `contract_superset.rs` will check it maps to a real contract operation
and print the count. When adding or changing an operation, revisit the tiers above.
