---
title: Luma on Windows
description: Build Luma on Windows, open a remote project, and troubleshoot graphics.
---

# Luma on Windows

## Installing Luma

Follow the [installation guide](./installation.md) and [Windows build instructions](./development/windows.md). The Windows installer places the editor in `Luma.exe` and the command-line launcher in `bin\Luma.exe`.

## Uninstall

See [Uninstall Luma on Windows](./uninstall.md#windows).

## Remote Development (SSH)

Luma supports remote development on Windows through both SSH and WSL. You can connect to remote servers via SSH or work with files inside WSL distributions directly from Luma.

For detailed instructions on setting up and using remote development features, including SSH configuration, WSL setup, and troubleshooting, see the [Remote Development documentation](./remote-development.md).

## Troubleshooting

### Luma fails to start or shows a blank window

- Check that your hardware and operating system version are compatible with Luma. See our [installation guide](./installation.md) for more information.
- Update your GPU drivers from your GPU vendor (Intel/AMD/NVIDIA/Qualcomm).
- Ensure hardware acceleration is enabled in Windows and not blocked by third‑party software.
- Try launching Luma with no extensions or custom settings to isolate conflicts.

### Terminal issues

If activation scripts don’t run, update to the latest version and verify your shell profile files are not exiting early. For Git operations, confirm Git Bash or PowerShell is available and on PATH.

### SSH remoting problems

When prompted for credentials, use the graphical askpass dialog. If it doesn’t appear, check for credential manager conflicts and that GUI prompts aren’t blocked by your terminal.

### Graphics issues

#### Luma fails to open / degraded performance

Luma requires a DirectX 11 compatible GPU to run. If Luma fails to open, your GPU may not meet the minimum requirements.

To check if your GPU supports DirectX 11, run the following command:

```
dxdiag
```

This will open the DirectX Diagnostic Tool, which shows the DirectX version your GPU supports under `System` → `System Information` → `DirectX Version`.

If you're running Luma inside a virtual machine, it will use the emulated adapter provided by your VM. While Luma will work in this environment, performance may be degraded.
