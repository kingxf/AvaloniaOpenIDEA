#!/usr/bin/env bash
# Regenerates plugin/src/avalonia_metadata.json from Avalonia assemblies.
# Usage: scripts/generate-avalonia-metadata.sh <dir-containing-Avalonia-dlls>
# Example: build an Avalonia 12 project once, then pass its bin/<Config>/<tfm> directory.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ $# -lt 1 ]]; then
  echo "Usage: scripts/generate-avalonia-metadata.sh <dir-containing-Avalonia-dlls>" >&2
  exit 1
fi
dotnet run --project "$ROOT/tools/AvaloniaMetadataGenerator" -- \
  --assemblies "$(cd "$1" && pwd)" --out "$ROOT/plugin/src/avalonia_metadata.json"
