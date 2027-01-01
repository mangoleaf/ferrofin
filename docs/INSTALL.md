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
| `/var/lib/ferrofin` | the database (`ferrofin.db`, or the `jellyfin.db` you brought from Jellyfin), `cache/` (transcodes), `log/`, `plugins/`, `config/` |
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

### Without installing: the AppImage

For a quick try on an x86_64 desktop, releases from v1.7.0 also carry an AppImage: the whole server in
one file of about 154 MB, with the same binary, the web client the Docker image serves and Jellyfin's
ffmpeg. It needs glibc 2.34 or later (Ubuntu 22.04, Debian 12) and runs as you, with its data in
`~/.local/share/ferrofin`. Covers of RAR comics need `7z` or `bsdtar` on the machine
([RAR comics](#rar-comics)).

```sh
V=$(curl -fsSL https://api.github.com/repos/mangoleaf/ferrofin/releases/latest \
  | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p')
curl -fsSLO "https://github.com/mangoleaf/ferrofin/releases/download/$V/ferrofin-$V-x86_64.AppImage"
curl -fsSLO "https://github.com/mangoleaf/ferrofin/releases/download/$V/ferrofin-$V-x86_64.AppImage.sha256"
sha256sum -c "ferrofin-$V-x86_64.AppImage.sha256"
chmod +x "ferrofin-$V-x86_64.AppImage"
"./ferrofin-$V-x86_64.AppImage" --bind 127.0.0.1
```

Open <http://localhost:8096> on the same machine and set the administrator's password: until then
the account has none, which is why the command listens on this machine only. Leave
`--bind 127.0.0.1` out afterwards to reach the server from other devices.

To serve another web client, set `FERROFIN_WEB_DIR` to its directory. `web_dir` in `config.toml` has no
effect here: the AppImage sets that variable when you do not, and it wins over the file.

Another ffmpeg is used when one is configured: with `--ffmpeg`, `FERROFIN_FFMPEG_PATH`, `ffmpeg_path` in
`config.toml`, or the encoder path of an adopted Jellyfin's encoding configuration. One that is only on
`PATH` is not: the AppImage's own comes first.

Hardware transcoding uses the graphics drivers installed on the machine. NVENC was tested with this
ffmpeg; VAAPI and QSV were not. Choose only hardware the machine has: as in Jellyfin, a video that has
to be transcoded does not play while the dashboard names hardware that is missing.

It mounts itself with FUSE: the runtime brings its own library, so only `fusermount3` or
`fusermount` (from `fuse3` or `fuse`) must be on `PATH`, not `libfuse2`. Without FUSE, as in most
containers, unpack it once and run the result. A minimal container also needs the `ca-certificates`
package, without which the server does not start.

```sh
"./ferrofin-$V-x86_64.AppImage" --appimage-extract > /dev/null
./squashfs-root/AppRun --bind 127.0.0.1
```

Avoid `APPIMAGE_EXTRACT_AND_RUN=1` for the server: the AppImage then starts it as a second process and
does not pass signals on, so stopping the AppImage leaves the server running. For a service, use the
package or the tarball.

`ferrofin-<version>-appimage-sources.tar.gz`, beside it on the release, is the source of the runtime
that mounts it and of the LGPL library in that runtime. You do not need it to run the server. The
licenses of the ffmpeg inside, and where its source is, are in
[`contrib/appimage/FFMPEG-NOTICES.txt`](../contrib/appimage/FFMPEG-NOTICES.txt), which the AppImage
carries too.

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
| `/var/lib/jellyfin/plugins/configurations/IntroSkipper.xml`, `Jellyfin.Plugin.{MergeVersions,FileTransformation,OpenSubtitles,JavaScriptInjector}.xml` | `{data_dir}/plugins/configurations/` | the settings of Intro Skipper, Merge Versions, File Transformation, OpenSubtitles and JavaScript Injector, if Jellyfin used them |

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
Transformation, OpenSubtitles and JavaScript Injector (the administrator's own scripts:
those other Jellyfin plugins registered are not imported). An import never replaces settings already saved in Ferrofin. OpenSubtitles'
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
Ferrofin back to Jellyfin, export it ([Export to Jellyfin](EXPORT.md)).
See [`docs/UPGRADING.md`](UPGRADING.md).

## PostgreSQL instead of SQLite

Ferrofin keeps its database in a SQLite file in `/var/lib/ferrofin`, which needs no setup. To use a
PostgreSQL server of your own instead, for a new install or one you already have, follow
[Running on PostgreSQL](POSTGRESQL.md).

## Upgrading

Install the new `.deb` the same way; a running server is restarted by the package, and
`/etc/ferrofin/config.toml` is a conffile, so your edits survive. For a tarball install,
replace the binary in `/usr/local/bin` and `systemctl restart ferrofin`.

Ferrofin's own migrations run on start. A database that a newer version has migrated may
not open under an older one, so back up the database before a major upgrade; on PostgreSQL, make a
[dump](POSTGRESQL.md#backups) before every upgrade. `apt-get
remove` keeps `/etc/ferrofin` and `/var/lib/ferrofin`; `apt-get purge` removes the
configuration and still leaves `/var/lib/ferrofin` (the database and the pre-adoption
Jellyfin backup) for you to delete by hand.

<!-- Keep this heading: docs/UPGRADING.md and links into main use #export-to-jellyfin. -->
## Export to Jellyfin

The way back to Jellyfin, for every install, is in [Export to Jellyfin](EXPORT.md): exporting
what Ferrofin holds now, or restoring the backup taken before adoption.
