---
title: Uninstall Luma
description: Remove the Luma desktop application while keeping your settings and projects.
---

# Uninstall Luma

Quit Luma and check which copy you want to remove. Keep your project folders and user settings if you plan to reinstall.

## macOS

Move the Luma app from Applications to the Trash. If you [installed the CLI](./macos.md#installing-the-cli), check the target of its symlink in `/usr/local/bin` before removing the link.

## Linux

The local install script places a stable build in `~/.local/luma.app`, links `~/.local/bin/luma`, and writes `~/.local/share/applications/com.refinex.luma.desktop`. Check the channel suffix before removing these items. For a manually extracted bundle, remove the Luma application folder and any launcher or symlink you created for it. If a package manager installed Luma, use the same package manager to uninstall it.

## Windows

Open **Settings > Apps > Installed apps**, find the Luma channel you installed, and select **Uninstall**. On Windows 10, use **Apps & features**.

## Source builds

Running Luma with Cargo does not install a system application. The executable stays in the Cargo build folder.

## Settings and user data

Luma keeps settings in `~/.config/luma/` on macOS, `$XDG_CONFIG_HOME/luma/` on Linux (usually `~/.config/luma/`), and `%APPDATA%\Luma\` on Windows. With `--user-data-dir`, settings live under `config/` in the specified folder.

Deleting user data can remove settings and local history across channels. Back up anything you need first. The `.zed/` folder inside a project belongs to that project.
