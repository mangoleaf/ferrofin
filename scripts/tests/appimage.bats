#!/usr/bin/env bats
# Tests for scripts/appimage.sh. Each test runs the script in a throwaway tree with a fake `curl`,
# a fake `mksquashfs` and an empty cache, so nothing is downloaded or really packed: what is
# asserted is what the script refuses, that a refusal leaves nothing behind, what it hands to
# mksquashfs and writes when it succeeds, and how the start script it writes starts the server.

setup() {
  TREE="$BATS_TEST_TMPDIR/tree"
  REPO="$BATS_TEST_DIRNAME/../.."
  mkdir -p "$TREE/scripts" "$TREE/target" "$TREE/contrib/debian" "$TREE/contrib/appimage" \
    "$TREE/docs/assets" "$BATS_TEST_TMPDIR/bin"
  cp "$REPO/scripts/appimage.sh" "$TREE/scripts/"
  cp "$REPO/LICENSE" "$TREE/"
  cp "$REPO/contrib/debian/copyright" "$TREE/contrib/debian/"
  cp "$REPO/contrib/appimage/"*-NOTICES.txt "$TREE/contrib/appimage/"
  cp "$REPO/docs/assets/ferrofin-logo.png" "$TREE/docs/assets/"
  echo "notices" >"$TREE/target/THIRD-PARTY-NOTICES.txt"
  WEB="$BATS_TEST_TMPDIR/web client"
  mkdir -p "$WEB/assets"
  echo "<html>" >"$WEB/index.html"
  echo "GPL-2.0" >"$WEB/LICENSE"
  echo "jellyfin-web" >"$WEB/SOURCE.txt"
  echo "asset" >"$WEB/assets/a.js"
  TAG=$(sed -n 's/^RUNTIME_TAG=//p' "$TREE/scripts/appimage.sh")
  export XDG_CACHE_HOME="$BATS_TEST_TMPDIR/cache"
  export CALLS="$BATS_TEST_TMPDIR/calls"
  DIST="$BATS_TEST_TMPDIR/dist"
  export SERVED="$BATS_TEST_TMPDIR/served" PACKED="$BATS_TEST_TMPDIR/packed"
  # Writes $SERVED/<the URL's last part> to the -o file, or, when there is none, something that is
  # not the runtime, as a tampered mirror would.
  cat >"$BATS_TEST_TMPDIR/bin/curl" <<'FAKE'
#!/bin/sh
echo "$*" >>"$CALLS"
while [ $# -gt 0 ]; do
  [ "$1" = -o ] && out=$2
  url=$1
  shift
done
cp "$SERVED/${url##*/}" "$out" 2>/dev/null || echo "not the runtime" >"$out"
FAKE
  # Present, so the tests do not depend on squashfs-tools; it fails unless packable replaces it.
  printf '#!/bin/sh\nexit 1\n' >"$BATS_TEST_TMPDIR/bin/mksquashfs"
  chmod +x "$BATS_TEST_TMPDIR/bin/curl" "$BATS_TEST_TMPDIR/bin/mksquashfs"
  PATH="$BATS_TEST_TMPDIR/bin:$PATH"
}

# An ELF header for a 64-bit binary of the given e_machine (two bytes, little-endian, as \x escapes).
elf() {
  printf '\177ELF\002\001\001\000\000\000\000\000\000\000\000\000\002\000%b' "$2" >"$1"
  head -c 64 /dev/zero >>"$1"
}

# Sets up a run that can succeed: downloads that have the pinned checksums (the copied script's
# pins are moved to theirs), a mksquashfs that keeps the directory it is given in $PACKED, and as
# $BIN an x86-64 program whose --version is one line, as ferrofin-server's is: git. The runtime
# served is a script that answers as the packed program would.
packable() {
  [ "$(uname -m)" = x86_64 ] || skip "needs an x86-64 program to pack"
  BIN="$BATS_TEST_TMPDIR/ferrofin-server"
  cp -L "$(command -v git)" "$BIN"
  export VERSION_LINE
  VERSION_LINE=$("$BIN" --version)
  NAME="ferrofin-${VERSION_LINE##* }-x86_64.AppImage"
  SOURCES="ferrofin-${VERSION_LINE##* }-appimage-sources"
  mkdir "$SERVED"
  COMMIT=$(sed -n 's/^RUNTIME_COMMIT=//p' "$TREE/scripts/appimage.sh")
  # shellcheck disable=SC2016 # expands when the runtime runs
  serve_runtime 'echo "$VERSION_LINE"'
  RUNTIME_SOURCE="$SERVED/$COMMIT.tar.gz"
  echo "runtime source" >"$RUNTIME_SOURCE"
  pin RUNTIME_SOURCE_SHA256 "$RUNTIME_SOURCE"
  LIBFUSE="$SERVED/fuse-$(sed -n 's/^LIBFUSE_VERSION=//p' "$TREE/scripts/appimage.sh").tar.xz"
  echo "libfuse source" >"$LIBFUSE"
  pin LIBFUSE_SHA256 "$LIBFUSE"
  mkdir "$BATS_TEST_TMPDIR/ffmpeg"
  for program in ffmpeg ffprobe; do
    echo "$program" >"$BATS_TEST_TMPDIR/ffmpeg/$program"
    chmod 755 "$BATS_TEST_TMPDIR/ffmpeg/$program"
  done
  FFMPEG="$SERVED/jellyfin-ffmpeg_$(sed -n 's/^FFMPEG_VERSION=//p' "$TREE/scripts/appimage.sh")_portable_linux64-gpl.tar.xz"
  tar -cJf "$FFMPEG" -C "$BATS_TEST_TMPDIR/ffmpeg" ffmpeg ffprobe
  pin FFMPEG_SHA256 "$FFMPEG"
  cat >"$BATS_TEST_TMPDIR/bin/mksquashfs" <<'FAKE'
#!/bin/sh
cp -R "$1" "$PACKED" && echo squashfs >"$2"
FAKE
}

# Serves, and pins, a runtime that runs the given command and names the commit it was built from.
serve_runtime() {
  printf '#!/bin/sh\n%s\nexit\n# type2-runtime/commit/%s\n' "$1" "${2:-${COMMIT:0:7}}" \
    >"$SERVED/runtime-x86_64"
  pin RUNTIME_SHA256 "$SERVED/runtime-x86_64"
}

# Packs, moves the result to $APP, a path with a space, and puts a server in it that says how it was
# started: its process, the FERROFIN_* variables, PATH and each argument.
started_app() {
  packable
  "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  APP="$(readlink -f "$BATS_TEST_TMPDIR")/an app"
  mv "$PACKED" "$APP"
  cat >"$APP/usr/bin/ferrofin-server" <<'FAKE'
#!/bin/sh
echo "pid $$"
env | grep '^FERROFIN_'
echo "PATH=$PATH"
for arg; do echo "<$arg>"; done
FAKE
}

# Moves one of the copied script's pins to a file's checksum.
pin() {
  sed -i "s/^$1=.*/$1=$(sha256sum "$2" | cut -d' ' -f1)/" "$TREE/scripts/appimage.sh"
}

@test "the AppImage and the runtime's sources are written, each with its checksum" {
  packable
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 0 ]
  [ "$output" = "$DIST/$NAME" ]
  [ "$(find "$DIST" -type f | wc -l)" -eq 4 ]
  (cd "$DIST" && sha256sum -c "$NAME.sha256" "$SOURCES.tar.gz.sha256")
  # The runtime first, then what mksquashfs made.
  cat "$SERVED/runtime-x86_64" <(echo squashfs) | cmp - "$DIST/$NAME"
  [ -x "$DIST/$NAME" ]
  tar -xzf "$DIST/$SOURCES.tar.gz" -C "$BATS_TEST_TMPDIR"
  cd "$BATS_TEST_TMPDIR/$SOURCES"
  [ "$(cat "type2-runtime-$TAG.tar.gz")" = "runtime source" ]
  [ "$(cat fuse-*.tar.xz)" = "libfuse source" ]
  cmp RUNTIME-NOTICES.txt "$REPO/contrib/appimage/RUNTIME-NOTICES.txt"
}

