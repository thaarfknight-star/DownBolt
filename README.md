<h1 align="center">DownBolt</h1>

<p align="center">
  <b>A fast, resilient desktop download manager built with Rust &amp; Tauri v2 for unstable internet connections.</b><br>
  Multi-connection segmented downloads, rock-solid resume, parallel queue scheduling, disk pre-allocation, and post-download power actions.
</p>

<p align="center">
  <a href="https://github.com/thaarfknight-star/DownBolt/releases/latest"><b>Download</b></a> ·
  <a href="#install">Install</a> ·
  <a href="#features">Features</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#development">Development</a> ·
  <a href="CHANGELOG_FA.md">Changelog</a>
</p>

<p align="center">
  <a href="https://github.com/thaarfknight-star/DownBolt/actions/workflows/build-rust.yml"><img src="https://github.com/thaarfknight-star/DownBolt/actions/workflows/build-rust.yml/badge.svg" alt="Build"></a>
  <a href="https://github.com/thaarfknight-star/DownBolt/releases/latest"><img src="https://img.shields.io/github/v/release/thaarfknight-star/DownBolt?color=38BDF8&label=release" alt="Latest release"></a>
  <a href="https://github.com/thaarfknight-star/DownBolt/releases"><img src="https://img.shields.io/github/downloads/thaarfknight-star/DownBolt/total?color=1D9E75" alt="Downloads"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-3C3489" alt="Windows 10 | 11">
  <img src="https://img.shields.io/badge/Tauri%20v2-Rust%20%2B%20TS-534AB7" alt="Tauri v2 + Rust + TypeScript">
</p>

<p align="center">
  <b>English</b> ·
  <a href="docs/readme/README.fa.md">فارسی</a>
</p>

<table>
  <tr>
    <td width="33%" valign="top">
      <b>Built for unstable internet</b><br>
      Segmented multi-part Rust engine with automatic retry, backoff, and seamless resume after drops or reconnects.
    </td>
    <td width="33%" valign="top">
      <b>Smart queues &amp; disk safety</b><br>
      Parallel download scheduling, atomic state persistence, safe disk allocation, and clean pause/resume across restarts.
    </td>
    <td width="33%" valign="top">
      <b>Post-download automation</b><br>
      Built-in countdown power actions (sleep, hibernate, shutdown) and signed in-place auto-updates.
    </td>
  </tr>
</table>

## Install

Download the latest Windows NSIS installer from [Releases](https://github.com/thaarfknight-star/DownBolt/releases/latest) and run it — no external runtimes required.

## Features

- **High-Speed Rust Download Engine (`engine.rs`, `manager.rs`)**: Parallel queue scheduler, segmented range requests, live speed/ETA tracking, and resilient error recovery.
- **Persistent Queue & Store (`store.rs`, `model.rs`)**: Survives app restarts and network outages without losing download progress.
- **Safe Disk I/O (`disk.rs`)**: Clean file allocation and atomic write handling.
- **Power Actions (`power.rs`)**: Optional automatic shutdown/sleep countdown once all active downloads finish.
- **Built-in Updater (`updater.rs`)**: Checks for and installs new releases automatically.

## Architecture

| Module | Responsibility |
| --- | --- |
| `src-tauri/src/engine.rs` | Core HTTP range/segmented download worker |
| `src-tauri/src/manager.rs` | Queue state machine, parallel scheduler, and resume logic |
| `src-tauri/src/disk.rs` | Safe file creation, pre-allocation, and disk writes |
| `src-tauri/src/store.rs` / `model.rs` | Persistent download state & typed frontend IPC models |
| `src-tauri/src/power.rs` | Post-download system power actions |
| `src-tauri/src/updater.rs` | Release update checker & installer |
| `src/` | TypeScript UI (`src/lib/api.ts`, `src/ui/`, `src/main.ts`) |

## Development

```bash
git clone https://github.com/thaarfknight-star/DownBolt.git
cd DownBolt
npm install
npm run tauri dev
```

## Privacy & Security

DownBolt runs 100% locally on your PC, collects no telemetry, and connects only to the download URLs you add (plus GitHub Releases when checking for updates).

## Contributors

<table>
  <tr>
    <td align="center" width="200">
      <a href="https://github.com/thaarfknight-star">
        <img src="https://github.com/thaarfknight-star.png?size=96" width="72" height="72" alt="thaarfknight-star"><br>
        <b>thaarfknight-star</b>
      </a><br>
      <sub>Creator &amp; Maintainer</sub>
    </td>
    <td align="center" width="200">
      <a href="https://github.com/apps/gemini-code-assist">
        <img src="https://www.gstatic.com/lamda/images/gemini_sparkle_v002_d4735304ff6292a690345.svg" width="72" height="72" alt="Gemini"><br>
        <b>Gemini</b>
      </a><br>
      <sub>AI Co-Developer</sub>
    </td>
  </tr>
</table>

<p align="center">
  <a href="https://github.com/thaarfknight-star/DownBolt/stargazers"><img src="docs/media/star-history.svg" alt="DownBolt Star History" width="680"></a>
</p>
