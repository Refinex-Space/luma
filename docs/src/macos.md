---
title: Luma on macOS
description: Build Luma on macOS, set up the command line, and troubleshoot startup.
---

# Luma on macOS

## Installing Luma

Follow the [installation guide](./installation.md) and [macOS build instructions](./development/macos.md). If you have a Luma disk image, open it and drag the app to Applications.

## System Requirements

- macOS 12.0 (Monterey) or later
- Apple Silicon (M1/M2/M3/M4) or Intel processor

Luma uses Metal for GPU-accelerated rendering, which is available on all supported macOS versions.

## Installing the CLI

Luma includes a command-line tool for opening files and projects from Terminal. To install it:

1. Open Luma
2. Open the command palette with {#kb command_palette::Toggle}
3. Run {#action cli::InstallCliBinary}

The stable channel creates `/usr/local/bin/luma`. Other channels use `luma-dev`, `luma-preview`, or `luma-nightly`. Use the matching command to open files or folders.

```sh
luma .                    # Open current folder
luma file.txt             # Open a file
luma project/ file.txt    # Open a folder and a file
```

See the [CLI Reference](./reference/cli.md) for all available options.

## Uninstall

See [Uninstall Luma on macOS](./uninstall.md#macos).

## Troubleshooting

### Luma won't open or shows a damaged app warning

Check the source of the app and rebuild from the [Luma repository](https://github.com/Refinex-Space/luma) if needed. Keep macOS security checks enabled.

### CLI command not found

If the `luma` command isn't available after installation:

1. Check that `/usr/local/bin` is in your PATH
2. Try reinstalling the CLI via {#action cli::InstallCliBinary} in the command palette
3. Open a new terminal window to reload your PATH

### Can't install CLI {#cant-install-cli}

{#action cli::InstallCliBinary} writes a `luma` symlink to `/usr/local/bin`, which requires administrator privileges. If your macOS account isn't in the `admin` group, Luma can't create that symlink and will report that it can't install the CLI automatically.

Instead, you can add an alias pointing to the `cli` binary bundled inside the app. The path depends on where Luma is installed:

```sh
# Default install (Luma in /Applications)
alias luma="/Applications/Luma.app/Contents/MacOS/cli"

# User install (Luma in ~/Applications)
alias luma="$HOME/Applications/Luma.app/Contents/MacOS/cli"

# Preview build (Luma Preview in ~/Applications)
alias luma-preview='"$HOME/Applications/Luma Preview.app/Contents/MacOS/cli"'
```

Add the line that matches your install to your shell configuration file. Use `~/.zshrc` for Zsh (the default on modern macOS) or `~/.bashrc` for Bash.

After you restart your shell, you will be able to use `luma` from your terminal:

```sh
luma .              # Open current folder
luma file.txt       # Open a file
```

### GPU or rendering issues

Luma uses Metal for rendering. If you experience graphical glitches:

1. Ensure macOS is up to date
2. Restart your Mac to reset the GPU state
3. Check Activity Monitor for GPU pressure from other apps

### High memory or CPU usage

If Luma uses more resources than expected:

1. Check for runaway language servers in the terminal output ({#action zed::OpenLog})
2. Try disabling extensions one by one to identify conflicts
3. For large projects, consider using [project settings](./reference/all-settings.md#file-scan-exclusions) to exclude unnecessary folders from indexing

For additional help, see the [Troubleshooting guide](./troubleshooting.md) or [report a Luma issue](https://github.com/Refinex-Space/luma/issues).
