# Installing on bare metal (systemd)

The Docker image and Helm chart in the [README](../README.md#quickstart) bundle everything.
This page is the other path: Ferrofin as a Debian package (or the release tarball) on a
Debian/Ubuntu host under systemd, with jellyfin-ffmpeg and the jellyfin-web client from
Jellyfin's own apt repository.

| Path | What lives there |
|---|---|
| `/usr/bin/ferrofin-server` | the binary (the `.deb` puts it here) |
| `/etc/ferrofin/config.toml` | configuration ([`docs/CONFIG.md`](CONFIG.md)); a conffile, never overwritten on upgrade |
| `/lib/systemd/system/ferrofin.service` | the unit ([`contrib/systemd/ferrofin.service`](../contrib/systemd/ferrofin.service)) |
| `/var/lib/ferrofin` | `jellyfin.db`, `cache/` (transcodes), `log/`, `plugins/`, `config/` |
| `/usr/lib/jellyfin-ffmpeg/` | jellyfin-ffmpeg (`ffmpeg`, `ffprobe`), from the `jellyfin-ffmpeg8` package |
| `/usr/share/jellyfin/web/` | jellyfin-web's built client, from the `jellyfin-web` package, served at `/web` |

## 1. Jellyfin's apt repository (ffmpeg and the web client)

Ferrofin does not ship its own ffmpeg. It uses **jellyfin-ffmpeg**, the same build the
release image bundles: SIMD tonemapping, current libx264/libx265, `libfdk_aac`, and
`--enable-chromaprint` for the intro skipper. Your distro's `ffmpeg` works for basic
transcodes but lacks several of those, and Ferrofin plans every transcode against the
binary it probes at startup, so the package depends on `jellyfin-ffmpeg8` and `jellyfin-web`
outright. apt can only satisfy that once the repository is configured:

```sh
sudo apt-get install -y ca-certificates curl gnupg
curl -fsSL https://repo.jellyfin.org/jellyfin_team.gpg.key \
  | sudo gpg --dearmor -o /usr/share/keyrings/jellyfin.gpg
echo "deb [signed-by=/usr/share/keyrings/jellyfin.gpg] https://repo.jellyfin.org/debian $(. /etc/os-release; echo "$VERSION_CODENAME") main" \
  | sudo tee /etc/apt/sources.list.d/jellyfin.list
sudo apt-get update
```

Replace `debian` with `ubuntu` in the repository line on Ubuntu. Do **not** install the
`jellyfin-server` package on the same host unless you mean to run both; they would race for
port 8096.

## 2. Install the package

Download the `.deb` for your architecture from the
[releases page](https://github.com/mangoleaf/ferrofin/releases) and install it; apt pulls
`jellyfin-ffmpeg8` and `jellyfin-web` with it:

```sh
V=$(curl -fsSL https://api.github.com/repos/mangoleaf/ferrofin/releases/latest \
  | sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p')   # latest release, without its v
A=$(dpkg --print-architecture)                        # amd64 or arm64
curl -fsSLO "https://github.com/mangoleaf/ferrofin/releases/download/v$V/ferrofin_${V}_$A.deb"
sudo apt-get install -y "./ferrofin_${V}_$A.deb"
```

v1.3.1 is the only release whose packages are named `ferrofin_1.3.1-1_$A.deb`
([#36](https://github.com/mangoleaf/ferrofin/issues/36)); apt upgrades from it normally.

The package creates the `ferrofin` system user and `/var/lib/ferrofin`, installs the
unit, and **does not enable or start it**: configure a password or be ready to complete
the web setup wizard on first boot. Give the `ferrofin` user read access to your
media, typically by adding it to the group that owns the library. Keep the service stopped
until you choose the fresh-install or migration procedure in step 4 below.

### Without the package: the release tarball

The tarball carries the binary and its license files (`LICENSE`, `copyright`,
`THIRD-PARTY-NOTICES.txt`). Do step 1, install the two packages by hand
(`sudo apt-get install -y jellyfin-ffmpeg8 jellyfin-web`), and with a checkout of this
repository for the `contrib/` files:

```sh
V=v1.0.1; T=x86_64-unknown-linux-gnu             # or aarch64-unknown-linux-gnu
curl -fsSLO "https://github.com/mangoleaf/ferrofin/releases/download/$V/ferrofin-$V-$T.tar.gz"
curl -fsSLO "https://github.com/mangoleaf/ferrofin/releases/download/$V/ferrofin-$V-$T.tar.gz.sha256"
sha256sum -c "ferrofin-$V-$T.tar.gz.sha256"
tar xzf "ferrofin-$V-$T.tar.gz"
sudo install -m 755 "ferrofin-$V-$T/ferrofin-server" /usr/local/bin/ferrofin-server
sudo useradd --system --user-group --home /var/lib/ferrofin --shell /usr/sbin/nologin ferrofin
sudo install -d -o ferrofin -g ferrofin -m 0750 /var/lib/ferrofin
sudo install -d /etc/ferrofin
sudo install -o root -g ferrofin -m 640 contrib/debian/config.toml /etc/ferrofin/config.toml
sudo install -m 644 contrib/systemd/ferrofin.service /etc/systemd/system/ferrofin.service
sudo mkdir -p /etc/systemd/system/ferrofin.service.d
printf '[Service]\nExecStart=\nExecStart=/usr/local/bin/ferrofin-server --config /etc/ferrofin/config.toml\n' \
  | sudo tee /etc/systemd/system/ferrofin.service.d/binary.conf
sudo systemctl daemon-reload
```

The drop-in repoints `ExecStart=` at `/usr/local/bin`; everything else in the unit is
shared with the package. The unit is installed but **not started yet**. Choose the
fresh-install or migration procedure below before starting it.

To check an installed binary, from the package or the tarball, for known vulnerabilities, see
[`SECURITY.md`](../SECURITY.md#checking-a-binary-for-known-vulnerabilities).

### RAR comics

A `.cbr` comic that is really a RAR archive gets its cover from `7z` on `PATH`, or `bsdtar`
when 7z is absent or cannot decode RAR, looked for when the first one is read; restart the
server after installing either. Without one it gets no cover, and the server logs that once.
Debian's and Ubuntu's 7-Zip decodes RAR only with its plugin from the non-free (Debian) or
multiverse (Ubuntu) component, so install `7zip 7zip-rar` (`p7zip-full p7zip-rar` on older
releases), or `libarchive-tools` for bsdtar. The Docker image ships 7z with the plugin.

## 3. The unit

The unit runs as the `ferrofin` user with no extra sandboxing, like Jellyfin's own unit.
It adds the `render` group (`SupplementaryGroups=render`) so VAAPI/QSV transcoding can open
`/dev/dri/renderD*` without changing the user's group membership. The unit names ffmpeg, ffprobe
and the web client explicitly through `FERROFIN_FFMPEG_PATH`, `FERROFIN_FFPROBE_PATH` and
`FERROFIN_WEB_DIR`, because systemd's `PATH` does not include `/usr/lib/jellyfin-ffmpeg`
and discovery would otherwise land on Debian's `/usr/bin/ffmpeg`.

## 4. First startup: choose one path

### Fresh install

If you are migrating from Jellyfin, skip this subsection. Starting against an empty data
directory creates `ferrofin.db` and JSON configuration, which take precedence over the
Jellyfin database and XML files you would copy later.

For a headless first boot, you can set `admin_password` in
`/etc/ferrofin/config.toml` using `sudoedit` before starting the service. A local
config file is sufficient: the package makes it readable only by root and the
`ferrofin` group (`root:ferrofin`, mode `0640`). No secret-management service is
required. Once the account exists, you can remove the `admin_password` entry;
it is only used when creating the first user and does not reset existing passwords.
Alternatively, leave it unset and set the password in the web setup wizard.
Ferrofin does not generate or log an administrator password.

```sh
sudo systemctl enable --now ferrofin
journalctl -u ferrofin -f                         # startup diagnostics
```

Open `http://host:8096/web`.

### Migrate an existing Jellyfin installation

Ferrofin supports database adoption from **Jellyfin 10.11.8, 10.11.9, 10.11.10, 10.11.11,
12.0.0, 12.1.0, 12.2.0, 12.3.0 and 12.4.0**. The 10.11–12.1 releases passed the live adoption
suite on 2026-09-16; the three 12.2 upgrade paths passed it on synthetic fixtures on 2026-10-17
(the fresh 12.2 install on 2026-10-21). A 12.3 or 12.4 database records 12.2's migration set and
adopts as that generation; the 12.3 and 12.4 paths passed the live suite on synthetic fixtures on
2026-10-29. The
[support matrix and test record](../gates/adoption/README.md#supported-and-tested-versions)
identify the tested fixture paths and the server images used.

The gate checks the exact migration history and refuses unknown or incomplete histories;
support does not extend automatically to other 10.11.x or 12.x releases. Upgrade an older
installation to a supported version under Jellyfin before copying it; do not edit migration
history to bypass the check. Keep the original Jellyfin installation intact until Ferrofin
has been verified so you can roll back if needed.

#### Stop both servers and copy the Jellyfin state

Install `rsync` and stop both services before copying. Run the checked-in script from a
Ferrofin checkout. It uses the Debian package paths by default and assigns the copied files
to the `ferrofin` user. Ferrofin's `data_dir` has the same layout as Jellyfin's
`/var/lib/jellyfin`, so each path keeps its relative position; the `data/` inside each
holds the database, playlists, collections and trickplay images:

| Jellyfin | Ferrofin | Contents |
|---|---|---|
| `/var/lib/jellyfin/data/jellyfin.db` (and `-wal`/`-shm`) | `{data_dir}/data/` | the database |
| `/var/lib/jellyfin/data/playlists/`, `collections/` | `{data_dir}/data/` | playlist and collection folders |
| `/var/lib/jellyfin/data/trickplay/` | `{data_dir}/data/trickplay/` | trickplay images (seek previews) |
| `/var/lib/jellyfin/root/default/` | `{data_dir}/root/default/` | library definitions |
| `/var/lib/jellyfin/metadata/` | `{data_dir}/metadata/` | images and downloaded metadata |
| `/etc/jellyfin/` | `{config_dir}/` | XML configuration |
| `/var/lib/jellyfin/plugins/configurations/LDAP-Auth.xml` | `{data_dir}/plugins/configurations/` | LDAP-Auth's settings, if Jellyfin used it |
| `/var/lib/jellyfin/plugins/configurations/Jellyfin.Plugin.{Tmdb,Omdb,MusicBrainz,AudioDb,StudioImages,ListenBrainz}.xml` | `{data_dir}/plugins/configurations/` | the settings of the metadata plugins Jellyfin builds in |
| `/var/lib/jellyfin/plugins/configurations/IntroSkipper.xml`, `Jellyfin.Plugin.{MergeVersions,FileTransformation,OpenSubtitles}.xml` | `{data_dir}/plugins/configurations/` | the settings of Intro Skipper, Merge Versions, File Transformation and OpenSubtitles, if Jellyfin used them |

The script reads `data_dir` and `config_dir` from `/etc/ferrofin/config.toml`. The package
sets only `data_dir`, so `config_dir` is `{data_dir}/config`; `/etc/ferrofin` keeps just
`config.toml` and stays read-only to the service.

Trickplay images can be the largest part of Jellyfin's `data/`: check that `data_dir` has
room for them first (`du -sh /var/lib/jellyfin/data/trickplay`). The script copies them
last. Only libraries with trickplay image extraction on use them; for a library with it off
that does not save trickplay beside its media, Ferrofin's trickplay refresh deletes the
copy, as Jellyfin's does. Trickplay a library saves beside its media stays there.

The rest of Jellyfin's `data/` (subtitle and attachment extraction caches, backups, task
history) is not copied, nor are `plugins/` and `Subtitle Edit/`, except the plugin
settings Ferrofin imports on the first start from `plugins/configurations/`:
`LDAP-Auth.xml`, the LDAP-Auth plugin's, the `Jellyfin.Plugin.*.xml` files of the
metadata plugins Jellyfin builds in (TMDb, OMDb, MusicBrainz, AudioDB, Studio Images,
ListenBrainz), and those of Intro Skipper (`IntroSkipper.xml`), Merge Versions, File
Transformation and OpenSubtitles. An import never replaces settings already saved in Ferrofin. OpenSubtitles'
mark of an account the service refused (`CredentialsInvalid`) is not imported: Ferrofin
finds that out again at its first sign-in. The community SSO-Auth plugin's
`SSO-Auth.xml` is not imported: Ferrofin's Single Sign-On starts off, and its providers are added
again ([`SINGLE_SIGN_ON.md`](SINGLE_SIGN_ON.md#adopting-a-jellyfin-that-used-the-sso-auth-plugin)).
`root/default/` holds only the library definitions (`.mblink` files naming each media path);
media stays where it is.

```sh
sudo systemctl stop jellyfin ferrofin
sudo apt-get install -y rsync
sudo scripts/migrate-jellyfin.sh
```

The script must run after installing Ferrofin but before its first start. It refuses to
copy over an existing Ferrofin database, because `--ignore-existing` would otherwise
silently keep that database instead of adopting Jellyfin's. It leaves the original
Jellyfin files untouched. For Docker or other non-Debian layouts, `--help` lists the options
for the Jellyfin and Ferrofin directories.

Jellyfin .NET plugins cannot run in Ferrofin; they require Ferrofin-compatible
replacements. `network.xml` carries remote-access policy, IP filters, trusted proxies,
local-network definitions, the base URL the server is served under and the ports it
listens on (unless `FERROFIN_PORT`, `--port` or `FERROFIN_HTTPS_PORT` pins them). A copied symbolic
link still points at its original target, so ensure any linked external state remains
available to Ferrofin. If Jellyfin uses custom cache, metadata, or configuration paths,
copy those separately to the configured Ferrofin paths.

#### Unicode usernames

Usernames retain their displayed spelling. Lookup and uniqueness use ICU simple uppercase
with .NET's invariant-casing exceptions: `münchen` and `MÜNCHEN` identify the same
account, but `i` and dotless `ı` remain distinct. This also applies to account creation
and renaming. Accents are not stripped and visually similar letters from different
scripts are not merged.

Older Ferrofin installations may already contain case-variant duplicates. Migration
checks all normalized keys before changing username data and refuses collisions with
the account IDs and names. Resolve conflicting names in the original installation,
then retry from a clean copy. Do not delete or combine accounts to bypass the error.

#### Check paths, start, and verify adoption

Keep media available at the paths stored by Jellyfin, or update the library paths before
scanning. If Jellyfin used a custom metadata directory, copy its contents into the new
`metadata/` directory: the XML import intentionally excludes Jellyfin's `MetadataPath`.
Machine-specific encoder, cache, and certificate paths are also not automatically carried
over; configure those for this host, including HTTPS if your deployment requires it.

The database still names `/var/lib/jellyfin` and `/etc/jellyfin` for the library folders,
artwork and profile images. The first start points each of those paths at the copy under
Ferrofin's directories, but only where the copy exists; a path whose file is missing keeps
its old value. So copy everything before that start.

```sh
sudo systemctl enable --now ferrofin
journalctl -u ferrofin -f
```

Verify the following before resuming normal use:

- The journal reports database adoption and the `jellyfin.db.pre-ferrofin` backup beside
  the adopted database. Investigate any configuration-import warnings.
- The journal reports "rewrote stored paths under a previous program-data directory", after
  a snapshot (`jellyfin.db.pre-program-data-move`). That copy holds the database just before
  the rewrite, already adopted and migrated, so it is not a way back to Jellyfin:
  `jellyfin.db.pre-ferrofin` is.
  Moving Ferrofin's own data directory later is handled the same way.
- Your existing users can log in, and watch history, libraries, library settings, and
  artwork are present. Library `options.xml` files are imported into `options.json`.
- The server keeps Jellyfin's identity: `/System/Info/Public` reports the same `Id` as
  Jellyfin's `data/device.txt`, so apps that already know the server reconnect without
  being added again. Ferrofin reads it from `data/device.txt` under its data directory on
  the first start, before it has stored an id of its own (`config/system_id`); if you
  copied only `jellyfin.db`, copy `device.txt` to that place too.
- Remote access, IP filters, trusted proxies, and local-network definitions match your
  intended policy; check them before exposing the replacement server to remote clients.
- Playback uses the configured jellyfin-ffmpeg executable.

The copy includes all source files, but only settings supported by Ferrofin are imported;
review warnings about unsupported fields. Keep Jellyfin stopped while Ferrofin uses the
same media paths, and prevent its service/container from automatically restarting.

To roll back before retiring Jellyfin, stop Ferrofin and restart Jellyfin against its
untouched original state; changes made in Ferrofin are not in it. Do not point Jellyfin at
the adopted database: Jellyfin is not guaranteed to open it. To take what you did in
Ferrofin back to Jellyfin, export it ([Going back to Jellyfin](#going-back-to-jellyfin)).
See [`docs/UPGRADING.md`](UPGRADING.md).

## Upgrading

Install the new `.deb` the same way; a running server is restarted by the package, and
`/etc/ferrofin/config.toml` is a conffile, so your edits survive. For a tarball install,
replace the binary in `/usr/local/bin` and `systemctl restart ferrofin`.

Ferrofin's own migrations run on start. A database that a newer version has migrated may
not open under an older one, so back up `jellyfin.db` before a major upgrade. `apt-get
remove` keeps `/etc/ferrofin` and `/var/lib/ferrofin`; `apt-get purge` removes the
configuration and still leaves `/var/lib/ferrofin` (the database and the pre-adoption
Jellyfin backup) for you to delete by hand.

## Going back to Jellyfin

This section applies to every install: Docker, the Helm chart, the package and the tarball.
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

### What is tested, and what is not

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

Not tested, so take each as a limit:

- A real library. Every test library is synthetic and small; the largest, 40,000 cloned
  items, is exported and started but not scanned or refreshed.
- A database an earlier Ferrofin release wrote. Every test library is adopted or created by
  the release under test, so rows written by an older release's code, which keep their shape,
  are not covered.
- Any Jellyfin release but 12.4.
- An image refresh, a refresh that replaces metadata, or one that fetches remote metadata:
  the gate runs offline, and its refresh reads metadata only and replaces nothing.
- An HDHomeRun tuner or a Schedules Direct guide.
- Jellyfin's plugins reading the settings the export writes for them, and accounts that sign in
  through LDAP-Auth or Single Sign-On: no test library has a plugin installed or such an
  account.
- Jellyfin's client apps: the gate compares the server's API answers.
- Transport-stream videos (`.ts`, `.m2ts`): no test library holds one.
- Going back more than once, or adopting an export into Ferrofin again.

### Before you export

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

### Export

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

### Read the loss report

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
  Studio Images repository, which are written into those plugins' settings).
- **Live TV**: the tuners, guide providers, timers and series timers written for Jellyfin,
  and every file and address Jellyfin's container must reach before its first guide refresh.
  A guide refresh that cannot read a tuner's channels deletes them, with their favourites,
  their guide and every timer on them, as Jellyfin does on any refresh.
- **Plugins**: the settings written for each plugin with a Jellyfin counterpart (the metadata
  plugins Jellyfin builds in, LDAP-Auth, Intro Skipper, Merge Versions, File Transformation and
  OpenSubtitles), where the plugin reads them; those not built into Jellyfin read them only
  once installed from Jellyfin's catalogue. Ferrofin's own plugins (Single Sign-On, WASM
  plugins) have no counterpart, and their settings are not carried. Ferrofin never ran
  Jellyfin's .NET plugins: install the ones you use again.
- **Files and stored paths**: what was left out of the copy (Ferrofin's cache, logs and web
  client) and why.
- **Backups and scheduled tasks**: Ferrofin's backup archives, which Jellyfin cannot restore,
  and the scheduled tasks, which keep the triggers Jellyfin had before adoption, or its defaults.

### Start Jellyfin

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
   ([`SINGLE_SIGN_ON.md`](SINGLE_SIGN_ON.md#going-back-to-jellyfin) says how to give them a
   password).
5. **Check the libraries straight away.** Jellyfin does not scan at its start, but its
   scheduled scan runs an hour after it when the output holds no earlier run of the scan (a
   database Ferrofin created, or an adoption that did not copy Jellyfin's task history), and
   12 hours after the start otherwise. A scan removes the items whose files it cannot find,
   so open Dashboard → Libraries first and check that every folder is there with its files.
   Then run Scan All Libraries.

### Going back by restoring the backup

Stop Ferrofin and start Jellyfin on the installation you backed up before adoption
([Migrate an existing Jellyfin installation](#migrate-an-existing-jellyfin-installation)), or
put Ferrofin's `jellyfin.db.pre-ferrofin` back as that installation's `data/jellyfin.db`. That
copy is the database as Jellyfin left it, older than every change Ferrofin made, so everything
done in Ferrofin since the adoption is lost.
