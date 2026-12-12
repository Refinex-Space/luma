# shellcheck shell=bash

channel=$(<crates/zed/RELEASE_CHANNEL)
case "$channel" in
    stable)  APP_ID=com.refinex.luma;         APP_NAME="Luma";         suffix="" ;;
    dev)     APP_ID=com.refinex.luma-Dev;     APP_NAME="Luma Dev";     suffix="-dev" ;;
    nightly) APP_ID=com.refinex.luma-Nightly; APP_NAME="Luma Nightly"; suffix="-nightly" ;;
    preview) APP_ID=com.refinex.luma-Preview; APP_NAME="Luma Preview"; suffix="-preview" ;;
    *) echo "Unknown release channel: $channel" >&2; exit 1 ;;
esac
export APP_ID APP_NAME

# Existing release workflows consume the original artifact names.
archive="luma-linux-$(uname -m).tar.gz"
if [[ "${GITHUB_ACTIONS:-}" == "true" ]]; then
    archive="zed-linux-$(uname -m).tar.gz"
fi
