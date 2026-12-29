#!/usr/bin/env bash
# Make a crate kept under vendor/ afresh: the release named, as crates.io
# serves it, with that crate's patch applied.
#
#   scripts/vendor-crate.sh <crate> <version>           such as reqwest 0.13.5
#   scripts/vendor-crate.sh --record <crate> <version>  write the patch from
#       what vendor/<crate> now holds, against that release, after a change
#       made there by hand
#
# The download is checked against the SHA-256 crates.io's index gives the
# release. Where the patch no longer applies, nothing is changed: apply it by
# hand to the new release's sources in vendor/<crate>, then record it.

set -euo pipefail

record=0
if [[ "${1:-}" == --record ]]; then
  record=1
  shift
fi
crate="${1:?name the crate, such as reqwest}"
version="${2:?name the release of $crate, such as 0.13.5}"

# What builds the crate, and its licences; not what only publishes or tests it.
case "$crate" in
reqwest)
  patch_name=reqwest-secure-connect.patch
  parts=(Cargo.toml LICENSE-APACHE LICENSE-MIT README.md src)
  ;;
ripgrep)
  patch_name=ripgrep-as-a-library.patch
  parts=(Cargo.toml COPYING LICENSE-MIT README.md UNLICENSE crates rustfmt.toml)
  ;;
*)
  echo "vendor/ keeps no $crate" >&2
  exit 1
  ;;
esac

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
patch="$repo/vendor/$patch_name"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT

curl -fsSL -o "$work/release.crate" \
  "https://static.crates.io/crates/$crate/$crate-$version.crate"
expected="$(curl -fsSL "https://index.crates.io/${crate:0:2}/${crate:2:2}/$crate" |
  python3 -c '
import json, sys
for line in sys.stdin:
    release = json.loads(line)
    if release["vers"] == sys.argv[1]:
        print(release["cksum"])
' "$version")"
echo "$expected  $work/release.crate" | sha256sum --check --quiet

mkdir -p "$work/tree/a/vendor/$crate" "$work/unpacked"
tar -xzf "$work/release.crate" -C "$work/unpacked"
for part in "${parts[@]}"; do
  cp -R "$work/unpacked/$crate-$version/$part" "$work/tree/a/vendor/$crate/"
done

if [[ "$record" == 1 ]]; then
  mkdir -p "$work/tree/b/vendor"
  cp -R "$repo/vendor/$crate" "$work/tree/b/vendor/$crate"
  # Status 1 says the two differ, which is what is asked for.
  (cd "$work/tree" && LC_ALL=C diff -ruN "a/vendor/$crate" "b/vendor/$crate") |
    sed -E 's/^(---|\+\+\+) ([^\t]*)\t.*/\1 \2/; /^diff -ruN /d' >"$work/patch" ||
    [[ "${PIPESTATUS[0]}" == 1 ]]
  mv "$work/patch" "$patch"
  echo "recorded vendor/$crate against $crate $version"
  exit
fi

patch --quiet --fuzz=0 --no-backup-if-mismatch -d "$work/tree/a" -p1 <"$patch"
rm -rf -- "$repo/vendor/$crate"
mv "$work/tree/a/vendor/$crate" "$repo/vendor/$crate"
echo "vendor/$crate is $crate $version with the patch applied"
