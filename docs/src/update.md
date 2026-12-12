---
title: Update Luma
description: Find your installed version of Luma and check the project releases.
---

# Update Luma

Open [Luma Releases](https://github.com/Refinex-Space/luma/releases) to check published versions and release notes.

## How to check your current version

Open the command palette with {#kb command_palette::Toggle} and run {#action zed::About}. Compare the version and commit with the release you want to use.

## Auto-updates

Official stable builds check GitHub at startup and once an hour. Luma downloads a newer stable release for your platform, checks its size and SHA-256, and installs it. Restart when prompted.

To check on demand, turn off **Auto Update** in Settings and run {#action auto_update::Check} from the command palette. A manual check also downloads and installs an available update. Development builds and builds with self-updates disabled open the releases page.

If the download fails, check [Network Proxy](./reference/all-settings.md#network-proxy) and retry. If Luma cannot replace the app, check that the installation directory is writable or download the package manually.

If you built Luma from source, [rebuild the editor](./installation.md#build-from-source) from the revision you want to use.
