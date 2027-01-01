<div align="center">

# Ferrofin

<img src="docs/assets/ferrofin-logo.png" alt="Ferrofin logo" width="200" height="200">

**The Jellyfin media server, rebuilt in Rust: faster, lighter, and drop-in.**

**[ferrofin.org](https://ferrofin.org)**

[![License: GPL-3.0-only](https://img.shields.io/badge/license-GPL--3.0--only-blue.svg)](LICENSE)
[![Rust edition 2024](https://img.shields.io/badge/rust-edition%202024-orange.svg)](rust-toolchain.toml)
[![API surface: 412/412](https://img.shields.io/badge/API%20surface-412%2F412-brightgreen.svg)](docs/FEATURES.md)

[![CI](https://github.com/mangoleaf/ferrofin/actions/workflows/ci.yml/badge.svg)](https://github.com/mangoleaf/ferrofin/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/mangoleaf/ferrofin)](https://github.com/mangoleaf/ferrofin/releases)

</div>

Ferrofin speaks the **same HTTP API** as [Jellyfin](https://github.com/jellyfin/jellyfin), so
your Jellyfin clients (the web UI and native TV and mobile apps such as Swiftfin, Findroid and
Wholphin) connect to it **unchanged**. Point Ferrofin at an existing Jellyfin database and it
adopts it in place with no re-scan: users, watch history, playlists and libraries come with it
(back up first). It starts in a fraction of Jellyfin's time and runs in a fraction of its
memory.

**New in v1.6.1: JavaScript Injector and a faster home screen.** Add your own scripts to the web
client from Dashboard → JS Injector, applied at the next page load with no restart, and see
Ferrofin's own logo, name and version in it. The home screen answers 38 % faster than in v1.6.0
and the movies page 23 % faster. Intro Skipper now matches its 12.0 release, with a segment
editor and per-season settings. See the
[release notes](https://github.com/mangoleaf/ferrofin/releases/tag/v1.6.1).

Ferrofin is an independent project. It is not affiliated with or endorsed by the Jellyfin
project. It exists because of the work of the Jellyfin team and contributors: the API it speaks,
the clients that connect to it, and the server code it ports. Thank you.

- **Want to try it?** → [Quickstart](#quickstart)
- **Coming from Jellyfin?** → [Migrating from Jellyfin](#migrating-from-jellyfin) (read the
  backup warning first)
- **Exporting to Jellyfin?** → [Export to Jellyfin](#export-to-jellyfin)
- **What actually works?** → [Feature status](docs/FEATURES.md)
- **Want to contribute?** → [CONTRIBUTING.md](CONTRIBUTING.md)

## Why Ferrofin

<!-- The numbers are v1.6.3's (docs/results/v1.6.3/summary.json). Until gates/publish.py
     generates this line, update it with each release's results. -->
- **Faster and lighter than Jellyfin, measured every release.** On the same machine and
  library, v1.6.3 starts 13× faster than Jellyfin 12.4, answers the playback, detail, home,
  series and movies screens 3.6–10× faster and search 2× faster at 5 screens a second, and
  uses less than a third of the memory. Every release is measured the same way before it ships:
  [Results](#results) has the graphs, and each release's own page lists every cell, the withheld
  ones included.
- **Drop-in, and your data comes first.** Same API, same database format (pinned to Jellyfin
  12.0), same password hashes. Ferrofin adopts a Jellyfin 10.11.8–10.11.11, 12.0.0, 12.1.0,
  12.2.0, 12.3.0 or 12.4.0 database in place with no re-scan. It copies the original to
  `jellyfin.db.pre-ferrofin` before it changes anything, and refuses a database it does not
  recognise instead of half-adopting it. See [supported and tested versions](gates/adoption/README.md#supported-and-tested-versions).
- **Export to Jellyfin.** `ferrofin-server export-jellyfin` writes a copy of
  your Ferrofin data that Jellyfin 12.4's docker image starts on, with your accounts and
  passwords, watch state, playlists, collections and libraries. Before, going back meant
  restoring the backup taken before the switch and losing everything since. A gate tests it
  on 22 synthetic libraries before every release; [Export to Jellyfin](#export-to-jellyfin)
  says what it covers and what it does not.
- **Popular plugins, built in.** Intro Skipper (intros, credits, recaps and previews), LDAP
  sign-in, Merge Versions and JavaScript Injector (your own scripts in the web client) are
  ported from their Jellyfin plugins, and Single Sign-On through OpenID Connect (such as
  Keycloak, Authentik or Pocket ID) is Ferrofin's own. All ship inside the
  binary, reviewed like the rest of the code, with nothing to install. Single Sign-On and LDAP
  stay off until an administrator turns them on, and adoption carries over the Jellyfin
  settings of Intro Skipper, LDAP-Auth, Merge Versions and JavaScript Injector.
- **Every setting on one page.** The Ferrofin Settings page in the dashboard lists every
  setting with its default, its range and what sets it (`config.toml`, an environment variable
  or a flag). Change them there, save to `config.toml` and restart from the same page.
- **One binary, no runtime.** A single `ferrofin-server` executable plus ffmpeg: no .NET
  runtime, no JIT warm-up. The Docker image, for amd64 and arm64, bundles jellyfin-ffmpeg and
  the jellyfin-web client, so `docker run` gives you the whole server. So does the AppImage, one
  file for x86_64 Linux desktops with glibc 2.34 or later
  ([its limits](docs/INSTALL.md#without-installing-the-appimage)). A Helm chart, a `.deb` and Linux
  archives ship with every release too, with experimental macOS and Windows builds.
- **Plugins cannot own your server.** Jellyfin loads plugins as full-trust .NET code inside
  the server process. Ferrofin does not, and will not. Third-party plugins run as
  sandboxed WASM with no filesystem or network access of their own. This is the one place
  Ferrofin deliberately diverges from Jellyfin; see [Plugins](#plugins-the-primary-deliberate-divergence).
- **Every route ported.** All 412 operations in the Jellyfin API contract are wired to
  working handlers, developed by cross-checking responses against a real Jellyfin server.
  No `501` stubs, no fake `200`s.

## About this project

Ferrofin began for two reasons. After close to two years of hosting Jellyfin I was never happy
with its performance, and I was looking for a large project to experiment with agentic
engineering: a Rust project taken from start to
release with AI agents writing most of the code and me, a software engineer of 15+ years,
steering the architecture, decisions, reviewing, and testing. I expect the first thing people will call
this is an "AI slop fork", and I understand the skepticism. I had a working server after two
days and could have released it then. Instead I spent the next six weeks using it as my home
media server, testing features, fixing performance issues and bugs, reshaping the architecture, adding tests and
gates, benchmarking, and closing the parity gap against Jellyfin. I fully intend to continue
using Ferrofin personally and to improve it over time.

I will not claim 100% parity with Jellyfin or that Ferrofin is bug free. At ~850k lines of
Rust there is more code than I can read, and the agents have made questionable decisions at
times without asking. The performance gains over Jellyfin have been verified and the benchmarks back them
up, but there is still room for improvement.

Ferrofin is still largely my own work, with a handful of PRs and issues opened by the community.
Most of my early attention was on my personal definition of the golden path. Areas outside it,
such as Live TV and the large number of settings, have had a lot more attention since.
If something does not behave the way Jellyfin does, opening an issue describing the current and expected behaviour would be appreciated.
PRs or plugin development are welcome too if anyone wants to get involved!

## Quickstart

**Docker** (the release image bundles ffmpeg and the jellyfin-web client at `/web`; it is
published for `linux/amd64` and, from v1.6.0, `linux/arm64`):

```sh
docker run -d --name ferrofin \
  -p 127.0.0.1:8096:8096 \
  -v ferrofin-data:/data \
  -v /path/to/media:/media:ro \
  ghcr.io/mangoleaf/ferrofin:latest
```

This publishes the port on loopback only, because a fresh server's `admin` account has no
password (see [below](#first-start-the-passwordless-admin)). Open `http://localhost:8096/web`
on the Docker host and finish the setup wizard. Then recreate the container with
`-p 8096:8096` so that other devices can reach it. For a headless install, add
`-e FERROFIN_ADMIN_PASSWORD='<choose-a-password>'` to seed the password; the port can then be
published on all interfaces from the start.

`:latest` follows final releases only, never a release candidate. Ferrofin's own database
migrations are one-way (an older release may not open a database a newer one migrated), so
re-pulling `:latest` and recreating the container upgrades the install whether or not you
planned to. For a long-running install, pin a release tag (`ghcr.io/mangoleaf/ferrofin:vX.Y.Z`,
from the [releases page](https://github.com/mangoleaf/ferrofin/releases)) and upgrade on
purpose.

For automatic LAN server discovery, see [server discovery deployment](docs/SERVER_DISCOVERY.md).
The TCP mapping above supports manual URL connections; it does not forward discovery broadcasts.

**Helm** (the chart is published as an OCI artifact next to the image):

```sh
helm install ferrofin oci://ghcr.io/mangoleaf/ferrofin/charts/ferrofin -n ferrofin --create-namespace
```

See [`charts/ferrofin/README.md`](charts/ferrofin/README.md) and
[`values.example.yaml`](charts/ferrofin/values.example.yaml) for a worked configuration.

**Debian/Ubuntu package** (depends on `jellyfin-ffmpeg8` and `jellyfin-web` from Jellyfin's
apt repository, ships a systemd unit): add the repository, then
`apt-get install ./ferrofin_<version>_<arch>.deb` from the releases page. The full walk-through,
including the plain release tarball, is [`docs/INSTALL.md`](docs/INSTALL.md).

**From source** (needs the pinned Rust toolchain, a C compiler, cmake, curl, and on x86-64 nasm;
ffmpeg is optional and its absence only disables transcoding). The first command downloads the
libjpeg-turbo release the build links, checks it and builds it, once per checkout:

```sh
scripts/libjpeg-turbo.sh
cargo run -p ferrofin-server -- --data-dir ./data --bind 127.0.0.1 --port 8096
```

### First start: the passwordless admin

On a fresh database Ferrofin seeds an `admin` user **with no password**, as Jellyfin does,
and logs a warning: the setup wizard at `/web` sets the password. Until it does, anyone who
can reach the server can sign in as that administrator. Keep it bound to loopback until setup
is done: that is `--bind 127.0.0.1` from source, and for the container image, which listens
on all interfaces, the `-p 127.0.0.1:8096:8096` mapping in the Docker command above. For a
headless install, set `FERROFIN_ADMIN_PASSWORD` to seed the password instead. Then:

```sh
curl http://localhost:8096/System/Info/Public   # smoke test
# open http://localhost:8096/web, or point a native Jellyfin client at the server
```

Configuration is via CLI flags, `FERROFIN_*` environment variables, or
`{data_dir}/config.toml`, in that order of precedence. The full surface is in
[`docs/CONFIG.md`](docs/CONFIG.md), which also says how to get back in after
[losing the administrator's password](docs/CONFIG.md#lost-administrator-password). Ferrofin keeps its
database in a SQLite file; it can also run on a PostgreSQL server
([`docs/POSTGRESQL.md`](docs/POSTGRESQL.md)).

## Migrating from Jellyfin

Ferrofin reads Jellyfin's database directly. Point it at a data directory containing a Jellyfin
**10.11.8, 10.11.9, 10.11.10, 10.11.11, 12.0.0, 12.1.0, 12.2.0, 12.3.0 or 12.4.0** `jellyfin.db` and
on first boot it detects the database, validates its migration set (and refuses loudly rather than
half-adopting an unexpected version), and adopts it in place: **no re-scan, no re-import**. Users,
watch state, playlists, and Live TV configuration and recording schedule carry forward. A 10.11
database also loses the items whose files are gone (see
[below](#items-whose-files-are-gone-1011-databases)). Ferrofin
retains the `Users.NormalizedUsername` column and unique index from Jellyfin 10.11.10/10.11.11 and
adds them to older databases. Login, creation, and renaming use Unicode-aware invariant uppercase
keys compatible with Jellyfin, while the original spelling remains visible. If existing usernames
collide under these rules, startup stops with the conflicting account IDs and names; resolve the
names in the original server before retrying. Accounts are never merged.

Every release's gates session adopts each supported version and upgrade route, and the latest
release's status is in [Results](#adopting-an-existing-jellyfin-database). Checks cover API
summaries against the latest Jellyfin release (12.4), database integrity, and stable responses without repeated
repairs after restart. See the [support matrix and tested build](gates/adoption/README.md#supported-and-tested-versions).
Support is determined by the exact migration history; these version numbers do not imply
support for every 10.11.x or 12.x release.

> ### ⚠ Back up first.
>
> Adopting the database runs Ferrofin's own migrations on it. Some of those rebuild
> Jellyfin's tables and normalise stored values, so the result is a Ferrofin database that
> Jellyfin is **not** guaranteed to open again: the way back is an export (below), never that
> file. Ferrofin writes a copy of the original to
> `jellyfin.db.pre-ferrofin` before it touches anything and logs the path, but do not rely
> on that alone:
>
> 1. Stop both Jellyfin and Ferrofin.
> 2. **Back up the whole Jellyfin data directory and all configuration files**, including
>    hidden files and database `-wal`/`-shm` companions if present. Configuration may live
>    separately, for example in `/etc/jellyfin` on Debian. Include any external state
>    directories too.
> 3. Copy Jellyfin's `data/jellyfin.db`, `data/playlists/`, `data/collections/`,
>    `data/trickplay/`, `root/default/`, `metadata/`, the metadata plugins' settings
>    (`plugins/configurations/Jellyfin.Plugin.{Tmdb,Omdb,MusicBrainz,AudioDb,StudioImages,ListenBrainz}.xml`)
>    and those of the plugins Jellyfin used that Ferrofin has a counterpart of
>    (`plugins/configurations/LDAP-Auth.xml`, `IntroSkipper.xml` and
>    `Jellyfin.Plugin.{MergeVersions,FileTransformation,OpenSubtitles,JavaScriptInjector}.xml`) to the same
>    relative paths under Ferrofin's data directory, and its XML configuration into
>    Ferrofin's config directory, **before Ferrofin's first startup**.
>    [`scripts/migrate-jellyfin.sh`](scripts/migrate-jellyfin.sh) does this for the Debian
>    layout. Keep the originals and backup intact. An existing
>    `ferrofin.db` or Ferrofin JSON configuration takes precedence over copied Jellyfin
>    files.
>
> `root/default/` holds the library definitions and `metadata/` the images. On first start
> Ferrofin imports the supported settings from `system.xml`, `encoding.xml`, `branding.xml`
> and `network.xml` into JSON, once; omitting `network.xml` discards remote-access
> restrictions, IP filters, the base URL and the listening ports. Verify the imported settings and investigate import
> warnings before exposing the server. Jellyfin .NET plugins are not copied and need
> Ferrofin-compatible replacements.
>
> Follow the [migration procedure](docs/INSTALL.md#migrate-an-existing-jellyfin-installation)
> for copying, startup verification, and rollback.

Existing Ferrofin databases upgrade in place across releases; steps that need operator
action are listed in [`docs/UPGRADING.md`](docs/UPGRADING.md).

### Export to Jellyfin

Stop Ferrofin and run:

```bash
ferrofin-server export-jellyfin --out <dir>
```

It copies the data directory, without changing it, into a new directory that Jellyfin 12.4's
docker image starts on: accounts with their passwords, watch state, playlists, collections,
libraries, settings and artwork. A loss report lists what it leaves behind: Ferrofin's own data
and settings. Install Jellyfin's .NET plugins again from its catalogue.

Before this release the only way back was the backup taken before adoption, which gives you
Jellyfin as it was before the switch, without anything done in Ferrofin since. Restore that
backup instead when you need a Jellyfin release other than 12.4 or a layout other than its
docker image's.

Before every release, a [gate](gates/roundtrip/README.md) takes 22 synthetic
libraries through the export and checks that Jellyfin 12.4 answers as Ferrofin did. A real
library, any other Jellyfin release and any layout but the docker image's are not tested. The
steps for Docker, the package and Kubernetes, and every limit:
[Export to Jellyfin](docs/EXPORT.md).

### Items whose files are gone (10.11 databases)

On the first boot of a database adopted from Jellyfin 10.11, Ferrofin removes the items whose
file or folder is gone, and the items whose library was removed, as Jellyfin 12 does when it
upgrades a 10.11 database. This also applies to a 10.11 database that Ferrofin 1.2.0 or later
already adopted. Items under a media folder that is missing or empty are kept, because that
looks the same as storage that did not mount. Play state for a removed item moves to a
placeholder, as in Jellyfin, and no media file is touched. Before the first removal Ferrofin
snapshots the database to `jellyfin.db.pre-missing-items`. Restoring that copy brings the items
back in Ferrofin; it is not a way back to Jellyfin, which is an export or
`jellyfin.db.pre-ferrofin` ([Export to Jellyfin](docs/EXPORT.md)). The
details are in [`docs/UPGRADING.md`](docs/UPGRADING.md).

## Results

<!-- BEGIN GENERATED RESULTS — do not edit by hand. Regenerate with: make publish-results (gates/publish.py) -->
### Speed and memory against Jellyfin

Ferrofin **v1.6.3** against **Jellyfin 12.4.0**: the median of 3 runs on one host (32 cores, 125 GiB), each server alone in its container, over the same library (3,001 movies, 250 series, 7,490 episodes, 50 HDR videos), 2026-12-27. One host and one library: other hardware and libraries give other numbers.

**13.0× faster cold start** · **2.0–10.0× the speed on 6 screens at 5 screens/s** · **3.5× lighter peak memory under load** · **3.4× lighter idle memory**

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/results/v1.6.3/screens-loaded-dark.svg">
  <img alt="Screens at 5 screens/s (loaded): p50 latency: Ferrofin against Jellyfin 12.4.0 on 6 comparable cells, as fast or faster on 6; from 2.0× faster to 10.0× faster." src="docs/results/v1.6.3/screens-loaded.svg">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/results/v1.6.3/startup-dark.svg">
  <img alt="Time to first screen: speed-up: Ferrofin against Jellyfin 12.4.0 on 3 comparable cells, as fast or faster on 3; from 2.4× faster to 13.0× faster." src="docs/results/v1.6.3/startup.svg">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/results/v1.6.3/memory-dark.svg">
  <img alt="Memory: Ferrofin against Jellyfin 12.4.0 on 2 comparable cells, as fast or faster on 2; from 3.4× lighter to 3.5× lighter." src="docs/results/v1.6.3/memory.svg">
</picture>

Measured from commit `1ba06b35c`. Every graph and table, the withheld cells and the sources: [docs/results/v1.6.3/README.md](docs/results/v1.6.3/README.md); every number with its range: [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

### Adopting an existing Jellyfin database

Each supported Jellyfin version and upgrade route, adopted in place by Ferrofin **v1.6.3** (commit `1ba06b35c5c7`, 2026-12-27): **21 of 21 passed**. See [Migrating from Jellyfin](#migrating-from-jellyfin). Every route: [docs/results/v1.6.3/README.md](docs/results/v1.6.3/README.md).

### Answering like Jellyfin

The parity gate replays the **2,353** requests jellyfin-web makes against Jellyfin 12.4.0 and Ferrofin **v1.6.3** (commit `1ba06b35c`, 2026-12-27) and compares the answers. Of the 2,311 it could compare, **2,282 are identical**, **1 holds the same answer in another order** (each order recorded in the ledger), and **25 are known differences**, each recorded in the parity ledger with the issue that tracks it, or the parity row that accepts it; **0 are filed as issues** and **3 are new**. 42 were not compared because Jellyfin itself failed them. Every API area: [docs/results/v1.6.3/README.md](docs/results/v1.6.3/README.md).

### Release over release

The same headline numbers for every release published so far (v1.4.0, v1.5.0, v1.6.0, v1.6.1, v1.6.3), each against the Jellyfin release it was measured with. Only releases measured on the same host class and fixture are joined by a line.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/results/history-dark.svg">
  <img alt="Release over release: 5 releases, v1.4.0 to v1.6.3, on 1 host and fixture series; the latest, v1.6.3 against Jellyfin 12.4.0: cold start 261 ms vs 3381 ms, screens at 5 screens/s 6 ms vs 34 ms, peak memory under load 147 MiB vs 517 MiB, idle memory 98.5 MiB vs 337 MiB." src="docs/results/history.svg">
</picture>

<!-- END GENERATED RESULTS -->

## Plugins: the primary deliberate divergence

Everything else in Ferrofin aims at parity with Jellyfin. Plugins are where it breaks
rank, on purpose.

**Jellyfin's model:** a plugin is a .NET assembly loaded into the server process with the
server's full privileges. Any plugin you install can read every file the server can,
open any network connection, and take the server down with it when it crashes. You are
trusting the plugin author with your machine.

**Ferrofin's model:** third-party code never runs with the server's privileges. There are
two tiers, and no third:

- **Compiled-in extensions** are Jellyfin plugins ported into this repository, reviewed like
  any other code and shipped inside the binary. They get full power *because* they went
  through review. Intro Skipper, File Transformation, Merge Versions, LDAP-Auth and
  JavaScript Injector are ported today, and two are Ferrofin's own:
  [Single Sign-On](docs/SINGLE_SIGN_ON.md) through OpenID Connect and the Ferrofin Settings page.
  They surface through the normal `/Plugins` API: dashboard entries, settings pages,
  enable/disable.
- **Sandboxed WASM plugins** are how code this repository has never seen gets installed: drop
  a `.wasm` component into `{data_dir}/plugins/` (or install from a configured plugin
  repository over HTTPS, checksum-verified) and restart. A WASM plugin runs with **no
  filesystem access, no network sockets, and no view of server memory**. Its whole world is a
  short, reviewable list of capabilities Ferrofin explicitly exports: logging, its own
  settings, host-mediated HTTP, library queries, media analysis, the server's events, and
  some changes: metadata and artwork, watched state, lyrics and subtitles, its own media
  segments and collections. It names the ones that reach your library, people or web client, and
  is refused the rest. Memory and CPU time are capped per plugin; one that misbehaves is
  interrupted and disabled while the server keeps serving. One artifact runs on every
  platform, and plugins can be written in any language that targets the WASM component model.

Be precise about what the sandbox does *not* remove: a plugin can read your library (titles,
ids, file paths, and decoded audio, frames and subtitles) and learns who plays what, on which
device and from which address. It can ask Ferrofin to make outbound HTTP requests
(destinations logged, bodies bounded, only to the public hosts it declares unless you allow it
more), it answers its own URLs on your server without a sign-in, and its settings page and
the scripts it adds to the web client run in the browser, outside the sandbox. So an actively
malicious plugin could still ship your movie list or your users' viewing history somewhere,
and you should install plugins you have some reason to trust. What it removes is the
catastrophic tail every full-trust plugin system carries: file access, raw sockets, and the
run-anything blast radius.

Rust has no stable ABI, so a .NET-style native loader was never on the table, but that is
not why the design is this way. Ferrofin will not load untrusted native code into the
server process. Details and the capability list are in
**[`docs/EXTENSIONS.md`](docs/EXTENSIONS.md)**. To write one, clone
[`ferrofin-plugin-template`](https://github.com/mangoleaf/ferrofin-plugin-template): the
toolchain, target and contract bindings are already wired, and its CI publishes a plugin
repository you can add to a server to install it from the dashboard. Plugins other people
have published are listed under
[Community plugins](docs/EXTENSIONS.md#community-plugins).

## Feature status

All 412 operations in the vendored Jellyfin 10.11.8 contract are implemented. Working
end-to-end: authentication, users and QuickConnect; Single Sign-On (OpenID Connect) and LDAP
sign-in; library scan with live filesystem watching and the Sonarr/Radarr webhooks; browse and
query; images; sessions, playstate and remote control; WebSocket push; playlists and
collections; direct play and live HLS transcoding (NVENC, VAAPI, QSV and VideoToolbox hardware
paths); Live TV with M3U and HDHomeRun tuners, XMLTV and Schedules Direct guides, and DVR;
SyncPlay; 20 scheduled tasks; metrics and tracing; trickplay, chapters, lyrics and media
segments; Intro Skipper and Merge Versions; photo and book libraries; backup and restore;
adopting a Jellyfin database and exporting to Jellyfin.

Not implemented, by design: .NET-style native plugin loading (see above), DLNA server
discovery (SSDP), and the AMF, RKMPP and V4L2M2M hardware transcode paths
(unverifiable without the hardware; selecting one falls back to software with a logged
warning). Remote metadata providers (TMDB, TVDB, MusicBrainz, TheAudioDB, fanart) are on
by default and gated per library exactly as in Jellyfin, including OMDb. Shared
provider keys are built in; operator keys are optional overrides.

The tiered matrix with verification depth per area is
**[`docs/FEATURES.md`](docs/FEATURES.md)**.

## Observability

Ferrofin is built to be run under a modern monitoring stack, not tailed in a terminal.

- **Structured JSON logs** on stdout by default, one event per line with a level, target
  and typed fields (`item_id`, `user_id`, `task`, …). Set `FERROFIN_LOG_FORMAT=text` (or
  `log_format = "text"` in `config.toml`) for the human-readable form when running
  interactively; `FERROFIN_LOG` takes the usual
  `RUST_LOG` filter syntax.
- **Prometheus metrics** at `/metrics` when `FERROFIN_ENABLE_METRICS=true`, using
  Jellyfin's own metric names (`http_*`, `process_*`) so existing dashboards keep
  working. Two ready-made Grafana dashboards and a scrape config are in
  [`contrib/metrics/`](contrib/metrics/).
- **OpenTelemetry traces** over OTLP: set `OTEL_EXPORTER_OTLP_ENDPOINT` and every request,
  library scan, transcode and scheduled task becomes a span. Off unless that variable is
  set; sampling is the storage knob.

Conventions for each are in [`docs/conventions/`](docs/conventions/).

## Architecture

A Rust workspace of about twenty crates, edition 2024. The load-bearing idea: clients
depend on Jellyfin's **API surface**, not its code, so the contract is the vendored
OpenAPI spec and everything behind it is designed idiomatically in Rust (traits as the
dependency-injection seam, no ported OOP object hierarchy, runtime sqlx on SQLite).

```
util ─┐
model ┼─ common ─┬─ db ──────┐
naming┘          │            │
keyframes        networking   ├─ traits ─┬─ mediaencoding ─ hls
chromaprint      health       │          ├─ drawing
                 metrics      │          ├─ providers
                              │          ├─ livetv
                              │          ├─ extensions
                              │          └─ wasm (plugin host)
                              └──────────────► core ─► api ─► server (bin)
```

Crate map, the C#-to-Rust mapping, and the porting rules: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

## Contributing

Every change is gated behind `cargo fmt`, `clippy -D warnings`, the full test suite, and
an 80 % per-crate line-coverage floor. Performance and memory are benchmarked before each
release.
See [`CONTRIBUTING.md`](CONTRIBUTING.md); the deeper operating guide is [`CLAUDE.md`](CLAUDE.md).

Security policy: [`SECURITY.md`](SECURITY.md). Release notes: [GitHub Releases](https://github.com/mangoleaf/ferrofin/releases).
Releasing: [`RELEASE.md`](RELEASE.md).

## Sponsoring

Ferrofin is a hobby project, and **I am not looking to make money from it**. My workflow
includes heavy use of AI coding agents (see [About this project](#about-this-project)), and
any sponsorship through [GitHub Sponsors](https://github.com/sponsors/mangoleaf) will simply go
toward that AI spend to help offset the costs. At peak, I was paying for two Claude Max 20
(now Ultra) subscriptions primarily for this project.

A few things to know before you sponsor:

- Sponsoring is entirely optional. Ferrofin is free and open source (GPL-3.0).
- It buys no priority, features or support.
- Ferrofin is not affiliated with the Jellyfin project, and sponsoring me does not support it.
  To support Jellyfin, [donate to them directly](https://opencollective.com/jellyfin).

Thank you for the consideration.

## License

**GPL-3.0-only.** Ferrofin is a source-level derivative of Jellyfin. Jellyfin's root
`LICENSE` is GPL-2.0, and the library `.csproj` packages that Ferrofin ports declare
`GPL-3.0-only`. Ferrofin follows the `GPL-3.0-only` metadata of the packages it derives from.
See [`LICENSE`](LICENSE).

The server binary is built with third-party Rust crates and C libraries, and with the
JavaScript code editor of a plugin settings page (CodeMirror and JSHint), which keep their own
licenses. Every artifact carries their notices in `THIRD-PARTY-NOTICES.txt`, generated from
`Cargo.lock` and the hand-kept notices in `about.hbs` by
[`scripts/third-party-notices.sh`](scripts/third-party-notices.sh), beside
[`contrib/debian/copyright`](contrib/debian/copyright): in `/usr/share/doc/ferrofin/` in the
image, the `.deb` and the AppImage, and at the top of a release archive. The image and the AppImage
also carry jellyfin-web, with its `LICENSE` and the address of its source (`SOURCE.txt`) in
`/usr/share/ferrofin/web/`. The AppImage adds the notices of the runtime that mounts it
([`contrib/appimage/RUNTIME-NOTICES.txt`](contrib/appimage/RUNTIME-NOTICES.txt)), whose source is
attached to the same release, and those of the jellyfin-ffmpeg in it, with the address of its source
([`contrib/appimage/FFMPEG-NOTICES.txt`](contrib/appimage/FFMPEG-NOTICES.txt)). The binary links
libjpeg-turbo, so this software is based in part on the work of the Independent JPEG Group.

## Star history

<a href="https://star-history.com/#mangoleaf/ferrofin&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=mangoleaf/ferrofin&type=Date&theme=dark">
    <img alt="Star history of mangoleaf/ferrofin" src="https://api.star-history.com/svg?repos=mangoleaf/ferrofin&type=Date">
  </picture>
</a>
