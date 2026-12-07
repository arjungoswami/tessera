#!/usr/bin/env bash
# Fails if public text uses em or en dashes. The docs are written in plain
# sentences; use a comma, a colon, parentheses or a new sentence instead.
set -euo pipefail
cd "$(dirname "$0")/.."
files=$(git ls-files -co --exclude-standard -- '*.md' 'crates/api/src/dashboard.html')
if grep -n -E '—|–' $files; then
  echo "Found an em or en dash in the lines above." >&2
  exit 1
fi
echo "text ok"