@test "the AppImage holds the binary, the web client, ffmpeg, what a desktop needs and every notice" {
  packable
  umask 077
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 0 ]
  cmp "$BIN" "$PACKED/usr/bin/ferrofin-server"
  [ -x "$PACKED/usr/bin/ferrofin-server" ]
  [ -x "$PACKED/AppRun" ]
  diff -r "$WEB" "$PACKED/usr/share/ferrofin/web"
  diff -r "$BATS_TEST_TMPDIR/ffmpeg" "$PACKED/usr/lib/jellyfin-ffmpeg"
  # Root owns what is packed, whatever the umask it was packed under: everyone else has to reach it.
  for path in usr usr/lib/jellyfin-ffmpeg usr/lib/jellyfin-ffmpeg/ffmpeg usr/lib/jellyfin-ffmpeg/ffprobe; do
    [ "$(stat -c %a "$PACKED/$path")" = 755 ]
  done
  [ "$PACKED/.DirIcon" -ef "$PACKED/ferrofin.png" ]
  grep -qx "X-AppImage-Version=${VERSION_LINE##* }" "$PACKED/ferrofin.desktop"
  cmp "$REPO/LICENSE" "$PACKED/usr/share/doc/ferrofin/LICENSE"
  cmp "$REPO/contrib/debian/copyright" "$PACKED/usr/share/doc/ferrofin/copyright"
  cmp "$TREE/target/THIRD-PARTY-NOTICES.txt" "$PACKED/usr/share/doc/ferrofin/THIRD-PARTY-NOTICES.txt"
  cmp "$REPO/contrib/appimage/RUNTIME-NOTICES.txt" "$PACKED/usr/share/doc/ferrofin/RUNTIME-NOTICES.txt"
  cmp "$REPO/contrib/appimage/FFMPEG-NOTICES.txt" "$PACKED/usr/share/doc/ferrofin/FFMPEG-NOTICES.txt"
}

