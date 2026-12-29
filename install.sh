#!/bin/sh
# Installs the latest Lug and opens it:
#
#   curl -fsSL https://raw.githubusercontent.com/bhaskar0210s/lug/main/install.sh | sh
#
# The download is checked against the checksum published with the release, which catches a download that was cut
# short or damaged on the way. Files that curl downloads carry no quarantine flag, so macOS opens Lug without the
# warning it shows for apps from a browser that aren't notarized by Apple.
set -eu

repo="bhaskar0210s/lug"

if [ "$(uname -m)" != "arm64" ] || [ "$(sw_vers -productVersion | cut -d. -f1)" -lt 27 ]; then
    echo "Lug needs a Mac with Apple silicon and macOS 27 or later." >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"

echo "Downloading Lug…"
curl -fsSL -o Lug.zip "https://github.com/$repo/releases/latest/download/Lug.zip"
curl -fsSL -o Lug.zip.sha256 "https://github.com/$repo/releases/latest/download/Lug.zip.sha256"

if ! shasum -a 256 -c Lug.zip.sha256 >/dev/null 2>&1; then
    echo "The download doesn't match its checksum, so it wasn't installed. Try again." >&2
    exit 1
fi

ditto -x -k Lug.zip unpacked
codesign --verify --deep --strict unpacked/Lug.app

# /Applications when it can be written to, otherwise the Applications folder in your home folder.
target=/Applications
if [ ! -w "$target" ]; then
    target="$HOME/Applications"
    mkdir -p "$target"
fi
pkill -x lug 2>/dev/null && sleep 1 || true
rm -rf "$target/Lug.app"
ditto unpacked/Lug.app "$target/Lug.app"
open "$target/Lug.app"
echo "Lug is installed in $target. Plug in an iPhone and unlock it."
