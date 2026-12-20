#!/bin/bash
# Build Seek.app into gui/build/. `./bundle.sh --install` also copies it to /Applications.
set -euo pipefail
cd "$(dirname "$0")"

swift build -c release
bin="$(swift build -c release --show-bin-path)/Seek"

app=build/Seek.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$bin" "$app/Contents/MacOS/Seek"
cp Info.plist "$app/Contents/Info.plist"
codesign --force --sign - "$app"

if [[ "${1:-}" == "--install" ]]; then
    pkill -x Seek 2>/dev/null || true
    rm -rf /Applications/Seek.app
    cp -R "$app" /Applications/
    open /Applications/Seek.app
    echo "installed /Applications/Seek.app"
else
    echo "built $app"
fi