@test "the start script serves the web client beside it, puts its ffmpeg first on PATH, and sets nothing else" {
  started_app
  ln -s "$APP/AppRun" "$BATS_TEST_TMPDIR/ferrofin"
  for start in "$APP/AppRun" "$BATS_TEST_TMPDIR/ferrofin"; do
    run env -i PATH="$PATH" "$start"
    [ "$status" -eq 0 ]
    [ "${#lines[@]}" -eq 3 ]
    [ "${lines[1]}" = "FERROFIN_WEB_DIR=$APP/usr/share/ferrofin/web" ]
    [ "${lines[2]}" = "PATH=$APP/usr/lib/jellyfin-ffmpeg:$PATH" ]
  done
  # Empty is unset, as it is to the server.
  run env -i PATH="$PATH" FERROFIN_WEB_DIR= "$APP/AppRun"
  [ "${lines[1]}" = "FERROFIN_WEB_DIR=$APP/usr/share/ferrofin/web" ]
}

@test "the start script leaves the user's web client and arguments alone" {
  started_app
  run env -i PATH="$PATH" FERROFIN_WEB_DIR="/my web" "$APP/AppRun" --data-dir "/my data" "" "*"
  [ "$status" -eq 0 ]
  [ "${lines[1]}" = "FERROFIN_WEB_DIR=/my web" ]
  [ "${lines[3]}" = "<--data-dir>" ]
  [ "${lines[4]}" = "</my data>" ]
  [ "${lines[5]}" = "<>" ]
  [ "${lines[6]}" = "<*>" ]
  [ "${#lines[@]}" -eq 7 ]
}

@test "the server replaces the start script, so a signal to the process started reaches it" {
  started_app
  # shellcheck disable=SC2016 # expands in the inner shell
  run env -i PATH="$PATH" sh -c 'echo "pid $$"; exec "$0"' "$APP/AppRun"
  [ "${lines[0]}" = "${lines[1]}" ]
}

@test "a second run takes the checked downloads from the cache" {
  packable
  "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  rm "$CALLS"
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 0 ]
  [ ! -e "$CALLS" ]
}

@test "a cached runtime with another checksum is downloaded again, not packed" {
  packable
  mkdir -p "$XDG_CACHE_HOME/ferrofin-appimage"
  echo "not the runtime" >"$XDG_CACHE_HOME/ferrofin-appimage/runtime-x86_64-$TAG"
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 0 ]
  cat "$SERVED/runtime-x86_64" <(echo squashfs) | cmp - "$DIST/$NAME"
  cmp "$SERVED/runtime-x86_64" "$XDG_CACHE_HOME/ferrofin-appimage/runtime-x86_64-$TAG"
}

