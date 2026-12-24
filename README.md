<div align="center">

<img src=".github/assets/logo.png" alt="Vuoom logo" width="96" />

# Vuoom

**Screen recordings that zoom where it matters.**

A free, open-source screen recorder for Windows and macOS. Click, and the camera zooms in. Tidy it up, then export an MP4 or a small GIF. No account, no watermark, no subscription.

<a href="https://apps.microsoft.com/detail/9P3LZBNTXNVW?referrer=appbadge&cid=github-readme"><picture><source media="(prefers-color-scheme: dark)" srcset="https://get.microsoft.com/images/en-us%20light.svg"><img src="https://get.microsoft.com/images/en-us%20dark.svg" alt="Download Vuoom from the Microsoft Store" width="205"></picture></a>

**[Download from GitHub](https://github.com/Razee4315/Vuoom/releases/latest)** · **[Website](https://razee4315.github.io/Vuoom/)** · **[Guide](https://razee4315.github.io/Vuoom/guide/)**

[![Latest release](https://img.shields.io/github/v/release/Razee4315/Vuoom?label=release&color=e5484d)](https://github.com/Razee4315/Vuoom/releases/latest) [![Downloads](https://img.shields.io/github/downloads/Razee4315/Vuoom/total?color=2ea44f)](https://github.com/Razee4315/Vuoom/releases) [![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](./LICENSE)

<img src=".github/assets/demo-zoom.webp" alt="Two clicks in a shop dashboard, and the picture zooms to each one by itself. Free, open source, stays on your computer, no watermark, no subscription." width="820" />

</div>

## What it does

- **[Zooms to your clicks](https://razee4315.github.io/Vuoom/features/auto-zoom/)** and redraws a smooth pointer.
- **[Edits on one timeline](https://razee4315.github.io/Vuoom/features/editor/)**: cut, speed up, add text and arrows, hide private parts.
- **[Records your voice and webcam](https://razee4315.github.io/Vuoom/features/audio-and-webcam/)**, and removes background noise.
- **[Writes captions](https://razee4315.github.io/Vuoom/features/captions/)** on your own computer. Nothing is uploaded.
- **[Exports MP4, GIF or WebP](https://razee4315.github.io/Vuoom/features/gif-export/)**, and fits a GIF under a size limit.

[All features](https://razee4315.github.io/Vuoom/features/) · [Keyboard shortcuts](https://razee4315.github.io/Vuoom/shortcuts/) · [FAQ](https://razee4315.github.io/Vuoom/faq/) · [How it compares](https://razee4315.github.io/Vuoom/compare/)

<img src=".github/assets/screenshot-editor.png" alt="The Vuoom editor: tools on the left, the zoomed video in the middle, zooms and voice on the timeline" width="820" />

## Install

- **Windows 10 and 11:** the [Microsoft Store](https://apps.microsoft.com/detail/9P3LZBNTXNVW) is easiest and keeps Vuoom up to date. Or take the `.exe` or `.msi` from [GitHub](https://github.com/Razee4315/Vuoom/releases/latest).
- **macOS 14 or later, Apple silicon:** the `.dmg` from [GitHub](https://github.com/Razee4315/Vuoom/releases/latest).

The GitHub files are not code-signed yet, so the first start shows a warning. The [guide](https://razee4315.github.io/Vuoom/guide/#install) shows how to get past it.

## Build it

```sh
pnpm install
pnpm tauri dev
```

To work on the interface only, run `pnpm dev` and open the local address with `?mock=1`. No Rust needed. See [how it is built](https://razee4315.github.io/Vuoom/open-source/), [CONTRIBUTING.md](./CONTRIBUTING.md) and [docs](./docs).

## License

[Apache-2.0](./LICENSE). Free for everyone, forever.
