#!/usr/bin/env bash
# Fetch the pinned herdr-core archive for one Rust target into the cache
# build.rs reads first (vendor/herdr-core/<version>/), verifying its sha256.
#
# CI runs this on the host before `cross build`, so the build script inside
# the container finds the archive without network access. It is also the
# offline path for a developer: run it once while online.
#
#   scripts/fetch-herdr-core.sh x86_64-unknown-linux-musl
set -euo pipefail

target="${1:?usage: fetch-herdr-core.sh <rust-target-triple>}"
root="$(cd "$(dirname "$0")/.." && pwd)"
pin="$root/herdr-core.pin"

case "$target" in
  x86_64-*-linux-*) key=linux-x86_64 ;;
  aarch64-*-linux-*) key=linux-aarch64 ;;
  x86_64-apple-darwin) key=macos-x86_64 ;;
  aarch64-apple-darwin) key=macos-aarch64 ;;
  *) echo "no herdr-core build for $target; nothing to fetch"; exit 0 ;;
esac

version="$(awk '$1 == "version" { print $2 }' "$pin")"
sha256="$(awk -v k="$key" '$1 == k { print $2 }' "$pin")"
[ -n "$version" ] && [ -n "$sha256" ] || { echo "herdr-core.pin has no entry for $key" >&2; exit 1; }

dir="$root/vendor/herdr-core/$version"
file="$dir/herdr-core-$key.tar.gz"
url="https://releases.herdr.dev/core/$version/herdr-core-$key.tar.gz"

digest() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

mkdir -p "$dir"
if [ -f "$file" ] && [ "$(digest "$file")" = "$sha256" ]; then
  echo "herdr-core $version ($key) already cached at $file"
  exit 0
fi
curl --fail --silent --show-error --location --proto '=https' --output "$file.partial" "$url"
actual="$(digest "$file.partial")"
if [ "$actual" != "$sha256" ]; then
  rm -f "$file.partial"
  echo "sha256 mismatch for $url: got $actual, pinned $sha256" >&2
  exit 1
fi
mv "$file.partial" "$file"
echo "herdr-core $version ($key) cached at $file"
