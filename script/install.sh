#!/usr/bin/env sh
set -eu

# Install a local build only. Release downloads are not configured for Luma yet.
bundle="${LUMA_BUNDLE_PATH:-${ZED_BUNDLE_PATH:-}}"
if [ ! -f "$bundle" ]; then
    echo "Set LUMA_BUNDLE_PATH to a local Luma archive or DMG. On Linux, run script/install-linux to build and install from source." >&2
    exit 1
fi

channel="${LUMA_CHANNEL:-${ZED_CHANNEL:-stable}}"
case "$channel" in
    stable)  name="Luma";         appid=com.refinex.luma;         suffix="" ;;
    dev)     name="Luma Dev";     appid=com.refinex.luma-Dev;     suffix="-dev" ;;
    nightly) name="Luma Nightly"; appid=com.refinex.luma-Nightly; suffix="-nightly" ;;
    preview) name="Luma Preview"; appid=com.refinex.luma-Preview; suffix="-preview" ;;
    *) echo "Unknown release channel: $channel" >&2; exit 1 ;;
esac

mkdir -p "$HOME/.local/bin"
link="$HOME/.local/bin/luma$suffix"
if [ -e "$link" ] && [ ! -L "$link" ]; then
    echo "Cannot replace existing file $link" >&2
    exit 1
fi

temp="$(mktemp -d "$HOME/.local/.luma-install-XXXXXX")"
trap 'rm -rf "$temp"' EXIT
case "$(uname -s)" in
    Linux)
        app="luma$suffix.app"
        target="$HOME/.local/$app"
        desktop="share/applications/$appid.desktop"
        tar -xzf "$bundle" -C "$temp" "$app"
        if [ ! -x "$temp/$app/bin/luma" ] || [ ! -x "$temp/$app/libexec/luma-editor" ] || [ ! -f "$temp/$app/$desktop" ]; then
            echo "Expected a $name bundle for Linux" >&2
            exit 1
        fi

        if [ -e "$target" ]; then
            if [ ! -f "$target/$desktop" ] || [ -L "$target" ]; then
                echo "Cannot replace unrecognized installation at $target" >&2
                exit 1
            fi
            mv "$target" "$temp/previous"
        fi
        if ! mv "$temp/$app" "$target"; then
            if [ -d "$temp/previous" ]; then
                mv "$temp/previous" "$target"
            fi
            exit 1
        fi

        cli="$target/bin/luma"
        mkdir -p "$HOME/.local/share/applications"
        awk -v cli="$cli" -v icon="$target/share/icons/hicolor/512x512/apps/luma.png" '
            /^Icon=luma$/ { print "Icon=" icon; next }
            /^TryExec=luma$/ { print "TryExec=" cli; next }
            /^Exec=luma / { print "Exec=\"" cli "\"" substr($0, 10); next }
            { print }
        ' "$target/$desktop" > "$temp/$appid.desktop"
        mv "$temp/$appid.desktop" "$HOME/.local/$desktop"

        if command -v ldd >/dev/null 2>&1; then
            missing="$(ldd "$target/libexec/luma-editor" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found$/\1/p')"
            if [ -n "$missing" ]; then
                echo "Warning: your system is missing libraries that Luma needs:"
                echo "$missing" | sed 's/^/    /'
            fi
        fi
        ;;
    Darwin)
        hdiutil attach -quiet -readonly "$bundle" -mountpoint "$temp/mount"
        trap 'hdiutil detach -quiet "$temp/mount" && rm -rf "$temp"' EXIT
        app="$name.app"
        target="/Applications/$app"
        for path in "$temp/mount/$app" "$target"; do
            if [ "$path" = "$target" ] && [ ! -e "$path" ]; then
                continue
            fi
            if [ -L "$path" ] || [ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$path/Contents/Info.plist")" != "$appid" ]; then
                echo "Expected $appid at $path" >&2
                exit 1
            fi
        done
        ditto "$temp/mount/$app" "$target"
        cli="$target/Contents/MacOS/cli"
        ;;
    *) echo "Unsupported platform" >&2; exit 1 ;;
esac

ln -sfn "$cli" "$link"
echo "Installed $name. Run $link or add ~/.local/bin to your PATH."
