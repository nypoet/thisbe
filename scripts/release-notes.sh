#!/usr/bin/env bash
# Checks that a version is ready to release, and prints its part of the changelog.
# Usage: scripts/release-notes.sh v0.1.0
set -euo pipefail
cd "$(dirname "$0")/.."

version="${1#v}"
package=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
if [ "$version" != "$package" ]; then
  echo "The tag is for $version, but Cargo.toml says $package." >&2
  exit 1
fi
notes=$(awk -v start="## [$version]" '
  index($0, start) == 1 { found = 1; next }
  found && (/^## \[/ || /^\[.*\]: /) { exit }
  found { print }
' CHANGELOG.md)
if [ -z "${notes//[[:space:]]/}" ]; then
  echo "CHANGELOG.md has no section for $version." >&2
  exit 1
fi
printf '%s\n' "$notes"
