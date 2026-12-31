---
title: CLI Reference
description: "Reference for Luma's command-line interface (CLI), including opening files and directories, integrating with tools, and controlling Luma from scripts."
---

# CLI Reference

Use Luma's command-line interface (CLI) to open files and directories, integrate with other tools, and control Luma from scripts.

## Installation

On macOS, press {#kb search::FindAction} and run {#action cli::InstallCliBinary}. The stable release installs the `luma` command at `/usr/local/bin/luma`. Other release channels include the channel name in the command.

On Linux, add the directory containing the `luma` command to your `PATH` if your package hasn't done so.

On Windows, add the `bin` directory inside the Luma installation to your `PATH`. You can also use the full path to `bin\Luma.exe`.

## Usage

```sh
luma [OPTIONS] [PATHS]...
```

## Opening Files and Directories

Open a file:

```sh
luma myfile.txt
```

Open a directory as a workspace:

```sh
luma ~/projects/myproject
```

Open multiple files or directories:

```sh
luma file1.txt file2.txt ~/projects/myproject
```

Open a file at a specific line and column:

```sh
luma myfile.txt:42        # Open at line 42
luma myfile.txt:42:10     # Open at line 42, column 10
```

## Options

### `-w`, `--wait`

Wait for all opened files to be closed before the CLI exits. When opening a directory, waits until the window is closed.

This is useful for integrating Luma with tools that expect an editor to block until editing is complete (e.g., `git commit`):

```sh
export EDITOR="luma --wait"
git commit  # Opens Luma and waits for you to close the commit message file
```

### `-n`, `--new`

Open paths in a new workspace window, even if the paths are already open in an existing window:

```sh
luma -n ~/projects/myproject
```

### `-a`, `--add`

Add paths to an existing project, preferring a matching project and then the
focused window's active local project. Open a new window if no local project is
open:

```sh
luma -a newfile.txt
```

### `-r`, `--reuse`

Reuse an existing window, replacing its current workspace with the new paths:

```sh
luma -r ~/projects/different-project
```

### `-e`, `--existing`

Open paths in an existing Luma window instead of creating a new one:

```sh
luma -e myfile.txt
```

By default (without `-n`, `-a`, `-r`, or `-e`), directories open in the current window's sidebar. You can change this default with the `cli_default_open_behavior` setting. See [Windows & Projects](../windows-and-projects.md) for more details.

### `--diff <OLD_PATH> <NEW_PATH>`

Open a diff view comparing two files. Can be specified multiple times:

```sh
luma --diff file1.txt file2.txt
luma --diff old.rs new.rs --diff old2.rs new2.rs
```

### `--foreground`

Run Luma in the foreground, keeping the terminal attached. Useful for debugging:

```sh
luma --foreground
```

### `--user-data-dir <DIR>`

Use a custom directory for all user data (database, extensions, logs) instead of the default location:

```sh
luma --user-data-dir ~/.luma-custom
```

Default locations:

- **macOS:** `~/Library/Application Support/Luma`
- **Linux:** `$XDG_DATA_HOME/luma` (typically `~/.local/share/luma`)
- **Windows:** `%LOCALAPPDATA%\Luma`

### `-v`, `--version`

Print Luma's version and exit:

```sh
luma --version
```

### `--completions <SHELL>`

Generate shell completions for the `luma` CLI:

#### Bash

Add to `~/.bashrc`:

```bash
eval "$(luma --completions bash)"
```

#### Elvish

Add to `~/.config/elvish/rc.elv`:

```elvish
set edit:completion:arg-completer[luma] = { |@args|
    eval (luma --completions elvish | slurp)
    $edit:completion:arg-completer[luma] $@args
}
```

#### Fish

Add to `~/.config/fish/config.fish`:

```fish
luma --completions fish | source
```

#### Nushell

Add to `~/.config/nushell/config.nu`:

```nu
mkdir ($nu.data-dir | path join "vendor/autoload")
^luma --completions nushell | save --force ($nu.data-dir | path join "vendor/autoload/luma.nu")
```

#### Powershell

Add to `$PROFILE`:

```powershell
(&luma --completions powershell) | Out-String | Invoke-Expression
```

#### Zsh

Add to `~/.zshrc`:

```zsh
eval "$(luma --completions zsh)"
```

### `--uninstall`

Uninstall Luma and remove all related files (macOS and Linux only):

```sh
luma --uninstall
```

### `--luma <PATH>`

Specify a custom path to the Luma application or binary:

```sh
luma --luma /path/to/Luma.app myfile.txt
```

## Reading from Standard Input

Read content from stdin by passing `-` as the path:

```sh
echo "Hello, World!" | luma -
cat myfile.txt | luma -
ps aux | luma -
```

This creates a temporary file with the stdin content and opens it in Luma.

## URL Handling

The CLI can open `luma://`, `file://`, and `ssh://` URLs:

```sh
luma luma://settings
luma file:///Users/whatever/.zshrc
luma ssh://me@example.com/abs/path
luma ssh://me@example.com:/abs/path
luma ssh://me@example.com/~/project
luma ssh://me@example.com:~/project
```

## Using Luma as Your Default Editor

Set Luma as your default editor for Git and other tools:

```sh
export EDITOR="luma --wait"
export VISUAL="luma --wait"
```

Add these lines to your shell configuration file (e.g., `~/.bashrc`, `~/.zshrc`).

## macOS: Switching Release Channels

On macOS, you can launch a specific release channel by passing the channel name as the first argument:

```sh
luma --stable myfile.txt
luma --preview myfile.txt
luma --nightly myfile.txt
```

## WSL Integration (Windows)

On Windows, the CLI supports opening paths from WSL distributions. This is handled automatically when launching Luma from within WSL.

## Exit Codes

| Code | Meaning                           |
| ---- | --------------------------------- |
| `0`  | Success                           |
| `1`  | Error (details printed to stderr) |

When using `--wait`, the exit code reflects whether the files were saved before closing.
