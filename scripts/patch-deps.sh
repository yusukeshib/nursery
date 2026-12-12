#!/bin/sh
# Stages patched dependency sources under patches/<crate>/ (gitignored).
# The committed patches/<crate>.patch files are the source of truth; Cargo.toml
# points `[patch."<git url>"]` at the staged trees. Run before cargo (CI does).
#
# gpui-component-macros: GPUI Kit's macros crate inherits `gpui` from its
# workspace with `default-features = false` (a dev-dependency), which cargo
# rejects, so cargo cannot load the crate from the git source. The patch makes
# its manifest standalone. The revision is read from crates/babysit-app/Cargo.toml.
set -eu
cd "$(dirname "$0")/.."

rev=$(sed -n 's/^gpui-kit = .*rev = "\([0-9a-f]*\)".*/\1/p' crates/babysit-app/Cargo.toml)
[ -n "$rev" ] || { echo "patch-deps: no gpui-kit rev in crates/babysit-app/Cargo.toml" >&2; exit 1; }

stage() { # crate, upstream tarball URL, path inside the tarball
  crate=$1 url=$2 sub=$3
  patch_file="patches/$crate.patch"
  sha=$( (shasum "$patch_file" 2>/dev/null || sha1sum "$patch_file") | cut -c1-12)
  key="$rev-$sha"
  dest="patches/$crate"
  if [ "$(cat "$dest/.patch-key" 2>/dev/null)" = "$key" ]; then
    echo "$dest is current ($key)"
    return
  fi
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  curl -fsSL "$url" | tar -xz -C "$tmp"
  src=$(echo "$tmp"/*/"$sub")
  (cd "$src" && patch -p1 --quiet < "$OLDPWD/$patch_file")
  rm -rf "$dest"
  mkdir -p "$dest"
  cp -R "$src/." "$dest/"
  echo "$key" > "$dest/.patch-key"
  rm -rf "$tmp"
  trap - EXIT
  echo "staged $dest ($key)"
}

stage gpui-component-macros \
  "https://codeload.github.com/longbridge/gpui-kit/tar.gz/$rev" \
  crates/component-macros
