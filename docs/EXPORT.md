# Export to Jellyfin

This page applies to every install: Docker, the Helm chart, the package and the tarball.
There are two ways back.

| | The export | The backup taken before adoption |
|---|---|---|
| What Jellyfin gets | what Ferrofin holds now: accounts with their passwords, watch state, playlists, collections, libraries, settings, artwork | Jellyfin as it was when Ferrofin adopted its database |
| What is lost | Ferrofin's own data and settings, listed in the export's loss report | everything done in Ferrofin since the adoption |
| Which Jellyfin | 12.4, from its docker image | the release and install you had |

Export once you have used Ferrofin, so that the watch state, accounts and playlists come with
you. Restore the backup when you only tried Ferrofin and want Jellyfin as you left it, when you
run Jellyfin from its Debian package or any layout other than its docker image's, or when you
need a Jellyfin release other than 12.4. A database Ferrofin created itself has no backup: the
export is its only way to Jellyfin. Either way, never start Jellyfin on the database Ferrofin
adopted: Jellyfin is not guaranteed to open it.

## What is tested, and what is not

Before every release, the [round-trip gate](../gates/roundtrip/README.md) runs this way back on
22 synthetic libraries: Ferrofin adopts each, scans it and is used, stops and exports it, and
Jellyfin 12.4 starts on the export. The libraries are databases adopted from each supported
Jellyfin release from 10.11.8 to 12.4, one that Ferrofin created itself, one in the Debian
package's layout, and two holding rows of unusual shapes. On each, Jellyfin 12.4 starts on the
export, applies no schema migration, runs only the code migrations whose work Ferrofin has not
done, and changes nothing when it starts again. On every library but the largest (below), after
that start, after its first library scan and after a second start, it answers the gate's
requests as Ferrofin did before it stopped: accounts and sign-in, watch state, the parental
ratings seasons and episodes inherit, playlists and collections, display preferences, devices,
API keys, the libraries and their options, and the dashboard settings the gate compares. Its
Live TV channels, guide and timers, from an M3U tuner and an XMLTV guide, match Ferrofin's
before and after its first guide refresh. It serves every image, chapter image, subtitle and
attachment its database lists and the first trickplay tile of each width, and its scan keeps
every item. Neither its scan nor a full metadata refresh of every library changes a row beyond
the stamps Jellyfin writes on every save, what Jellyfin changes on a database of its own, and
two differences the project accepted: the blurred image placeholder (BlurHash) Jellyfin stores
when it measures an image again, which can differ from Ferrofin's, and a trickplay bandwidth
within 5 %.

Two of these libraries also go this way with the database on a PostgreSQL 17 server, and pass the
same checks. One is adopted from Jellyfin 10.11.11, moved to PostgreSQL with `database copy` once
Ferrofin has scanned it, and used there. The export then reads PostgreSQL, and in a second run
the database is copied back to SQLite and started once before the export. The other is created by
Ferrofin on PostgreSQL.

Not tested, so take each as a limit:

- A real library. Every test library is synthetic and small; the largest, 40,000 cloned
  items, is exported and started but not scanned or refreshed.
- A database an earlier Ferrofin release wrote. Every test library is adopted or created by
  the release under test, so rows written by an older release's code, which keep their shape,
  are not covered.
- Any Jellyfin release but 12.4.
- A PostgreSQL server of another version than 17 or reached over TLS, and a database on PostgreSQL
  that came from another Jellyfin release than 10.11.11.
- A value the way out of PostgreSQL would change without Jellyfin's answers showing it: the
  comparison of the rows reads PostgreSQL through the same conversion as the export.
- An image refresh, a refresh that replaces metadata, or one that fetches remote metadata:
  the gate runs offline, and its refresh reads metadata only and replaces nothing.
- An HDHomeRun tuner or a Schedules Direct guide.
- Jellyfin's plugins reading the settings the export writes for them, and accounts that sign in
  through LDAP-Auth or Single Sign-On: no test library has a plugin installed or such an
  account.
- Jellyfin's client apps: the gate compares the server's API answers.
- Transport-stream videos (`.ts`, `.m2ts`): no test library holds one.
- Going back more than once, or adopting an export into Ferrofin again.

## Before you export

1. **Start the release you export with, once.** The export takes the database as the last
   start left it, and refuses one that the exporting release has not started. After an
   upgrade, start the new release, let it finish starting, and stop it. Export with the same
   release (image tag or package) that last ran.
2. **Stop Ferrofin.** The export refuses while a server or any other program holds the
   database open. It never changes the data directory, so Ferrofin can start on it again.
3. **Make room.** The export writes into a new or empty directory that is not a mount point: it
   writes `<out>.partial` beside it and renames it once complete, so the parent must be
   writable. It copies everything Jellyfin reads (artwork, trickplay, subtitles, playlists,
   library definitions, plugins), writes the configuration as Jellyfin's XML, and needs a
   second copy of the database while it takes its snapshot. It prints those sizes and the free
   space before it copies anything, and refuses when the room is short. A failed export removes
   its partial output and exits non-zero; its last line is the reason.

