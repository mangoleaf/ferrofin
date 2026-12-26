# Round trip: back to Jellyfin

Answers one question: **does the latest Jellyfin release start on what Ferrofin leaves behind, with
everything the user did in Ferrofin?** It is the proof the way back is built against: what the documents say
about exporting to Jellyfin ([`docs/EXPORT.md`](../../docs/EXPORT.md)) is what a pass
covers, below, and no more.

Each route copies a pristine synthetic fixture. Ferrofin adopts and scans the copy, a scripted usage
stage changes it, and Ferrofin stops. Then `ferrofin-server export-jellyfin` from the image under test
exports the result, the Jellyfin release that `UPSTREAM_TAG` names boots on the export, and its answers
are compared with Ferrofin's.

| Route | Source (adopted as) | Ferrofin runs at | Jellyfin on the export |
|---|---|---|---|
| `10.11.8`, `10.11.9` | `jellyfin-10.11.8`, `jellyfin-10.11.9` (10.11.8) | `/data` | applies no schema migration (the exported history records the 20 that Ferrofin's own migrations already applied) and runs 16 of the 19 code migrations it runs on a database of that release of its own: the history records the other 3 as applied (below) |
| `10.11.10`, `10.11.11` | `jellyfin-10.11.10`, `jellyfin-10.11.11` (10.11.11) | `/data` | applies none (the history records 18) and runs 15 code migrations (it records 3 as applied); its own first start there runs `UpdateNormalizedUsername` too, which the source records: there the first schema migration it applies reverts the later ones, and `AddNormalizedUsername`'s `Down` drops that routine's row |
| `12.0` | `jellyfin-12.0` (12.0.0) | `/data` | applies none (the history records `MakeOwnerIdIndexesPartial`) and runs 4 code migrations (it records `MigrateRatingLevels` as applied) |
| `12.1-from-10`, `12.1-from-12` | `jellyfin-12.1-from-10`, `jellyfin-12.1-from-12` (12.1.0) | `/data` | applies none (the history records `MakeOwnerIdIndexesPartial`) and runs 2 code migrations (it records `MigrateRatingLevels` as applied) |
| `12.2-from-10`, `12.2-from-12`, `12.2-from-121`, `12.3-from-122`, `12.3-from-10`, `12.4-from-10` | the fixture of that name (12.2.0) | `/data` | runs no migration: the history is already the 12.2 set, which 12.3 and 12.4 keep |
| `12.4-from-123` | `jellyfin-12.4-from-123` (12.2.0) | `/config` | runs no migration, as above |
| `12.2-fresh`, `12.3-fresh`, `12.4-fresh` | that release's first run, not upgraded (12.2.0) | `/data` | runs no migration: the history is the fresh-install set (105 ids), which the export keeps as it is |
| `12.4-debian` | a 12.4 first run in a Debian package's layout (`/var/lib/jellyfin`, `/etc/jellyfin`; 12.2.0) | `/var/lib/ferrofin`, its configuration at `/etc/ferrofin` | runs no migration; the export reads Ferrofin's two directories and writes the docker layout, the only one it writes |
| `native` | none: Ferrofin's own first start on an empty directory, which never came from Jellyfin, seeded through the API as each fixture's Jellyfin is (`gates/adoption/synthetic_fixture.py`), with a non-default HTTP port, throttling on and a custom cast receiver, and a decoy `data/library.db.old` written once it stops; its database is `ferrofin.db` | `/data` | runs no migration: a database with no Jellyfin history is exported with exactly the history a fresh install records (105 ids, the code migrations as applied), so the settings and rows Jellyfin's code migrations would reset or import stay as Ferrofin left them; Jellyfin serves on the exported port. Before Jellyfin starts on it, the version-drift guard (`stage_drift.sh`) starts the same release on an empty directory and fails when the history that fresh install records is not the one the export wrote: a release that adds a migration the exporter does not classify fails there, by name |
| `10.11.11-messy`, `12.4-messy` | `messy.py`'s copies of `jellyfin-10.11.11` and `jellyfin-12.4-from-123`, with the rows of shapes no API makes (10.11.11, 12.2.0), on `media-messy/` | `/data` | as on its source's route |
| `10.11.11-scale` | `scale.py`'s copy of `jellyfin-10.11.11`, cloned up to 40,000 items (10.11.11), on `media-scale/` | `/data` | as on the `10.11.11` route; the time each stage took and the export's size are on its line, recorded, not gated. Ferrofin adopts it and stops with no scan and no usage stage, and Jellyfin starts, stops and starts again with no playlist refresh, answers, Live TV check, probes, list of backups, scan or full refresh ([Stages and checks](#stages-and-checks) lists what runs): the clones' files are hard links to their templates', so a scan re-identifies and re-extracts every clone, which measures the fixture rather than the way back (the adoption gate scans it neither). Jellyfin's time on its line covers both starts and the copies and row diffs of its windows. It needs a few GB free under the run directory (the export alone came to 1.6 GB on the development host, and a failed route keeps four copies of its database, about 270 MB each) and, unlike the adoption gate's scale row, checks no free space first |
| `10.11.11-postgres`, `10.11.11-postgres-steps` | `jellyfin-10.11.11` (10.11.11), copied to a PostgreSQL server of the route's own after its first scan (`database copy --to postgres`), scanned again and used there | `/data` | as on the `10.11.11` route. The first exports the PostgreSQL database with the one command, the SQLite file from before the copy still in the data directory; the second copies it back (`database copy --to sqlite`), starts Ferrofin on it once and exports that file |
| `native-postgres` | as `native`, but Ferrofin's first start is on an empty PostgreSQL database; once seeded, it is started a second time | `/data` | as on the `native` route, the drift guard included; the one command exports the PostgreSQL database, with no SQLite database in the data directory |

The routes are in [`routes.sh`](routes.sh): one record per route, every fixture `build-fixtures.sh` builds, with
everything that makes a route differ in its own fields (its fixture, the generation Ferrofin adopts it as, the
log of Jellyfin's own first start on its source, the data directory Ferrofin runs at, its configuration directory
when apart, its kind, which names its media tree, the layout Jellyfin returns to, and how it goes through
PostgreSQL when it does). `run.sh` needs no change
for a new route: a fixture added later gets a record, and [`tests/test_routes.py`](tests/test_routes.py) fails
until it has one.
The native route has no fixture of its own: its record names `-` for the fixture and the generation. It still needs
the fixtures' `media/` and the `jellyfin-12.4-fresh` build log its record names, and its seeding needs Pillow, as
the fixtures' build does. Open work: no route starts from a database an earlier Ferrofin release wrote,
whose rows keep the forms of the writers of their day, so a green run does not cover every supported source.
Every route returns Jellyfin to its image's layout, at `/config` (`docker`, the record's eighth field). A route whose
eighth field is `debian` returns it to the Debian package's directories instead, as the adoption gate models them
(`/var/lib/jellyfin`, `/etc/jellyfin`, `/var/cache/jellyfin` and `/var/log/jellyfin`; `RT_DEBIAN_*` in
[`lib.sh`](lib.sh)): the export stage runs `export-jellyfin --layout debian`, moves the export's `config/` out to
`jellyfin-config/`, as an operator moves it to `/etc/jellyfin`, and checks the stored paths in that layout; Jellyfin
then starts with each directory mounted at its path, none inside another (a mount of the configuration inside the
program data would let a path the export left under `config/` still resolve), and named in its `JELLYFIN_*_DIR`
variable. Such a route is named for its source with `-to-debian` after it, so a fixture can have a route for each
layout. Ferrofin runs at `/data`, its own image's directory, on every route but `12.4-from-123` and `12.4-debian`,
and the export reads it there, so the export must rewrite every stored path from `/data` onto `/config`: with
source and output both at `/config`, a missed rewrite could not show. The Debian-layout route is a source layout:
Ferrofin adopts that fixture into its own package directories, its configuration apart, as the adoption gate
does, and the export still writes the docker layout.

For an adopted source whose history lacks them, the code migrations the exported history records as applied are
only those this gate showed damage a database Ferrofin maintained when Jellyfin runs them (gl-1902, owner decision
2026-11-24):
- `MigrateRatingLevels` takes the parental rating each season and episode inherits from its series (`rated`);
- `MigrateLinkedChildren` merges back the versions split in Ferrofin and deletes the additional parts of a movie
  in parts (`video`), and once another version took the split one's place, its insert clashes with
  `LinkedChildren`'s primary key and Jellyfin's start fails;
- `FixIncorrectOwnerIdRelationships` takes its owner from each additional part, which then lists as a video of its
  own (`videos`).

A native database gets all 49, as a fresh install records them (gl-1552).

`RestorePlaylistChildrenFromMetadata` did not reproduce for a playlist in the data directory (an emptied adopted
playlist stays empty: the export leaves its stale `playlist.xml` out, gl-1903), so Jellyfin runs it, with the
other code migrations. A playlist in a media library keeps its `playlist.xml`, which the fixtures do not hold;
Jellyfin's own metadata refresh merges that file back anyway (`PlaylistMetadataService.MergeData`).

Without the history rewrite, Jellyfin's start fails on the 10.11 routes:
`migration 20260113102337_AddLinkedChildrenTable failed: SQLite Error 1: 'table "LinkedChildren" already exists'`;
on the 12.0 and 12.1 routes it applies `20261002210711_MakeOwnerIdIndexesPartial`, which the check below fails;
the 12.2 and later routes have nothing to rewrite. On the native route, with no history written, Jellyfin refuses
to start a set-up server whose database has none; with only the schema migrations recorded, `RemoveDuplicateExtras`
fails its start on the missing `library.db`.

### When to run it

Run it for any change to the export command, the configuration writers, the history table, the migration chain
or a writer of a Jellyfin-owned table, on the routes the change touches (`--only`), and attach the report's
verdict table to the pull request. Every release runs it on every route: the `Adoption` workflow
(`.github/workflows/adoption.yml`) runs it on the frozen release commit after the adoption gate, and a failure
there blocks the release like an adoption failure ([`RELEASE.md`](../../RELEASE.md), "Validate adoption").

## Running it

```bash
export FERROFIN_GATES_DIR=/srv/gates          # the gates' output root (../README.md)
gates/adoption/build-fixtures.sh              # the fixtures, once (the adoption gate's own)
docker build --build-arg SOURCE_COMMIT="$(git rev-parse HEAD)" -t ferrofin:bench .
docker pull jellyfin/jellyfin:12.4            # the release UPSTREAM_TAG names
docker pull "$(. gates/roundtrip/lib.sh; echo "$RT_POSTGRES_IMAGE")"   # for the routes through PostgreSQL
gates/roundtrip/run.sh                        # every route; --only 10.11.8,12.0 for some
```

`make run-roundtrip` (`gates/run roundtrip`) runs it as a gates session instead, after the session's preflight,
into the session's `roundtrip/` folder, and the session's report reads its `result.json`.

It prints one `PASS`/`FAIL` line per route listed, and the reasons (a missing fixture fails its route, never
skips it), then how many of them passed. It exits 1 if a route failed, and 2 if the run was refused: an unknown
route in `--only`, or no route at all. The run directory, `$FERROFIN_GATES_DIR/runs/roundtrip-<run id>/`, holds
`report.html` (every route, stage and check, built however the run ends), `result.json` (the same, in the
envelope every gate writes, [`../result.py`](../result.py), gate `roundtrip`) and `results.jsonl` (the
events, the adoption report's format). Each route also has a folder with:

| File | What |
|---|---|
| `oracle.txt` | Ferrofin's answers before the stop (the usage stage's) |
| `oracle.txt.actions` | each usage-stage action's request and its HTTP status |
| `export.log` | what the export printed |
| `answers.txt`, `answers-scanned.txt`, `answers-again.txt` | Jellyfin's answers after the return, after its scan, and after its second start |
| `probes.txt` | how many of each kind of file Jellyfin served with 200, of those its database lists |
| `rows-<window>.txt`, `rows-<window>.txt.jsonl.gz` | what each window changed in Jellyfin's database ([below](#the-row-diff-and-the-allowlist)): the summary and every unexplained row, then every change with its values and the entries that explained it |
| `ferrofin-boot.log`, `ferrofin.log` | Ferrofin's log after the scan, and its whole log |
| `ferrofin-sqlite.log`, `ferrofin-postgres-boot.log`, `ferrofin-again-boot.log`, `ferrofin-again.log`, `ferrofin-seeded-boot.log`, `ferrofin-seeded.log` | on the routes through PostgreSQL: Ferrofin's log on SQLite before the copy, on PostgreSQL up to its scan, on the copy back (the steps) up to its check and whole, and of the native route's seeding, the same two |
| `postgres.log` | the PostgreSQL server's log, when it did not start |
| `to-postgres.log`, `to-stopped.log`, `to-seeded.log`, `to-sqlite.log` | what each `database copy` printed |
| `jellyfin-boot.log`, `jellyfin.log` | Jellyfin's log up to its startup tasks, and its whole log |
| `jellyfin-again-boot.log`, `jellyfin-again.log` | the same of its second start |
| `fresh.log`, `fresh/` | the native route's drift guard: the fresh install's log, whenever its container started, and its directory, kept only when the guard failed |
| `ferrofin/`, `ferrofin-config/`, `jellyfin/`, `jellyfin-config/`, `jellyfin-log/`, `db/`, `stopped/`, `seeded/`, `before/` | the copy Ferrofin ran on (its configuration apart on the Debian-layout route), the export Jellyfin ran on (on a route returning to the Debian layout, its configuration moved out, and Jellyfin's log directory), the copies of Jellyfin's database at the end of each window, and on a route through PostgreSQL the SQLite copies of its database and the file from before it, kept only when the route failed |
| `ferrofin.cid`, `export.cid`, `jellyfin.cid`, `jellyfin-again.cid`, `fresh.cid`, `postgres.cid` and the like | while a container runs, the id docker gave it |

Options: `--image IMAGE` (default `ferrofin:bench`), `--jellyfin-image IMAGE` (default
`jellyfin/jellyfin:<minor of UPSTREAM_TAG>`), `--fixtures DIR` (default the adoption fixtures under the
output root), `--only ROUTE[,ROUTE…]`, `--run-id ID` and `--work DIR` (the run directory). The gate never builds
or pulls an image. It runs Jellyfin by its image id, and the report names both images with their ids, so
a later `docker pull` of the same tag is never confused with this run's.
It refuses a fixture or work directory on a network filesystem, and so a real library or a NAS: the
fixtures are synthetic only, as for adoption.

Settings (environment), each a whole number of seconds:

| Setting | Default | What |
|---|---|---|
| `ROUNDTRIP_READY_TIMEOUT` | 300 | how long a server may take to answer after its start |
| `ROUNDTRIP_SCAN_TIMEOUT` | 600 | how long a library scan, the export, Jellyfin's startup tasks at either start (and Ferrofin's on the scale route), the tasks after its scan, its playlists' refresh, its libraries' full refresh, Jellyfin's answers, its probes or a window's row diff may take (the adoption gate's scan timeout); five times that bounds the whole usage stage (two scans, each followed by a settle, and the probes) |
| `ROUNDTRIP_STOP_TIMEOUT` | 60 | how long a server is given to stop after TERM before docker kills it |
| `ROUNDTRIP_DOCKER_TIMEOUT` | 120 | how long any other docker call may take (a stop gets `ROUNDTRIP_STOP_TIMEOUT` more) |

## Stages and checks

| Stage | Check | Fails when |
|---|---|---|
| Ferrofin | ready | the server never answers `/System/Ping` and `/System/Info/Public` (it exited, named with its status, or the deadline passed) |
| | its first start, seeded as the fixtures' Jellyfin are, with a port, throttling and a cast receiver of its own | the native routes only: [`native.py`](native.py) `seed` (`gates/adoption/synthetic_fixture.py`'s seeding, then `InternalHttpPort` 8097 and throttling on, each read back) fails, or Ferrofin on SQLite created no `ferrofin.db` |
| | a PostgreSQL server for the route | the routes through PostgreSQL only ([`stage_postgres.sh`](stage_postgres.sh)): its container does not start or exits, or it does not answer within `ROUNDTRIP_READY_TIMEOUT` |
| | its database copied to PostgreSQL; its PostgreSQL database copied back to SQLite; its PostgreSQL database copied to a SQLite file, for the checks | the routes through PostgreSQL only: `database copy`, which reads the copy back and compares it with its source, exits non-zero or runs past `ROUNDTRIP_SCAN_TIMEOUT`. The checks below that read the database Ferrofin stopped with read that last copy, or on the steps route the file copied back |
| | PostgreSQL lists the server's connections | the routes through PostgreSQL only, while the server there runs (after the native route's seeding, and after the usage stage): `pg_stat_activity` of the route's PostgreSQL names no connection of Ferrofin's |
| | its answers equal the same route's on SQLite | the routes through PostgreSQL only, when the run had the route of that name on SQLite before: what Ferrofin answers after the usage stage differs from there, through `adoption_normalise`. The Jellyfin stage compares with Ferrofin, so it passes on what both have lost |
| | no SQLite file written while it ran on PostgreSQL | the routes through PostgreSQL only, once that server has stopped: a `*.db` file, or a write-ahead log that holds something, appeared in the data directory or is not byte for byte what it was |
| | no SQLite database in its data directory | the native route on PostgreSQL only, before its export: the gate removes the SQLite copy it read its credentials in, and another `*.db` file is still there for the export to find |
| | the library scan completes | `POST /Library/Refresh` does not end `Completed`; an adopted route through PostgreSQL scans on SQLite and again after the copy |
| | its startup tasks finish | the scale route, in place of the scan and the usage stage, and an adopted route through PostgreSQL, before each stop on SQLite: no scheduled task runs on two polls in a row within `ROUNDTRIP_SCAN_TIMEOUT` |
| | boot log (generation, migrations, no ERROR) | as in the adoption gate (`adoption_check_boot_log`) |
| | Live TV: a tuner, a guide, a timer, a series timer and a favourite channel | adding the M3U tuner and the XMLTV guide [`livetv.py`](livetv.py) writes into the route (mounted at `/livetv` in both servers, so the tuner's path, which every channel's and programme's id is derived from, is the same), its guide refresh, a timer on the film, a series timer on the series or the favourite on a channel is refused, or the refresh stores no such programme or channel; before the usage stage, so the answers hold the channels |
| | usage stage, then Ferrofin's answers | an action fails (named), an action does not show in the answers, or no answers were written |
| | a backup of its own beside one shaped as Jellyfin's | the gate puts a backup shaped as Jellyfin's (an archive holding only the manifest Jellyfin writes) into `data/backups`, and `POST /Backup/Create` on Ferrofin is not answered with 200 or adds no archive there, or more than one ([`backups.py`](backups.py) `create`). Ferrofin refuses a backup below 5 GiB free, so the run directory needs that. Not on the scale route |
| | clean stop | the server does not exit 0 on TERM (judged only when every check before it passed) |
| | a legacy library.db.old beside its database, which only Jellyfin's code migrations would read | the native routes only: `native.py decoy` cannot write `data/library.db.old` (a movie marked a folder, a user-data row of no item) |
| Export | the export completes | `export-jellyfin`, run from the image under test in a container of its own on the stopped server's data directory (with `--layout` on a route returning to another layout than the image's), exits non-zero (its last line is the reason) or runs past `ROUNDTRIP_SCAN_TIMEOUT`; or, on a route returning to the Debian layout, its `config/` cannot be moved out (`mv`'s reason: none written, say) |
| | every stored path is in the export, none under the directory Ferrofin ran at | a path in `BaseItems.Path`, `BaseItemImageInfos.Path`, `Chapters.ImagePath`, `MediaStreamInfos.Path` or `ImageInfos.Path` of the exported database does not resolve as Jellyfin reads it in the layout the route returns to (`/config/…` in the export in its image's; `/var/lib/jellyfin/…` in the export and `/etc/jellyfin/…` in its configuration moved out in the Debian package's, where nothing under the export's `config/` resolves; `%AppDataPath%` and `%MetadataPath%` under its `data` and `metadata`, `/media/…` in the route's media tree), or lies under a directory Ferrofin ran at (`/data`, and its configuration directory where it is apart) or the copy's own path; and no string value of an item's `BaseItems.Data` (a library's `PhysicalLocationsList`, a video's `SubtitleFiles`, ...) may lie under one either, though those are not checked for resolving ([`checks_paths.py`](checks_paths.py) `stored`). A path the same column of the database Ferrofin stopped with already stored without a file where it points, in the copy or the media (a person whose folder Jellyfin never made, a file gone from the media), is not the export's to resolve and is left out of that half of the check; an absolute path outside both never is. Checked before Jellyfin opens the file |
| | its database has Jellyfin's schema, and its loss report every table of Ferrofin's that held rows | the exported database's tables (each column's name, type, `NOT NULL`, default and key, in order, and whether the key is `AUTOINCREMENT`) and indexes (columns and uniqueness; a partial index's `WHERE` aside) differ from Jellyfin's pinned schema (`RT_SCHEMA`, the 12.2 dump: 12.3 and 12.4 add no schema migration), as the export's own test compares them (`AUTOINCREMENT` aside, which only the gate compares), so a table or index of Ferrofin's left behind fails; or a table of Ferrofin's (`Ferrofin*`, `_sqlx_migrations`) that held rows in the database the export read has no `  <table> (<n> rows): ` line in the export's `ferrofin-export-report.txt`; or that database holds no table of Ferrofin's (nothing to find in the report) ([`checks_db.py`](checks_db.py) `export`) |
| | the backup shaped as Jellyfin's is in it, Ferrofin's own only in its source | the export's `data/backups` holds anything but the backup shaped as Jellyfin's, byte for byte, or the directory it was made from no longer holds both (`backups.py exported`). Not on the scale route |
| | a fresh Jellyfin records the history the export wrote, no id more or less (the drift guard) | the native routes only ([`stage_drift.sh`](stage_drift.sh)): the Jellyfin image the gate runs, started on an empty directory, never answers, or the history it records differs from the export's: an id it records that the export lacks (one the exporter does not classify, or retires), one the export records that it does not, or another `ProductVersion` ([`native.py`](native.py) `drift`). Before Jellyfin opens the export |
| Jellyfin | ready | its start failed (`Main: Error while starting server`; it keeps answering 503, so the wait stops at that line), it exited (named with its status), or it is not ready within `ROUNDTRIP_READY_TIMEOUT`. Ready is `/System/Ping` and then `/System/Info/Public` answering: Jellyfin's setup server answers `/System/Info/Public` while Jellyfin still runs its last migrations and optimises the database, and 503 to everything else; the real server then answers only `/System/Ping` until its core startup completes |
| | its startup tasks finish | no scheduled task runs on two polls in a row, within `ROUNDTRIP_SCAN_TIMEOUT` |
| | every migration it began finished | a `Perform migration` with no `was successfully applied`, named with its SQLite error ([`checks_boot.py`](checks_boot.py)); a log with no entry at all fails too |
| | it ran the code migrations it runs on the source, and no schema migration | it applied a schema migration, which the exported history should record; or the code migrations it ran differ from those its own first start on the route's source ran, which `build-fixtures.sh` logged (the route's fourth field in `routes.sh`, `<it>.server.log` under the fixtures: a 12.4 fixture's build on that source, or the first start it gives the source, `oracle/first-start-12.4/<fixture>.server.log`), less those the source's history records (they ran there only after a revert, as on the 10.11.10 route) and those the export records as applied (the `CodeRecordedAsApplied` rows of `crates/ferrofin-db/src/export/classify.rs` in the checkout the gate runs from, so the image must be built from it), so the fixtures must have been built with the Jellyfin image the gate runs. A history that records too much shows here: the code migrations it left out do not run; and one that records too little: a code migration recorded as applied runs. On the native route, whose source has no history, it must run none |
| | no ERR or FTL outside the allowlist | an error entry outside `checks_boot.py`'s `ALLOWED` (each with its reason: the plugin repository and a remote metadata provider behind the unreachable proxy, and the answers' own wrong-password sign-in), up to its startup tasks |
| | every row its start changed is explained | a row of its database added, removed or changed between the export as written and the end of its start that no allowlist entry explains ([below](#the-row-diff-and-the-allowlist)) |
| | every playlist's full metadata refresh completes | a playlist's `DateLastRefreshed` in its database has not moved within `ROUNDTRIP_SCAN_TIMEOUT` of `POST /Items/{id}/Refresh?metadataRefreshMode=FullRefresh` (jellyfin-web's "Refresh metadata", replacing nothing, for the metadata only), sent for every playlist its database holds ([`api.py`](api.py) `refresh-playlists`); or its database holds no playlist (the check would refresh nothing); or a refresh request is refused or unanswered. A full refresh runs every metadata reader whatever the file's time, so a stale `playlist.xml` in the export would merge its shares back (`PlaylistMetadataService.MergeData`), which the answers then show |
| | answers equal Ferrofin's before the stop | `answers.txt` differs from `oracle.txt` through `adoption_normalise`, which leaves out ids, image sizes and the probes that differ by design; or the `userdata` lines differ with their item ids kept; or no answers came within `ROUNDTRIP_SCAN_TIMEOUT` |
| | Live TV: timers, a favourite channel and the guide equal Ferrofin's before and after its first guide refresh | the timers' and series timers' ids, names and times, the channels' ids, numbers and types, the favourite channels or the programmes' ids differ from what Ferrofin answered after its setup, before Jellyfin's first guide refresh (the export keeps the channel and programme items) or after it ([`livetv.py`](livetv.py) `check`; one guide programme is in `+01:00`, whose id embeds the offset) |
| | it serves every image, trickplay tile, subtitle and attachment its database lists | one of the files its database lists is not answered with 200: each item's each image type, each chapter image, each profile image, the first tile of each trickplay width, each external text subtitle and each attachment; or a file the database Ferrofin stopped with lists is no longer listed for an item or user Jellyfin still holds (a row Jellyfin dropped because the file was missing; an item it removed whole is judged by the answers and the library check instead); or neither database lists a file at all while Jellyfin's has an image table ([`probes.py`](probes.py), which writes `probes.txt`) |
| | it lists the backup shaped as its own | `GET /Backup` does not name it (`backups.py listed`); it is not restored. One of Ferrofin's would not show here, since Jellyfin cannot read its manifest: the export's check above finds it |
| | every row the gate's requests changed is explained | the same, from the end of its start to the list of backups: the playlist refresh, the answers, the Live TV check with its guide refresh, the probes, and that list |
| | its library scan completes, and its tasks after it | `POST /Library/Refresh` does not end `Completed`, or a scheduled task still runs after `ROUNDTRIP_SCAN_TIMEOUT` |
| | every row its scan changed is explained | the same, over the scan |
| | its scan kept every item, and the item counts by type | the number of `BaseItems` rows of a type differs before and after the scan, or an item is gone, or one was re-added: another id at a removed item's type and path, or the same id with another `DateCreated` ([`checks_db.py`](checks_db.py) `counts`) |
| | answers after its scan equal Ferrofin's before the stop | `answers-scanned.txt`, captured after the scan, differs from `oracle.txt` as above: a row the scan rewrote must not change an answer either |
| | it stops cleanly | it does not exit 0 on TERM within `ROUNDTRIP_STOP_TIMEOUT` (judged when it answered) |
| | no ERR or FTL after its startup outside the allowlist | an error entry outside `ALLOWED` in the rest of its log: the gate's requests, the scan and the stop |
| | every row changed from then until its stop is explained | the same, from the end of the scan (on the scale route, of its start) to the file it stopped with: the answers again, and the stop |
| | integrity_check and foreign_key_check | as in the adoption gate (`adoption_check_db`), after Jellyfin stopped |
| | every library keeps its folder row and DateCreated through its scan | a library folder row (`CollectionFolder`) of the database Ferrofin stopped with is gone from Jellyfin's, or has another `DateCreated`: Jellyfin's scan deletes a library whose stored folder does not exist, and with it the library's playlist and collection entries ([`checks_paths.py`](checks_paths.py) `libraries`) |
| Jellyfin again | ready, its startup tasks finish | as for its first start, on the file its first start left |
| | it ran no migration | it began a migration (`Perform migration`): its first start applied every one it runs, so a second that runs one repairs something ([`checks_boot.py`](checks_boot.py) `quiet`). Jellyfin's start has no other repair; anything else a second start changes shows in its row diff, the next check |
| | every row its start changed is explained | as for its first start, from the file its first start left to the end of its second start |
| | answers equal Ferrofin's before the stop | `answers-again.txt` differs from `oracle.txt`, as above |
| | every library's full metadata refresh completes | last of all: a library's folder row (`CollectionFolder`) has not had its `DateLastRefreshed` moved, or `/Library/VirtualFolders` has not reported every library's `RefreshStatus` `Idle` on two polls in a row, within `ROUNDTRIP_SCAN_TIMEOUT` of `POST /Items/{id}/Refresh?Recursive=true&metadataRefreshMode=FullRefresh&imageRefreshMode=None` (jellyfin-web's "Refresh metadata" on a library, replacing nothing, for the metadata only; `Recursive` is no parameter of the endpoint and only mirrors the web client's request) sent for every library it lists ([`api.py`](api.py) `refresh-libraries`); or no item but the libraries' folder rows and their folders had its `DateLastRefreshed` moved by then (a refresh that reached no library's content); or it lists no library, or a library with no folder row in its database; or a refresh request is refused or unanswered. A full refresh saves every item it reaches, probes every file again and scores each item's parental rating again (`MetadataService.RefreshMetadata`, `BaseItem.OnMetadataChanged`), which a scan does only to the items it finds changed. It comes after the last answers: it changes some of them as it does on a database of Jellyfin's own (a book's author, which only a full refresh reads), so no answers follow it |
| | every row its full refresh changed is explained | the same, from after its answers to the end of the full refresh: whatever Jellyfin's own save of every item rewrites of the rows the export left, an `InheritedParentalRatingValue` or `InheritedParentalRatingSubValue` among them |
| | it stops cleanly | as for its first start |
| | no ERR or FTL outside the allowlist | an error entry outside `ALLOWED` in its whole log |
| | integrity_check and foreign_key_check | as for its first start |

Neither server starts a task at a time of day ([why](../adoption/README.md#no-task-starts-by-the-clock)). Ferrofin's
copy gets the adoption gate's `task_triggers.json`; the export copies that file, as it does a user's own, and Jellyfin
does not read it. Once the export's checks are done, each of Jellyfin's two daily tasks (`RT_JELLYFIN_DAILY_TASKS` in
`stage_jellyfin.sh`) gets an empty trigger list in it. Each time a stage waits for the tasks to finish, a daily or
weekly trigger that is left fails it, naming the task.

Jellyfin is booted only on an export of a copy Ferrofin finished with: when a Ferrofin or export check
fails, the route stops there, and only a Jellyfin that answered is started again. On the scale route there are no
answers of Ferrofin's to compare, and no scan (the scale route's line in the routes table says why), so Jellyfin's
checks there are its starts, their logs, the rows its start, the rest until its stop and its second start changed,
its stops and its file; the playlist refresh, the answers, the Live TV check, the probes, the backups, the scan with
its row diff and its counts, the library rows and the full refresh with its row diff do not run.

What a pass covers: after its first start, its playlists' full refresh and its first library scan, and after a
second start on the same file, the Jellyfin release under test answers as Ferrofin did before its stop, serves the
files its database lists, lists a backup shaped as its own (Ferrofin's are not in the export), keeps every item and
library, and changes no row the allowlist does not explain; and a full metadata refresh of every library after that
changes no row the allowlist does not explain either. On the routes
through PostgreSQL it covers the same for a database that Ferrofin adopted, moved to PostgreSQL 17 and used there,
exported in one step and in steps, and for one it created there. It does not cover another PostgreSQL version, a
connection over TLS, or a database moved from another Jellyfin release.

Two things to know when reading those routes:

- **What the rows are compared with.** The checks that read the database Ferrofin stopped with read a SQLite copy of
  it that `database copy` made, and the export reads PostgreSQL through the same code. A value that code changed on
  the way would be in both. What is independent of it are the answers: Ferrofin's, read from the server on
  PostgreSQL, against Jellyfin's on the export; and the copy's own tests in `crates/ferrofin-db`.
- **Where the gate's requests get their credentials.** `api.py`, `usage.py` and `smoke.sh` read an API key and the
  sessions from `data/jellyfin.db`: the file from before the copy, or on the native route a copy made once it is
  seeded. The server on PostgreSQL holds the same rows, and never opens that file.

### The row diff and the allowlist

Jellyfin's database is copied (`checks_db.py snapshot`, SQLite's backup, which a running server does not tear) at the
end of each window: its start (from the export as written), the gate's requests (playlist refresh, answers, the Live
TV check with its guide refresh, probes, the list of backups), its scan, the rest until its stop, its second start, and the full refresh of
every library after the answers there. Each window's copy is compared with the one before it, table by table, every
column as stored (text byte for byte whatever its collation, numbers by value), so a rewrite to another casing or
form shows. A row is keyed by its primary key: one only before is removed, one only after added, one in both changed,
with the columns that changed. `BaseItemImageInfos`, which Jellyfin re-inserts under a new `Id` on every save, is also
paired by item, type and path (`checks_db.py` `NATURAL`).

Every change must be explained by an entry of [`allowlist.py`](allowlist.py) `RULES`: the windows it applies in,
the table, the change, for a changed row the columns it may change (for a number, within a relative tolerance;
for a JSON object such as `BaseItems.Data`, only in the keys it names, at least one of which changed: the same
object written in another order is not a stamp's doing), the rows it applies to (`where`: a
regular expression a column's whole value must match), for a changed row the values a covered column may take
(`becomes`), its kind and its cause; both patterns match the value as Python's `str()` writes it (a blob as
`b'…'`, NULL as `None`). A changed row is explained when
every column it changed is covered. The kinds are `timestamp` (a stamp or key Jellyfin writes anew on every save
or refresh, whatever changed), `session` (what presenting a token writes), `gate` (what the gate's own requests
write), `checked` (a change another check judges one by one, the migrations its start records), `jellyfin-alone`
(what Jellyfin does to its own rows when the gate asks: Jellyfin 12.4 alone, on a copy of the fixture with no
Ferrofin in between, makes the same change, the control below) and `allowlisted` (a difference the owner accepted,
or an audit verdict). The gate's own writes are told apart from Jellyfin's in two
ways: by window (the playlist refresh, answers, Live TV check, probes and list of backups run only in the "gate's
requests" window, and the answers again in "until its stop"; the start, scan, second start and full refresh windows have no request of the
gate's but its polls of the scheduled tasks and the libraries and the scan's and refresh's own requests), and by the
`gate` entries, which apply only in those two windows and only to the accounts and devices the answers sign in
(`answers.GATE_USERS`, `answers.DEVICE_ID`). A change the gate's requests caused Jellyfin to make, such as a
playlist refresh rewriting a playlist row, is Jellyfin's and must be explained like any other.

The entries today are the artefact rules, each pointing at the upstream code that writes it (the save and refresh
stamps only in the first start's windows and the full refresh: a second start that saves or refreshes an item fails);
two `jellyfin-alone` entries, in the gate's requests only, for what Jellyfin does when the gate refreshes every
playlist in full (each playlist's collage drawn again, so its image row's `DateModified` is new; and the runtime of
the two playlists the fixtures seeded with a stale `80000000` summed again from their members: every other playlist's
runtime is judged, the ones Ferrofin made or emptied among them); the full refresh's `jellyfin-alone` entries, in its
window only, each for a change Jellyfin 12.4's own full refresh makes to the same rows of its own database (the
"Jellyfin alone" control below, `allowlist.ALONE`): a library's and a photo album's collage drawn again; a video's
`TotalBitrate` and its streams' fields stored as 12.4's probe gives them (`NULL` where the fixtures' releases stored
`0` or a value); an extra that held no rating of its own given its owner's title metadata and so its owner's parental
score, as upstream's refresh of the owner copies it (the only inherited score the window changes on any route; any
other `InheritedParentalRatingValue` or `InheritedParentalRatingSubValue` it changes is unexplained); a season dated
and an artist given genres from its children; a book's description and author, which only a full refresh reads; a
track's artists linked as its people; a library's folders given the library as an ancestor; a box set's members
numbered again from 0; and, on the messy fixtures, the people rows seeded with a case-only duplicate name dropped from
a movie, as its NFO names its people; and three owner decisions: a trickplay `TrickplayInfos.Bandwidth` within 5%
(gl-1596, every window), `DateLastSaved` on guide programmes (gl-1628, within the general `DateLastSaved` rule) and
Jellyfin's own BlurHash of an image whose hash it measures again, at the gate's requests, its scan or the full refresh
(gl-1058, recorded in the relations ledger: a hash on both sides, so a missing one filled in, or one lost, is not
covered). A difference with neither an owner decision nor an audit verdict gets no entry: it is a bug, filed, and the
route stays red until it is fixed. An entry's `where` may name `ItemType` on a table with an `ItemId`: the
`BaseItems.Type` of the row's item, read from either copy (none when neither holds it). The other differences the
owner accepted, and the rows the audits recorded as Jellyfin bugs not ported, change no row in any window of the
matrix's routes today, so they have no entry: a summed `MusicArtist` runtime (gl-1594), a container's own play state
cleared (gl-1064), an EXIF UserComment's character set (gl-1613) and the EXIF fields of WebP and AVIF photos
(gl-1614), no sidecar for a playlist file (gl-1915), stored artists keeping their ids (gl-1928), and the scan's
pruning hold (gl-1929). Extras copying their owner's metadata after its refresh (gl-1595) shows only as Jellyfin's own
fill in the full refresh, which `extra-from-owner` and `extra-genres` explain as Jellyfin alone makes it: on the
adopted routes Ferrofin keeps a fixture's extra as Jellyfin left it, and on the native route Jellyfin's refresh gives
the extra what Ferrofin's first scan gave it. No route shows the `PLACEHOLDER` row's `CleanName` either, which a
database an earlier Ferrofin created keeps (gl-1585's fix converges only the databases that had not filled it yet, as
its comment on gl-1552 says): no route's source is one, and it is no accepted divergence, so a route that showed it
would stay red on it. The `native` route, whose library rows Ferrofin wrote from scratch, shows none of them either,
its full refresh included, and the scale route runs no scan and no full refresh. One gets an entry, citing its
decision, when a route shows its row. An entry is checked before every run (`allowlist.py check --schema
"$RT_SCHEMA"`; `run.sh` refuses a run when one fails): it names a table and columns Jellyfin's schema has, a window,
change and kind the file knows, and a cause (an `allowlisted` one naming its issue, a `jellyfin-alone` one the run of
Jellyfin alone), a tolerance only on a number, JSON keys only on text, `becomes` only on a changed row, and a name of
its own, which the row diff's files use.
`rows-<window>.txt` counts the rows of each table, change and set of columns by the entries that explained them (each
by its kind and name; the `.jsonl.gz` gives every change the name, kind and cause of each), so an entry that never
appears there explained nothing in that window.

A failed route keeps its copies under `db/`, so the diff runs again with another allowlist without another run:

```bash
python3 gates/roundtrip/checks_db.py rows --window scan --before <route>/db/captured.db \
  --after <route>/db/scanned.db --out /tmp/rows-scan.txt
```

The windows' copies are `export`, `started`, `captured`, `scanned`, `stopped`, `restarted`, `answered` and
`refreshed` (`stop` compares `scanned`, or `started` on the scale route, with `stopped`; `restart` compares `stopped`
with `restarted`; `refresh` compares `answered`, taken after the second start's answers, with `refreshed`).
Metadata refreshes a scan queues are no scheduled task, so one still running when the scan's tasks have settled
lands in the next window.

### Controls

These runs show that each check can fail, and "Jellyfin alone" is the evidence of the `jellyfin-alone` entries. None
is part of a run; they are done by hand when the history rule, the checks above or those entries change:

- **The history left as the source had it:** run the gate with `--image` of a build whose export does not
  rewrite the history, or, in a scratch copy of `gates/`, have `export_stage` copy the history of
  `$source_db` over the export's after the export. Jellyfin's start fails on the four 10.11
  routes, naming `20260113102337_AddLinkedChildrenTable` (`table "LinkedChildren" already exists`); on the
  `12.0` and both `12.1` routes it starts, and "it ran the code migrations it runs on the source, and no schema
  migration" fails, naming `20261002210711_MakeOwnerIdIndexesPartial`; the 12.2 and later routes pass.
- **Stored paths left as the source had them:** run the gate with `--image` of a build whose export does
  not rewrite the stored paths. On the `10.11.8` route "every stored path is in the export, none under the
  directory Ferrofin ran at" fails, naming `/data/…` paths.
- **A row the allowlist does not explain, an item the scan removes:** in a scratch copy of `gates/`, have
  `export_stage` point a movie's `BaseItems.Path` in `$dst/jellyfin/data/jellyfin.db` at a file the media does not
  have, after its checks. "every row its scan changed is explained" fails naming the movie's rows, and "its scan
  kept every item" fails naming the movie.
- **A second start that repairs something:** in a scratch copy of `gates/`, have `jellyfin_again` delete one
  recorded code migration from the history before it starts Jellyfin again. "it ran no migration" fails, naming it.
- **An unclean stop:** `ROUNDTRIP_STOP_TIMEOUT=1`; Jellyfin is killed before it stops, and "it stops cleanly"
  fails with status 137.
- **A missing configuration document:** in a scratch copy of `gates/`, have `export_stage` delete
  `$dst/jellyfin/config/encoding.xml`. Jellyfin falls back to its defaults, and every answers comparison fails on
  the `config encoding` line (`H264Crf=21` against 23).
- **A lost cast receiver:** in a scratch copy of `gates/`, have `export_stage` remove the fixtures'
  `synthetic-cast-receiver` entry from `$dst/jellyfin/config/system.xml` after the export. The answers comparison
  fails on the `castreceivers` line (Jellyfin lists only `F007D354=Stable,6F511C87=Unstable`).
- **A table of Ferrofin's left in the export, or one the loss report misses:** in a scratch copy of `gates/`, have
  `export_stage` create a `FerrofinLeft` table in the exported database, or delete a table's line from
  `ferrofin-export-report.txt`, before the export's checks. Its database check fails naming the table.
- **A code migration recorded as applied left to run:** in a scratch copy of `gates/`, beside a copy of
  `crates/ferrofin-db/src/export/classify.rs` with that row's disposition set back to `CodeLeftToRun`, have
  `export_stage` delete its id from `$dst/jellyfin/data/jellyfin.db`'s history after the export. On the `10.11.8`
  route: `MigrateRatingLevels` fails "answers equal Ferrofin's before the stop" on the `rated synthetic-child`
  lines (`Velvet Static`'s season and episodes listed); `MigrateLinkedChildren` fails "ready", naming
  `20260113120000_MigrateLinkedChildren` (`UNIQUE constraint failed: LinkedChildren.ParentId,
  LinkedChildren.SortOrder`), and with the usage stage's merge of the third copy left out, the answers on the
  `video` lines (both pairs merged again, `Stacked Relay` with no part); `FixIncorrectOwnerIdRelationships` fails
  the answers on the `videos` line (`Stacked Relay - part2`). On the `12.0` and `12.1` routes `MigrateRatingLevels`
  fails as on `10.11.8`.
- **Jellyfin alone** (the evidence of the `jellyfin-alone` entries): boot the image `run.sh` runs for Jellyfin on a
  copy of a fixture (`jellyfin-10.11.8`, `jellyfin-12.4-from-123`) with the fixtures' `media/` at `/media`, and take
  the windows the route takes, with no Ferrofin in between: `api.py settle`, `checks_db.py snapshot`, `api.py
  refresh-playlists`, a snapshot, `api.py scan` and `settle`, a snapshot, a stop and a snapshot, a second start and
  `settle`, a snapshot, `api.py refresh-libraries`, a snapshot, then `checks_db.py rows` over each pair. On
  both fixtures the playlists' refresh draws every playlist's collage again and changes the same two playlists'
  `RunTimeTicks` (`80000000` to `320000000` and to `160000000`) as on the route; it also derives the private
  playlist's rating from its members, which the route's usage stage removes first. The 12.4 fixture's scan changes
  nothing. The full refresh's entries rest on the same run on a copy of every route's fixture but the scale one's (the
  messy ones on `media-messy/`), `jellyfin-12.4-fresh` standing for the native and Debian-layout routes (allowlist.py
  `ALONE`): on each, the full refresh makes to Jellyfin's own rows the changes those entries explain on that route,
  but those a fresh install's own first scan already made (the probe's bitrates and streams, the book's reader, the
  tracks' people, the box set's renumbering), and only the messy fixtures drop their seeded case-duplicate people; on
  `jellyfin-10.11.11-messy` Jellyfin fills the extra from its owner already at its scan, as its messy extras change
  the owner's set. The refresh took 8 to 9 s on each fixture, and the gate's refresh window 8 to 12 s a route.
- **Every id recorded:** in a scratch copy of the repository's `gates/`, never in a commit, have
  `export_stage` insert every row of `crates/ferrofin-db/tests/data/jellyfin-12.4-fresh-history.tsv` the
  history lacks into `$dst/jellyfin/data/jellyfin.db` after the export (`INSERT OR IGNORE`). Jellyfin then runs none of its code migrations, and
  "it ran the code migrations it runs on the source" fails on the `10.11.8` route, naming them. Nothing
  else fails: since the export writes `encoding.xml`, Jellyfin logs no error for the routine it skipped.

## Several runs on one host

Runs do not share anything:

- Every run has an id, by default `<date>-<time>-<pid>` and always unique on the host while it runs.
- Its containers are `rt-<id>-<route>-ferrofin|export|jellyfin|jellyfin-again|fresh`, and on a route through
  PostgreSQL also `-postgres`, `-ferrofin-postgres|ferrofin-again` and one for each `database copy` (`-to-…`).
- The image under test runs as the tag `ferrofin-roundtrip:<id>`, so a rebuild of `ferrofin:bench`
  mid-run changes nothing the run starts.
- Its run directory is `runs/roundtrip-<id>/`, claimed with a plain `mkdir`, so one that exists is
  refused. An id whose tag exists (another run holds it) is refused too.
- Every port is one docker picks (`-p 127.0.0.1::<port>`, the port the server serves on: 8096, or the one the
  export carried over from Ferrofin's settings).

There is no lock. On any exit a run removes only the containers whose ids docker wrote to its own
cidfiles, never one by a name another run could hold, and only the tag it made. Unlike the adoption gate
(fixed ports), two agents can run `run.sh` directly at once; `make run-roundtrip` and `gates/run` take
`gates.lock` as for every session.

## The usage-stage contract

The harness runs the usage stage as:

```bash
python3 gates/roundtrip/usage.py --base-url <url> --data-dir <dir> --oracle-out <file>
```

- `<dir>` is the copy the server runs on (it holds `data/jellyfin.db`). Credentials come from it at run
  time (its newest API key, and the account `smoke.sh` probes as, `ADOPTION_USER` when set, with that
  account's own web session for the playlist edits, which upstream refuses an API key) and are
  never written anywhere.
- The script performs its actions, scanning the library partway through and again at the end; after each
  scan has completed it waits until no scheduled task runs on two polls in a row (each within
  `ROUNDTRIP_SCAN_TIMEOUT` seconds, from the environment the harness gives it). It then
  captures Ferrofin's answers with [`answers.py`](answers.py), checks that each action shows in them, and
  writes them to `<file>`. The lines are written as captured; the harness normalises both files when it
  compares them.
- It exits 0, or non-zero with one line on stderr naming the action that failed (`usage: create the
  playlist Round trip playlist: HTTP 500`, or `usage: favorite <movie>: not in Ferrofin's answers (…)`
  for a write the server accepted and lost).
- Each action's request goes to `<file>.actions`, one `<action>  <HTTP status>` per line in order (a scan's
  status is `completed` or `failed`, a request that got no answer `no answer`), whether the stage passed,
  failed or was stopped at its deadline (TERM; the action in flight then has no line). The probes' own
  requests are not in it.
- The stage creates an API key, which is then the copy's newest: `smoke.sh` and `answers.py` probe through
  it, so Jellyfin must take a key Ferrofin made for every administrator probe after the return.

The answers file has one answer per line:

```
<status>  <metric>  <path>                                     smoke.sh's probes, as it prints them
userdata <user> <item id> played=<0|1> fav=<0|1> resume=<ticks>   what the IsPlayed, IsFavorite and IsResumable
                                                                filters return, for every user, sorted; a playlist
                                                                only through IsFavorite: what the other two say of
                                                                it derives from its items, and upstream lists
                                                                another user's private playlist there once it is
                                                                empty, which Ferrofin does not
userplays <user> <item id> count=<n> likes=<true|false|->        what the IsPlayed and Likes filters return, for
                                                                every user, sorted
user <name> admin=<0|1> disabled=… folders=… sessions=… …      every account's policy and settings, by name
rated <user> <Season|Episode> <series>/<name>,…                 what each account limited by parental rating lists
                                                                of them, "-" for none: /Items filters on the scores
                                                                stored on each row, so a season or an episode that
                                                                lost the score it inherits from its series shows
badlogin <user> <status>                                       each account the stage creates with a password,
                                                                signing in with a wrong one first
login <user> <status> token=<yes|no>                           each account the stage creates (answers.GATE_USERS)
device <device id> name=<custom name>                          the device each of those sign-ins is
prefs <user> <sort by> <sort order> <custom prefs>             every account's home-screen display preferences
apikeys <app names>                                            the API keys
libraries <names>                                              the libraries (/Library/MediaFolders)
virtualfolder <name> type=<type> locations=<paths> <option>=…  each library as /Library/VirtualFolders reads it from
                                                                the libraries' folders, shortcut files and options
                                                                ("<data>": the server's ProgramDataPath,
                                                                /System/Info; the options answers.LIBRARY_OPTIONS
                                                                names)
config <document> <setting>=<value> …                          settings a dashboard shows, per document: system,
                                                                encoding, network, branding, metadata, xbmcmetadata
                                                                (answers.CONFIGURATION; Live TV's tuners and guides
                                                                are judged by livetv.py)
castreceivers <id>=<name>,…                                    the system settings' cast receivers in their order
                                                                (the first is an account's until it picks one), "-"
                                                                for none (no route answers that: every fixture adds
                                                                a receiver of its own)
collection <Playlist|BoxSet> <item count> <name>               the probed account's playlists and collections
members <Playlist|BoxSet> <name> = <item names>                their items: a playlist's in order, a collection's
                                                                by name
image <Playlist|BoxSet> <name> <image types>                   which images they have (not their sizes,
                                                                which Jellyfin measures again on its saves)
shares <owner> <playlist> = <user>:<can edit 0|1>,…            synthetic-adult's playlists (answers.SHARE_OWNER,
                                                                through its own web session in the copy), each with
                                                                the accounts it is shared with, "-" for none,
                                                                "error=<status>" when refused (one it sees but does
                                                                not own); "shares <owner> no session" when the copy
                                                                has no web session of the owner's
entries <owner> <playlist> = <item names>                      those playlists' items in their order, as the owner
                                                                asks, "-" for none
item <name> lock=<0|1> fields=<locked fields> overview=<n>     the probed account's movies, by name, and each one's
     custom=<rating>                                            custom rating ("-" for none)
video <name> sources=<n> parts=<n>                             each of them: its media sources (its versions) and
                                                                its additional parts
videos <names>                                                 the videos the probed account lists that are no
                                                                movie or episode, "-" for none: an additional part
                                                                or a version that lost its owner or its primary
stream <movie> <status> bytes=<n> sha256=<hex>                 the first movie by sort name played directly
                                                                (/Videos/<id>/stream?static=true): the first 64 KiB
                                                                of its file, how many came and their hash
subviews <view> = <name>/<type>/<id>=<total>,…                 each movies or TV view the probed account lists
                                                                with presetViews (its shadow views): the sub-views
                                                                its browse without Recursive lists, in that order
                                                                (the server writes them as it lists them, so
                                                                Jellyfin reads Ferrofin's rows), and how many items
                                                                each lists
```

Lists inside a line are sorted unless they say otherwise. The sign-in probes write device rows, tokens and
login dates, so the capture is not read-only: it runs after anything that counts the rows a server changed.

The harness captures the same answers from Jellyfin (`answers.py --base-url --data-dir --out`) and
compares the two files, so **the oracle must be `answers.capture`'s output**, never lines a usage stage
writes itself. A probe added to `answers.py` is therefore captured and compared on both sides at once.
This README, not the issue text that first described the contract, is the contract: it adds the `login`
and later line kinds, and has the file written as captured. The harness bounds the whole stage at five
times `ROUNDTRIP_SCAN_TIMEOUT`. The actions, each checked in the answers it leads to:

- watch state: mark three movies played, favorite two, set a resume position on one, like one;
- accounts: create `roundtrip-user` with a password and `roundtrip-passwordless` without one; sign
  `roundtrip-user` in (a new device), play a movie to its end as it and name its device; narrow
  `roundtrip-passwordless`'s policy and change its settings; create an API key;
- change the probed account's display preferences;
- create a playlist (add one movie, remove one, move the last first) and a collection (add one, remove
  one), and a second of each to delete;
- add a library and remove the copy's home-videos library;
- scan the library and let the server settle, so the metadata refreshes those changes queued (no
  scheduled task shows them) have run before anything they could undo;
- rename the playlist, edit and lock a movie's metadata (giving it a custom rating, whose parental score Jellyfin's
  full refresh scores again), give the collection a primary image, and change one setting of each document the
  `config` lines compare from its default (`usage.SETTINGS`: the library monitor's delay, a transcode quality, UDP
  discovery, the sign-in disclaimer, how a new file's date added is read, NFO extra thumbs), so an export that loses
  a document, or a Jellyfin that cannot read one and falls back to its defaults, answers otherwise (the library the
  stage adds turns its realtime monitor off, which its `virtualfolder` line shows);
- delete the second playlist and collection: the copy's media is mounted read-only, so the items the
  stage deletes are these, whose files live in the data directory;
- remove every share of the playlist synthetic-adult shared in Jellyfin (the fixtures' `Synthetic mixed
  order`, shared with synthetic-child), as its owner: its `playlist.xml` still lists the share (the stage
  fails when it does not, as the scenario would test nothing), and the export must not carry the file to
  Jellyfin (gl-1903);
- split both pairs of versions the fixtures merged in Jellyfin (gates/adoption/synthetic_media.py
  `MERGED_PAIRS`: `Rowan Ferry` and `Saffron Gate`, each with its `Extended` copy), then merge the third copy
  (`Saffron Gate Remastered`, narrower, so it ranks below) into the second pair's primary: from a 10.11 source
  that primary's item data still lists the version split off, at the place the new link takes (gl-1902);
- empty synthetic-adult's `Synthetic private playlist`, which the fixtures filled in Jellyfin, as its owner;
- scan the library again, then capture.

The fixtures also hold, for the probes above, a series rated above synthetic-child's limit whose season and
episodes have no rating of their own (`Velvet Static`), a movie in two parts (`Stacked Relay`), and
synthetic-adult's `Synthetic versions playlist` of it and the movie with local versions (`Twin Horizon`): what
Jellyfin's code migrations `MigrateRatingLevels`, `MigrateLinkedChildren` and `FixIncorrectOwnerIdRelationships`
were found to change on a database Ferrofin maintained (the emptied playlist is for
`RestorePlaylistChildrenFromMetadata`, which was not).

A new action keeps this command line and these line kinds, and adds the probe that shows it to
`answers.py`.

## Layout

One file per stage and per check family, so later work adds files instead of growing one script:

| File | What |
|---|---|
| [`run.sh`](run.sh) | the run: its settings, names, cleanup and report, route by route |
| [`stage_ferrofin.sh`](stage_ferrofin.sh) | the Ferrofin stage |
| [`stage_postgres.sh`](stage_postgres.sh) | what the Ferrofin stage does more on a route through PostgreSQL |
| [`stage_export.sh`](stage_export.sh) | the export |
| [`stage_jellyfin.sh`](stage_jellyfin.sh) | the Jellyfin stage |
| [`routes.sh`](routes.sh) | the routes |
| [`lib.sh`](lib.sh) | run ids, names, containers, ports and the comparison |
| [`api.py`](api.py) | the HTTP client, the library scan, the settle, the playlists' refresh and the libraries' full refresh |
| [`usage.py`](usage.py) | the usage stage |
| [`answers.py`](answers.py) | the answers both servers give |
| [`checks_boot.py`](checks_boot.py) | Jellyfin's log |
| [`checks_paths.py`](checks_paths.py) | the exported database's stored paths, and the library rows after Jellyfin's scan |
| [`checks_db.py`](checks_db.py) | the exported database's schema and loss report, the copies of Jellyfin's database, the row diff of each window, and the items its scan kept |
| [`allowlist.py`](allowlist.py) | what Jellyfin may change in a window, each entry with its cause, and the check of the entries |
| [`probes.py`](probes.py) | the files Jellyfin serves from the export |
| [`backups.py`](backups.py) | the backups the export copies and leaves out |
| [`livetv.py`](livetv.py) | the Live TV fixture, its setup in Ferrofin and the comparison in Jellyfin |
| [`report.py`](report.py) | `report.html` |

The gate reuses the adoption gate's parts: its fixtures, `smoke.sh`, `lib.sh` (`adoption_normalise`,
`adoption_check_boot_log`, `adoption_check_db`, `adoption_smoke_credentials`), the HTTP client in
`metadata.py` and the recorder and page of `adoption_report.py`.

## Tests

`make test-gates-offline` runs [`tests/`](tests) with no docker, image or fixture. `roundtrip.bats` shortens the
harness's polls with `ROUNDTRIP_POLL_SECONDS`, which is for these tests only and not a setting of a real run.

- [`tests/fake_docker`](tests/fake_docker) plays each container with
  [`tests/fake_server.py`](tests/fake_server.py), and the export with a copy, so whole routes run:
  - the `10.11.8` and `12.4-from-123` routes (`--only`) passing every check on the export, Jellyfin
    running on the 10.11.8 route the code migrations the export left to run;
  - an export that leaves the history as it was (the 10.11.8 route fails with the migration named), one
    that records every id (no code migration runs), one that fails, one that never ends and a run stopped
    during the export, or while docker still creates its container;
  - a route whose first-start log is missing;
  - a Jellyfin whose setup server answers first;
  - a Jellyfin whose copy lost a write (the comparison fails), one whose playlist refresh shares a
    playlist again (the comparison fails on its `shares` line), one that never answers (given up at the
    deadline) and one that exits (named with its status);
  - a Jellyfin whose scan removes an item (its row diff and its counts fail, and its copies stay), one whose full
    refresh scores the libraries' parental rating again (its row diff fails naming the score), one killed
    at its stop, one that logs an error after its startup, one whose second start migrates (each named), and
    an export that leaves a table of Ferrofin's, misses one in its loss report (Jellyfin never boots) or loses
    the settings (every answers comparison fails);
  - a Ferrofin that exits at once, and one that does not exit 0 on TERM;
  - a run stopped mid-stage (it removes its containers and its tag), also while docker creates Jellyfin's;
  - the refusals (no route to run among them), and two runs at the same time sharing nothing, run directories
    included;
  - a route of each other kind: the Debian-layout route, its configuration directory moved apart for
    Ferrofin and its export, a messy route on its own media tree (or failing without it) and the scale route,
    its time and size on its line; and `result.json`, the round trip's in the gates' envelope;
  - a route returning to the Debian layout, in a scratch `routes.sh`: its export run with `--layout debian`, the
    export's `config/` moved out, not copied, and both of Jellyfin's starts given the package's four directories,
    each in its `JELLYFIN_*_DIR` variable, and the port the moved `network.xml` names;
  - the adopted routes through PostgreSQL, each start, copy and export given the settings of the database it uses,
    and the failures: a server that is not given them (PostgreSQL lists no connection), an export that takes the
    SQLite file beside it (every comparison fails), each copy that fails, and a PostgreSQL that never answers or
    exits; and the native one with its seeding, which the fake server does not play, stood in for by a fixture's
    rows, up to the export.
- [`tests/test_routes.py`](tests/test_routes.py) checks `routes.sh` against the fixtures `build-fixtures.sh`
  builds: every fixture has a route, and each route its fixture, the generation Ferrofin adopts it as, the
  first-start log it returns to, a configuration directory exactly where the fixture was written in another
  layout, its kind (a messy or the scale copy, or a path) and the layout Jellyfin returns to, which a route's name
  carries when it is not the image's, so a fixture can have a second route; how a route goes through PostgreSQL,
  which its name carries too; and that the Debian layout is the
  adoption gate's (`gates/adoption/synthetic.py` `DEBIAN`).
- Canned Jellyfin logs exercise `checks_boot.py`, the second start's and the rest of the log's checks included.
- Databases shaped as Jellyfin's tables exercise `checks_paths.py` and what `probes.py` probes; databases with
  Jellyfin's pinned schema exercise `checks_db.py` (a schema or a loss report that misses a table, each kind of
  change explained or not, a tolerance, JSON keys, an image row saved under a new id, a removed or re-added item,
  copies with nothing to compare) and `allowlist.py`'s check of the entries (each kind of entry that cannot apply).
- [`tests/test_backups.py`](tests/test_backups.py) checks how `backups.py` judges an export's and a source's
  `data/backups`, and a backup refused or not written; the fake server makes and lists them on every route above.
- [`tests/test_livetv.py`](tests/test_livetv.py) checks the Live TV fixture's times and how `livetv.py` judges
  Jellyfin's answers; the fake server answers its Live TV calls, so every route above runs it.
- The same fake server, in process, exercises `usage.py` and `answers.py` (a lost write included, a copy
  with no shared playlist or no stale `playlist.xml`, an owner with no session, the versions split and merged,
  the emptied playlist, a playlist the played filter returns) and `api.py`'s settle, playlist refresh (waited
  for, never landing, another mode, no playlist at all) and libraries' full refresh (waited for until every library
  is idle again, never landing, never idle, stamping no item but the folders, no library or no folder row).
- `tests/roundtrip.bats` also runs the 10.11.8 route with an export that leaves to run a code migration the
  export records as applied: it fails, naming it.
