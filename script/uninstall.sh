#!/usr/bin/env sh
set -eu

# Remove only the selected Luma package. Workspaces, user data and remote servers are shared.
channel="${LUMA_CHANNEL:-${ZED_CHANNEL:-stable}}"
case "$channel" in
    stable)  name="Luma";         appid=com.refinex.luma;         suffix="" ;;
    dev)     name="Luma Dev";     appid=com.refinex.luma-Dev;     suffix="-dev" ;;
    nightly) name="Luma Nightly"; appid=com.refinex.luma-Nightly; suffix="-nightly" ;;
    preview) name="Luma Preview"; appid=com.refinex.luma-Preview; suffix="-preview" ;;
    *) echo "Unknown release channel: $channel" >&2; exit 1 ;;
esac

case "$(uname -s)" in
    Linux)
        app="$HOME/.local/luma$suffix.app"
        cli="$app/bin/luma"
        desktop="share/applications/$appid.desktop"
        if [ ! -f "$app/$desktop" ] || [ -L "$app" ]; then
            echo "No local $name installation found at $app" >&2
            exit 1
        fi
        rm -f "$HOME/.local/$desktop"
        ;;
    Darwin)
        app="/Applications/$name.app"
        cli="$app/Contents/MacOS/cli"
        if [ -L "$app" ] || [ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Contents/Info.plist")" != "$appid" ]; then
            echo "No $name installation found at $app" >&2
            exit 1
        fi
        ;;
    *) echo "Unsupported platform" >&2; exit 1 ;;
esac

rm -rf "$app"
link="$HOME/.local/bin/luma$suffix"
if [ -L "$link" ] && [ "$(readlink "$link")" = "$cli" ]; then
    rm "$link"
fi
echo "Uninstalled $name. User data was preserved."