## Export

The export needs Ferrofin 1.6.0 or later. With Docker (use your own volumes, paths and
release tag; the image runs as uid 1000):

```sh
docker stop ferrofin
sudo install -d -o 1000 -g 1000 /srv/jellyfin-export
docker run --rm \
  -v ferrofin-data:/data \
  -v /srv/media:/media:ro \
  -v /srv/jellyfin-export:/export \
  ghcr.io/mangoleaf/ferrofin:vX.Y.Z export-jellyfin --out /export/jellyfin
```

Mount the data directory as the server's container does, and the media at the path Ferrofin
sees it: the export checks there for the playlists and collections kept in media libraries,
and its report says which it could not check. Give it the same `FERROFIN_*` variables and flags
as the server's container too: the export reads the server's settings from them (its
configuration directory, its port, the MusicBrainz server and Studio Images repository it
writes into those plugins' settings).

With the package or the tarball:

```sh
sudo systemctl stop ferrofin
sudo install -d -o ferrofin -g ferrofin /srv/jellyfin-export
sudo -u ferrofin ferrofin-server --config /etc/ferrofin/config.toml \
  export-jellyfin --out /srv/jellyfin-export/jellyfin
```

On Kubernetes, scale the deployment to 0, then run the Docker command's image and arguments in
a pod that mounts the data volume at `/data`, the media, and a volume for the output, with
`--out` naming a new directory inside that volume, from the image of the release that last ran.

The export finds the data directory as the server does (`--data-dir`, `FERROFIN_DATA_DIR`,
`config.toml`). The output is in the layout of Jellyfin's docker image, for a volume mounted at
`/config`: every stored path inside Ferrofin's own directories is rewritten onto it. Media
paths are kept as they are. Other layouts, such as the Debian package's or directories you
name, are not written yet.

### With the database on PostgreSQL

The same command exports an install that [runs on PostgreSQL](CONFIG.md#database): the database
from the PostgreSQL server, the rest from the data directory. Give it the server's own
`FERROFIN_DATABASE_*` settings, the password among them, and with Docker the network the server's
container reaches PostgreSQL on.

- **Without those settings it refuses.** A server on PostgreSQL leaves the file
  `ferrofin-on-postgresql` in the data directory, and while it is there the command does not
  export a SQLite database, which could be the old one from before the move.
  [`database copy --to sqlite`](CONFIG.md#copying-the-database-to-postgresql-and-back) removes the
  file. With the settings, the export leaves out an old SQLite database in the data
  directory, and `config.toml` and the password file, which can hold the database's password.
  Before it copies anything, it prints which database it reads.
- **PostgreSQL is only read.** The export refuses while a Ferrofin server runs on that database,
  and a database that this build has not started on.
- **Room:** it copies the database into a temporary SQLite file inside `<out>.partial` and works on
  that, so it needs twice the size PostgreSQL reports for the database, besides the other files.
  The temporary file is removed when the export is done and when it fails. An export that was
  killed leaves `<out>.partial`; the next one names it, and you delete it.
- **The exported database belongs to the user who ran the command**, and nobody else can read or
  write it. Run Jellyfin as that user, or give the output to Jellyfin's user with `chown -R`.
- What PostgreSQL holds and SQLite cannot (a `NaN`) stops the export, which names the row, as
  [the copy](CONFIG.md#copying-the-database-to-postgresql-and-back) does.

You can also go back to SQLite first: move the old SQLite file out of the data directory, run
[`database copy --to sqlite`](CONFIG.md#copying-the-database-to-postgresql-and-back), start Ferrofin
once without the database settings, stop it, and export without them too.

## Read the loss report

The export prints what it wrote and a loss report, which it also saves as
`ferrofin-export-report.txt` in the output. Read it before Jellyfin starts. Each line says what
was left behind and what to do about it:

- **Ferrofin's own tables**, removed from the exported database, each with its row count and
  where what it held went: data Jellyfin has no place for, such as Intro Skipper's analysis and
  the links from Single Sign-On identities to accounts.
- **What Jellyfin will change on its first start**: for a database adopted from a Jellyfin
  release older than 12.2, the code migrations Jellyfin runs on it, with the rows each changes
  here, and the free space that start needs (below); and those Jellyfin does not run, because
  Ferrofin already did that work.
- **Settings Jellyfin is not given**: Ferrofin's own settings, and every setting given in
  `config.toml`, a `FERROFIN_*` variable or a flag (except the MusicBrainz server and the
  Studio Images repository, which are written into those plugins' settings). Ferrofin's
  configuration file, which can hold passwords and keys, is left out of the copy.
- **Live TV**: the tuners, guide providers, timers and series timers written for Jellyfin,
  and every file and address Jellyfin's container must reach before its first guide refresh.
  A guide refresh that cannot read a tuner's channels deletes them, with their favourites,
  their guide and every timer on them, as Jellyfin does on any refresh.
- **Plugins**: the settings written for each plugin with a Jellyfin counterpart (the metadata
  plugins Jellyfin builds in, LDAP-Auth, Intro Skipper, Merge Versions, File Transformation,
  OpenSubtitles, JavaScript Injector, the administrator's scripts only: those Ferrofin's
  extensions registered are not written, and SmartLists, its schedule times as the
  durations Jellyfin's settings file holds), where the plugin reads them; SmartLists' lists
  (`data/smartlists/`) are copied with the rest of `data/`; those not built into
  Jellyfin read them only once installed, from Jellyfin's catalogue or, for a third-party
  plugin, the repository its author publishes. Ferrofin's own plugins (Single Sign-On, WASM
  plugins) have no counterpart, so nothing in Jellyfin would read their settings or the data they
  stored, which can hold passwords and keys: both are left out of the copy, and the report names
  each such plugin.
  Ferrofin never ran Jellyfin's .NET plugins: install the ones you use again. A whole-number
  setting that holds a fraction (an Intro Skipper offset saved by v1.6.0 or v1.6.1) is written
  rounded to the nearest whole number and named here.
- **Files and stored paths**: what was left out of the copy and why: Ferrofin's cache, logs and
  web client, and the copies of the database it took before it changed it
  (`jellyfin.db.pre-ferrofin` among them), which stay in Ferrofin's data directory. So do the
  leftovers of unfinished backups, restores and saves, which the report counts.
- **Backups and scheduled tasks**: how many backups Ferrofin made in `data/backups`. They are left
  out of the copy: Jellyfin cannot restore them, and they can hold a whole database and Ferrofin's
  settings, with password hashes, tokens and passwords. They stay in Ferrofin's data directory,
  and whoever deletes that directory deletes them. Backups that Jellyfin made before adoption are
  copied. And the scheduled tasks, which keep the triggers Jellyfin had before adoption, or its
  defaults.

## Start Jellyfin

1. **Leave room for the first start.** For a database adopted from a Jellyfin release older
   than 12.2, Jellyfin copies the database into `data/SQLiteBackups` before its migrations and
   rebuilds it after them, so the output's volume needs about twice the database's size free;
   the loss report gives the figure. The copy is deleted once the start succeeds. A start whose
   migrations fail logs the migration and its error, puts the database back from the copy and
   keeps the copy, so each failed try leaves one more there. It puts back the database only,
   not the files the migrations before the failure changed: fix the cause the log names, then
   export again into a new directory rather than starting Jellyfin on this one again, and delete
   the failed output.
2. **Run Jellyfin 12.4's docker image with the output as its `/config`:**

   ```sh
   sudo install -d -o 1000 -g 1000 /srv/jellyfin-cache
   docker run -d --name jellyfin --user 1000:1000 \
     -v /srv/jellyfin-export/jellyfin:/config \
     -v /srv/jellyfin-cache:/cache \
     -v /srv/media:/media:ro \
     -p 8096:8096 \
     jellyfin/jellyfin:12.4
   ```

   - Run it as the user that owns the output, and give that user the cache directory: uid 1000
     when the Docker image exported it, the `ferrofin` user's ids (`id ferrofin`) when the
     package did.
   - Mount the media at the same paths as in Ferrofin: the libraries name them.
   - Jellyfin listens on the HTTP port saved on Ferrofin's Networking page, 8096 unless it was
     changed there; publish that port in `-p`.
3. **Wait for the first start.** When it runs migrations, Jellyfin then optimises the database
   before it serves anything, so the first start takes longer than later ones. On the gate's
   40,000-item library it took 14 s against 3 s for the second: one measurement, on one host,
   not a promise for a real library.
4. **Sign in** with your usual account and password. The server keeps Ferrofin's server id, as
   adoption kept Jellyfin's. Two kinds of account cannot sign in yet: those that sign in
   through LDAP-Auth, until that plugin is installed, and those Single Sign-On created
   ([`SINGLE_SIGN_ON.md`](SINGLE_SIGN_ON.md#export-to-jellyfin) says how to give them a
   password).
5. **Check the libraries straight away.** Jellyfin does not scan at its start, but its
   scheduled scan runs an hour after it when the output holds no earlier run of the scan (a
   database Ferrofin created, or an adoption that did not copy Jellyfin's task history), and
   12 hours after the start otherwise. A scan removes the items whose files it cannot find,
   so open Dashboard → Libraries first and check that every folder is there with its files.
   Then run Scan All Libraries.

## Going back by restoring the backup

Stop Ferrofin and start Jellyfin on the installation you backed up before adoption
([Migrate an existing Jellyfin installation](INSTALL.md#migrate-an-existing-jellyfin-installation)), or
put Ferrofin's `jellyfin.db.pre-ferrofin` back as that installation's `data/jellyfin.db`. That
copy is the database as Jellyfin left it, older than every change Ferrofin made, so everything
done in Ferrofin since the adoption is lost.