@test "a source or ffmpeg archive with another checksum is refused, and nothing is packed" {
  packable
  # In the order they are fetched: a good one is cached and would not be asked for again.
  echo "tampered" >"$RUNTIME_SOURCE"
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"/$COMMIT.tar.gz does not have the pinned SHA-256"* ]]
  echo "runtime source" >"$RUNTIME_SOURCE"
  echo "tampered" >"$LIBFUSE"
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"/${LIBFUSE##*/} does not have the pinned SHA-256"* ]]
  echo "libfuse source" >"$LIBFUSE"
  echo "tampered" >>"$FFMPEG"
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"/${FFMPEG##*/} does not have the pinned SHA-256"* ]]
  [ ! -e "$PACKED" ]
  [ ! -e "$DIST" ]
}

@test "a runtime built from another commit than the source shipped is refused" {
  packable
  # shellcheck disable=SC2016 # expands when the runtime runs
  serve_runtime 'echo "$VERSION_LINE"' 0000000
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"was not built from RUNTIME_COMMIT ($COMMIT)"* ]]
  [ ! -e "$DIST" ]
}

@test "a failing mksquashfs leaves nothing" {
  packable
  printf '#!/bin/sh\nexit 1\n' >"$BATS_TEST_TMPDIR/bin/mksquashfs"
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -ne 0 ]
  [ ! -e "$DIST" ]
}

@test "an AppImage that does not start, or answers another version, leaves nothing" {
  packable
  serve_runtime 'exit 127'
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"the AppImage does not start"* ]]
  [ ! -e "$DIST" ]
  serve_runtime 'echo ferrofin-server v0.0.0'
  run "$TREE/scripts/appimage.sh" "$BIN" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"answers 'ferrofin-server v0.0.0'"* ]]
  [ ! -e "$DIST" ]
}

@test "the notices name the pinned runtime, libfuse and ffmpeg" {
  grep -q "^  type2-runtime  *$TAG " "$TREE/contrib/appimage/RUNTIME-NOTICES.txt"
  grep -q "^  libfuse  *$(sed -n 's/^LIBFUSE_VERSION=//p' "$TREE/scripts/appimage.sh") " \
    "$TREE/contrib/appimage/RUNTIME-NOTICES.txt"
  grep -q "/archive/refs/tags/v$(sed -n 's/^FFMPEG_VERSION=//p' "$TREE/scripts/appimage.sh").tar.gz$" \
    "$TREE/contrib/appimage/FFMPEG-NOTICES.txt"
}

@test "a runtime download with another checksum is refused and nothing is packed" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\076\000'
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"does not have the pinned SHA-256"* ]]
  [[ "$(cat "$CALLS")" == *"/releases/download/$TAG/runtime-x86_64" ]]
  # Neither the bad download nor an AppImage stays: the next run downloads again.
  [ -z "$(ls -A "$XDG_CACHE_HOME/ferrofin-appimage")" ]
  [ ! -e "$DIST" ]
}

@test "a binary for another architecture is refused before any download" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\267\000' # aarch64
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"is not an x86_64 Linux binary"* ]]
  [ ! -e "$CALLS" ]
  [ ! -e "$DIST" ]
}

@test "a web client without its page, its license or its source address is refused before any download" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\076\000'
  for file in index.html LICENSE SOURCE.txt; do
    mv "$WEB/$file" "$BATS_TEST_TMPDIR/aside"
    run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$WEB" "$DIST"
    [ "$status" -eq 1 ]
    [[ "$output" == *"$WEB/$file is missing"* ]]
    mv "$BATS_TEST_TMPDIR/aside" "$WEB/$file"
  done
  [ ! -e "$CALLS" ]
  [ ! -e "$DIST" ]
}

@test "without the third-party notices nothing is downloaded" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\076\000'
  rm "$TREE/target/THIRD-PARTY-NOTICES.txt"
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$WEB" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"run scripts/third-party-notices.sh first"* ]]
  [ ! -e "$CALLS" ]
}

@test "a missing argument is refused" {
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *usage* ]]
}
