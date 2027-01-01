#!/usr/bin/env bash
# Packs the static desktop app and the static kage into one portable
# executable, and checks that onelf runs the app straight from memory.
# Without libraries to load, it needs no FUSE mount and no file on disk.
#
# usage: pack-onelf.sh DESKTOP KAGE VERSION OUTPUT
set -euo pipefail

desktop="$1"
kage="$2"
version="$3"
output="$4"
crate="$(cd "$(dirname "$0")/../../crates/kage-desktop" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

app="$work/AppDir"
mkdir -p "$app/bin" "$app/.onelf/icons" "$app/.onelf/desktop" "$app/share/icons"
install -m 755 "$desktop" "$app/bin/kage-desktop"
install -m 755 "$kage" "$app/bin/kage"
# The app icon serves as the default and under the entrypoint name, and the
# hicolor ladder serves theme lookups.
icon="$crate/assets/icons/hicolor/512x512/apps/kage.png"
cp "$icon" "$app/.onelf/icons/default.png"
cp "$icon" "$app/.onelf/icons/kage-desktop.png"
cp -R "$crate/assets/icons/hicolor" "$app/share/icons/hicolor"
printf '%s\n' '[Desktop Entry]' 'Type=Application' 'Name=kage' \
  'Comment=Desktop client for the kage coding agent' \
  'Exec=kage-desktop' 'Icon=default' 'Terminal=false' \
  'Categories=Development;' > "$app/.onelf/desktop/default.desktop"
sed "s/^version[[:space:]]*=.*/version = \"$version\"/" "$crate/onelf.toml" > "$app/onelf.toml"
grep -qx "version = \"$version\"" "$app/onelf.toml"

onelf build "$app"
onelf verify "$app/kage-desktop.onelf"
info="$(onelf info "$app/kage-desktop.onelf")"
grep -q '^ *kage-desktop (default) \[memfd\]' <<< "$info" || {
  echo "the package does not run the app from memory:" >&2
  echo "$info" >&2
  exit 1
}
ln -s kage-desktop.onelf "$app/kage"
"$app/kage" --version
mv "$app/kage-desktop.onelf" "$output"
