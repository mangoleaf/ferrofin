#!/usr/bin/env bats
# Tests for scripts/appimage.sh. Each test runs the script in a throwaway tree with a fake `curl`,
# a fake `mksquashfs` and an empty cache, so nothing is downloaded or really packed: what is
# asserted is what the script refuses, that a refusal leaves nothing behind, and what it hands to
# mksquashfs and writes when it succeeds.

setup() {
  TREE="$BATS_TEST_TMPDIR/tree"
  REPO="$BATS_TEST_DIRNAME/../.."
  mkdir -p "$TREE/scripts" "$TREE/target" "$TREE/contrib/debian" "$TREE/contrib/appimage" \
    "$TREE/docs/assets" "$BATS_TEST_TMPDIR/bin"
  cp "$REPO/scripts/appimage.sh" "$TREE/scripts/"
  cp "$REPO/LICENSE" "$TREE/"
  cp "$REPO/contrib/debian/copyright" "$TREE/contrib/debian/"
  cp "$REPO/contrib/appimage/RUNTIME-NOTICES.txt" "$TREE/contrib/appimage/"
  cp "$REPO/docs/assets/ferrofin-logo.png" "$TREE/docs/assets/"
  echo "notices" >"$TREE/target/THIRD-PARTY-NOTICES.txt"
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

# Moves one of the copied script's pins to a file's checksum.
pin() {
  sed -i "s/^$1=.*/$1=$(sha256sum "$2" | cut -d' ' -f1)/" "$TREE/scripts/appimage.sh"
}

@test "the AppImage and the runtime's sources are written, each with its checksum" {
  packable
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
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

@test "the AppImage holds the binary, what a desktop needs and every notice" {
  packable
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 0 ]
  cmp "$BIN" "$PACKED/usr/bin/ferrofin-server"
  [ -x "$PACKED/usr/bin/ferrofin-server" ]
  [ "$PACKED/AppRun" -ef "$PACKED/usr/bin/ferrofin-server" ]
  [ "$PACKED/.DirIcon" -ef "$PACKED/ferrofin.png" ]
  grep -qx "X-AppImage-Version=${VERSION_LINE##* }" "$PACKED/ferrofin.desktop"
  cmp "$REPO/LICENSE" "$PACKED/usr/share/doc/ferrofin/LICENSE"
  cmp "$REPO/contrib/debian/copyright" "$PACKED/usr/share/doc/ferrofin/copyright"
  cmp "$TREE/target/THIRD-PARTY-NOTICES.txt" "$PACKED/usr/share/doc/ferrofin/THIRD-PARTY-NOTICES.txt"
  cmp "$REPO/contrib/appimage/RUNTIME-NOTICES.txt" "$PACKED/usr/share/doc/ferrofin/RUNTIME-NOTICES.txt"
}

@test "a second run takes the checked downloads from the cache" {
  packable
  "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  rm "$CALLS"
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 0 ]
  [ ! -e "$CALLS" ]
}

@test "a cached runtime with another checksum is downloaded again, not packed" {
  packable
  mkdir -p "$XDG_CACHE_HOME/ferrofin-appimage"
  echo "not the runtime" >"$XDG_CACHE_HOME/ferrofin-appimage/runtime-x86_64-$TAG"
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 0 ]
  cat "$SERVED/runtime-x86_64" <(echo squashfs) | cmp - "$DIST/$NAME"
  cmp "$SERVED/runtime-x86_64" "$XDG_CACHE_HOME/ferrofin-appimage/runtime-x86_64-$TAG"
}

@test "a source archive with another checksum is refused, and nothing is packed" {
  packable
  # In the order they are fetched: a good one is cached and would not be asked for again.
  echo "tampered" >"$RUNTIME_SOURCE"
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"/$COMMIT.tar.gz does not have the pinned SHA-256"* ]]
  echo "runtime source" >"$RUNTIME_SOURCE"
  echo "tampered" >"$LIBFUSE"
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"/${LIBFUSE##*/} does not have the pinned SHA-256"* ]]
  [ ! -e "$PACKED" ]
  [ ! -e "$DIST" ]
}

@test "a runtime built from another commit than the source shipped is refused" {
  packable
  # shellcheck disable=SC2016 # expands when the runtime runs
  serve_runtime 'echo "$VERSION_LINE"' 0000000
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"was not built from RUNTIME_COMMIT ($COMMIT)"* ]]
  [ ! -e "$DIST" ]
}

@test "a failing mksquashfs leaves nothing" {
  packable
  printf '#!/bin/sh\nexit 1\n' >"$BATS_TEST_TMPDIR/bin/mksquashfs"
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -ne 0 ]
  [ ! -e "$DIST" ]
}

@test "an AppImage that does not start, or answers another version, leaves nothing" {
  packable
  serve_runtime 'exit 127'
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"the AppImage does not start"* ]]
  [ ! -e "$DIST" ]
  serve_runtime 'echo ferrofin-server v0.0.0'
  run "$TREE/scripts/appimage.sh" "$BIN" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"answers 'ferrofin-server v0.0.0'"* ]]
  [ ! -e "$DIST" ]
}

@test "the runtime's notices name the pinned runtime and libfuse" {
  grep -q "^  type2-runtime  *$TAG " "$TREE/contrib/appimage/RUNTIME-NOTICES.txt"
  grep -q "^  libfuse  *$(sed -n 's/^LIBFUSE_VERSION=//p' "$TREE/scripts/appimage.sh") " \
    "$TREE/contrib/appimage/RUNTIME-NOTICES.txt"
}

@test "a runtime download with another checksum is refused and nothing is packed" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\076\000'
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"does not have the pinned SHA-256"* ]]
  [[ "$(cat "$CALLS")" == *"/releases/download/$TAG/runtime-x86_64" ]]
  # Neither the bad download nor an AppImage stays: the next run downloads again.
  [ -z "$(ls -A "$XDG_CACHE_HOME/ferrofin-appimage")" ]
  [ ! -e "$DIST" ]
}

@test "a binary for another architecture is refused before any download" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\267\000' # aarch64
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"is not an x86_64 Linux binary"* ]]
  [ ! -e "$CALLS" ]
  [ ! -e "$DIST" ]
}

@test "without the third-party notices nothing is downloaded" {
  elf "$BATS_TEST_TMPDIR/ferrofin-server" '\076\000'
  rm "$TREE/target/THIRD-PARTY-NOTICES.txt"
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server" "$DIST"
  [ "$status" -eq 1 ]
  [[ "$output" == *"run scripts/third-party-notices.sh first"* ]]
  [ ! -e "$CALLS" ]
}

@test "a missing argument is refused" {
  run "$TREE/scripts/appimage.sh" "$BATS_TEST_TMPDIR/ferrofin-server"
  [ "$status" -eq 1 ]
  [[ "$output" == *usage* ]]
}
