#!/usr/bin/env bash
# Make vendor/reqwest afresh: the release of reqwest named, as crates.io
# serves it, with vendor/reqwest-secure-connect.patch applied.
#
#   scripts/vendor-reqwest.sh <version>           such as 0.13.5
#   scripts/vendor-reqwest.sh --record <version>  write the patch from what
#       vendor/reqwest now holds, against that release, after a change made
#       there by hand
#
# The download is checked against the SHA-256 crates.io's index gives the
# release. Where the patch no longer applies, nothing is changed: apply it by
# hand to the new release's sources in vendor/reqwest, then record it.

set -euo pipefail

record=0
if [[ "${1:-}" == --record ]]; then
  record=1
  shift
fi
version="${1:?name the release of reqwest, such as 0.13.5}"

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
patch="$repo/vendor/reqwest-secure-connect.patch"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT

curl -fsSL -o "$work/reqwest.crate" \
  "https://static.crates.io/crates/reqwest/reqwest-$version.crate"
expected="$(curl -fsSL https://index.crates.io/re/qw/reqwest |
  python3 -c '
import json, sys
for line in sys.stdin:
    release = json.loads(line)
    if release["vers"] == sys.argv[1]:
        print(release["cksum"])
' "$version")"
echo "$expected  $work/reqwest.crate" | sha256sum --check --quiet

mkdir -p "$work/tree/a/vendor" "$work/unpacked"
tar -xzf "$work/reqwest.crate" -C "$work/unpacked"
# What builds the crate, and its licences; not what only publishes it.
mkdir "$work/tree/a/vendor/reqwest"
for part in Cargo.toml LICENSE-APACHE LICENSE-MIT README.md src; do
  cp -R "$work/unpacked/reqwest-$version/$part" "$work/tree/a/vendor/reqwest/"
done

if [[ "$record" == 1 ]]; then
  mkdir -p "$work/tree/b/vendor"
  cp -R "$repo/vendor/reqwest" "$work/tree/b/vendor/reqwest"
  # Status 1 says the two differ, which is what is asked for.
  (cd "$work/tree" && LC_ALL=C diff -ruN a/vendor/reqwest b/vendor/reqwest) |
    sed -E 's/^(---|\+\+\+) ([^\t]*)\t.*/\1 \2/; /^diff -ruN /d' >"$work/patch" ||
    [[ "${PIPESTATUS[0]}" == 1 ]]
  mv "$work/patch" "$patch"
  echo "recorded vendor/reqwest against reqwest $version"
  exit
fi

patch --quiet --fuzz=0 --no-backup-if-mismatch -d "$work/tree/a" -p1 <"$patch"
rm -rf -- "$repo/vendor/reqwest"
mv "$work/tree/a/vendor/reqwest" "$repo/vendor/reqwest"
echo "vendor/reqwest is reqwest $version with the patch applied"
