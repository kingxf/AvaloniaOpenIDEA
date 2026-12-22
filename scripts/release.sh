#!/usr/bin/env bash
# Build and pack a new release with an automatically incremented patch version.
#
# Usage:
#   scripts/release.sh [openidea-plugin pack options...]
#
# Examples:
#   scripts/release.sh
#   scripts/release.sh --key ../kingxf.key --publisher kingxf
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PLUGIN_DIR="$ROOT/plugin"
MANIFEST="$PLUGIN_DIR/plugin.toml"
CARGO_TOML="$PLUGIN_DIR/Cargo.toml"
CARGO_LOCK="$PLUGIN_DIR/Cargo.lock"

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  sed -n '2,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
  exit 0
fi

if ! command -v openidea-plugin >/dev/null 2>&1; then
  echo "error: openidea-plugin was not found in PATH" >&2
  exit 1
fi

current="$(sed -n 's/^version = "\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)"$/\1/p' "$MANIFEST" | head -n 1)"
if [[ -z "$current" ]]; then
  echo "error: cannot read a semver version from $MANIFEST" >&2
  exit 1
fi

IFS=. read -r major minor patch <<<"$current"
next="$major.$minor.$((patch + 1))"

backup="$(mktemp -d)"
for file in "$MANIFEST" "$CARGO_TOML" "$CARGO_LOCK" "$ROOT/README.md" "$ROOT/README.zh-CN.md"; do
  if [[ -f "$file" ]]; then
    cp "$file" "$backup/$(basename "$file")"
  fi
done

succeeded=0
restore() {
  if [[ "$succeeded" -ne 1 ]]; then
    echo "release failed; restoring version files" >&2
    for file in "$MANIFEST" "$CARGO_TOML" "$CARGO_LOCK" "$ROOT/README.md" "$ROOT/README.zh-CN.md"; do
      if [[ -f "$backup/$(basename "$file")" ]]; then
        cp "$backup/$(basename "$file")" "$file"
      fi
    done
  fi
  rm -rf "$backup"
}
trap restore EXIT

echo "Bumping $current -> $next"

# plugin.toml: first top-level version line.
sed -i "0,/^version = \"$current\"\$/s//version = \"$next\"/" "$MANIFEST"
# Cargo.toml: first version line.
sed -i "0,/^version = \"$current\"\$/s//version = \"$next\"/" "$CARGO_TOML"
# Cargo.lock: only the plugin's own package entry.
awk -v old="$current" -v new="$next" '
  $0 == "name = \"openidea-plugin-avalonia\"" { own = 1 }
  own && $0 == "version = \"" old "\"" {
    print "version = \"" new "\""
    own = 0
    next
  }
  { print }
' "$CARGO_LOCK" > "$CARGO_LOCK.tmp"
mv "$CARGO_LOCK.tmp" "$CARGO_LOCK"
# README examples reference the package file name.
for file in "$ROOT/README.md" "$ROOT/README.zh-CN.md"; do
  if [[ -f "$file" ]]; then
    sed -i "s/kingxf\.avalonia-$current\.oiplugin/kingxf.avalonia-$next.oiplugin/g" "$file"
  fi
done

echo "Running plugin tests"
(cd "$PLUGIN_DIR" && cargo test)

echo "Building plugin $next"
(cd "$PLUGIN_DIR" && openidea-plugin build)

mkdir -p "$ROOT/dist"
package="$ROOT/dist/kingxf.avalonia-$next.oiplugin"
echo "Packing $package"
(cd "$PLUGIN_DIR" && openidea-plugin pack . "$@" --out "$package")

succeeded=1
echo "Released kingxf.avalonia $next"
echo "Package: $package"
