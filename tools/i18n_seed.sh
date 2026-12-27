#!/bin/sh
# Copies lang/en-US.toml over the language files named on the command line
# (tags such as hi-IN ar-SA). The 16 languages added after the first ten start
# as exact copies of English, so every key exists; the translators overwrite
# them. Run this again after en-US gained keys and a language is still an
# untouched copy, so the key parity test passes.
set -eu
cd "$(dirname "$0")/.."
for tag in "$@"; do
    case "$tag" in
        en-US | */* | *..*) echo "refusing $tag" >&2; exit 1 ;;
    esac
    [ -f "lang/$tag.toml" ] || { echo "no lang/$tag.toml" >&2; exit 1; }
    cp lang/en-US.toml "lang/$tag.toml"
done
