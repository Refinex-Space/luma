---
title: Build Luma for macOS, Linux, and Windows
description: Get the Luma source code, install build dependencies, and start the editor.
---

# Installing Luma

Use [Refinex-Space/luma](https://github.com/Refinex-Space/luma) for the desktop editor. The Zed installer and Zed packages install the upstream editor.

## Build from source {#build-from-source}

Clone the repository and open the project folder.

```sh
git clone https://github.com/Refinex-Space/luma.git
cd luma
```

Install the dependencies for your platform.

- [macOS](./development/macos.md#dependencies)
- [Windows](./development/windows.md#dependencies)
- [Linux](./development/linux.md#dependencies)

Build and run Luma from the project folder. Cargo uses the original package and executable name, `zed`.

```sh
cargo build --locked -p zed --bin zed
cargo run --locked -p zed --bin zed
```

## Releases and updates {#releases-and-updates}

Check [Luma Releases](https://github.com/Refinex-Space/luma/releases) for published builds. If your platform has no package, use the source build above. [Automatic desktop updates](./update.md) are disabled.

## System Requirements

These requirements come from the upstream editor. Platform support varies by build.

### macOS

Luma requires macOS 12.0 (Monterey) or later.

| Version            | Codename    | Apple Status   | Upstream Status     |
| ------------------ | ----------- | -------------- | ------------------- |
| macOS 27.x         | Golden Gate | Supported      | Supported           |
| macOS 26.x         | Tahoe       | Supported      | Supported           |
| macOS 15.x         | Sequoia     | Supported      | Supported           |
| macOS 14.x         | Sonoma      | EOL 2026-09-14 | Supported           |
| macOS 13.x         | Ventura     | EOL 2025-09-15 | Supported           |
| macOS 12.x (12.3+) | Monterey    | EOL 2024-09-16 | Supported           |
| macOS 12.0–12.2    | Monterey    | EOL 2024-09-16 | Partially Supported |

The macOS releases labelled "Partially Supported" (Monterey 12.0–12.2) do not support screen sharing via Zed Collaboration.
Screen sharing uses [ScreenCaptureKit.framework](https://developer.apple.com/documentation/screencapturekit/), which is available on macOS 12.3 and newer.

Apple support status and EOL dates are from [endoflife.date](https://endoflife.date/macos).

#### Mac Hardware

Luma supports machines with Intel (x86_64) or Apple (aarch64) processors that meet the above macOS requirements:

- MacBook Pro (Early 2015 and newer)
- MacBook Air (Early 2015 and newer)
- MacBook (Early 2016 and newer)
- Mac Mini (Late 2014 and newer)
- Mac Pro (Late 2013 or newer)
- iMac (Late 2015 and newer)
- iMac Pro (all models)
- Mac Studio (all models)

### Linux

Luma supports 64-bit Intel/AMD (x86_64) and 64-bit Arm (aarch64) processors.

Luma requires a Vulkan 1.3 driver and the following desktop portals:

- `org.freedesktop.portal.FileChooser`
- `org.freedesktop.portal.OpenURI`
- `org.freedesktop.portal.Secret` or `org.freedesktop.Secrets`

### Windows

The Windows build targets the following systems.

| Version                            | Upstream Status |
| ---------------------------------- | --------------- |
| Windows 11, version 22H2 and later | Supported       |
| Windows 10, version 1903 and later | Supported       |

A 64-bit operating system is required to run Luma.

#### Windows Hardware

Luma supports machines with x64 (Intel, AMD) or Arm64 (Qualcomm) processors that meet the following requirements:

- Graphics: A GPU that supports DirectX 11 (most PCs from 2012+).
- Driver: Current NVIDIA/AMD/Intel/Qualcomm driver (not the Microsoft Basic Display Adapter).

### FreeBSD

Not yet available as an official download. Can be built [from source](./development/freebsd.md).

### Web

Not supported at this time. See the [upstream platform support issue](https://github.com/zed-industries/zed/issues/5391).
