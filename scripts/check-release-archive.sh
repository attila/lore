#!/usr/bin/env bash
# check-release-archive — refuse a release archive that cannot ship
#
# Invoked by the build job in .github/workflows/release.yml on the finished
# archive. Fails when the archive holds an entry for its own top folder (`.` or
# `./`), or when `lore` in it is missing, empty or not executable. Given a
# version, also runs the unpacked binary and requires `--version` to report it,
# so pass one only where the host can execute that binary.
#
# Usage: check-release-archive.sh ARCHIVE [VERSION]

set -euo pipefail

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ] || [ -z "$1" ]; then
    echo "Usage: check-release-archive.sh ARCHIVE [VERSION]" >&2
    exit 2
fi

ARCHIVE="$1"
VERSION="${2:-}"

fail() {
    echo "Error: ${ARCHIVE}: $1" >&2
    exit 1
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

listing="$(tar -tzf "$ARCHIVE")" || fail "cannot unpack the archive."
if grep -qxE '\./?' <<<"$listing"; then
    fail "the archive has an entry for its own top folder."
fi

tar -xzf "$ARCHIVE" -C "$work" || fail "cannot unpack the archive."

binary="$work/lore"
[ -f "$binary" ] || fail "lore is missing."
[ -s "$binary" ] || fail "lore is empty."
[ -x "$binary" ] || fail "lore is not executable."

if [ -n "$VERSION" ]; then
    reported="$("$binary" --version)" || fail "lore --version failed."
    if [ "$reported" != "lore ${VERSION}" ]; then
        fail "expected 'lore ${VERSION}', got '${reported}'."
    fi
fi
