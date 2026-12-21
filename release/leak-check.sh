#!/bin/sh
set -eu
if [ $# -eq 0 ]; then
  echo "usage: release/leak-check.sh <file>..." >&2
  exit 2
fi
here=$(cd "$(dirname "$0")/.." && pwd)
s=/
words=$(mktemp)
found=$(mktemp)
trap 'rm -f "$words" "$found"' EXIT
printf '%s\n' "$HOME" "${HOME##*/}" "${s}Users${s}" "${s}home${s}" > "$words"
if [ -f "$here/.leak-words" ]; then
  sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' -e '/^$/d' "$here/.leak-words" >> "$words"
fi
leaks=0
for file in "$@"; do
  strings -a "$file" > "$found.all"
  if grep -F -f "$words" "$found.all" > "$found"; then
    leaks=1
    echo "leak-check: $(basename "$file") holds $(wc -l < "$found" | tr -d ' ') private strings, first 20:" >&2
    head -20 "$found" >&2
  fi
  rm -f "$found.all"
done
if [ "$leaks" -eq 0 ]; then
  echo "leak-check: $# file(s) hold no home path and no private word"
fi
exit "$leaks"
