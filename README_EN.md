<div align="center">

# TurboCache

**Lightweight, High-Performance Multi-Tier Disk & NAS Read/Write Cache Accelerator for Windows**  
*Rust Core Engine · Signature-Free WinFsp Transparent Filesystem · Native Single-File WPF App*

<p>
  <a href="https://github.com/2508184793/turbocache/releases/latest">
    <img src="https://img.shields.io/github/v/release/2508184793/turbocache?style=flat-square&color=0F6CBD" alt="Latest Release"/>
  </a>
  <a href="https://github.com/2508184793/turbocache/actions">
    <img src="https://img.shields.io/github/actions/workflow/status/2508184793/turbocache/release.yml?style=flat-square&label=Windows%20Build" alt="Build Status"/>
  </a>
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6?style=flat-square" alt="Windows x64"/>
  <img src="https://img.shields.io/badge/Core-Rust%20%2B%20WPF-orange?style=flat-square" alt="Rust + WPF"/>
</p>

[简体中文](README.md) | **English**

</div>

---

## Overview

**TurboCache** is an open-source Windows 10/11 multi-tier disk caching engine that combines idle **system memory (L1 RAM)** and **high-speed solid-state storage (L2 SSD)** into a transparent read/write acceleration layer for **HDD game libraries**, **portable USB drives**, **LAN NAS / SMB shares** (such as Ollama LLM models and media assets), and local directories.

Unlike traditional kernel-driver cache tools that require unsigned drivers, Test Mode, or disabling Secure Boot, TurboCache builds on Microsoft-signed [WinFsp](https://winfsp.dev/rel/) to provide **in-place original drive-letter takeover** and transparent cache mounts in a single standalone executable.

---

## Key Features

- **Three Acceleration Modes (Including Multi-Volume Cache Groups)**
  - **In-Place Original Drive Takeover (Single or Multi-Volume Group, e.g. `F:`, `G:`)**: Accelerates one or more mechanical/portable HDD partitions under their original drive letters sharing a unified L1/L2 cache pool (with isolated block namespaces and per-volume stats), without disabling Secure Boot, enabling Test Mode, or changing any paths. Automatically restores physical mount points on exit, task removal, or one-click Safe Eject.
  - **Folder & NAS / SMB Share Acceleration (e.g. `\\192.168.1.x\share` → `X:`)**: Mounts any local folder or network share as a cached virtual drive to drastically speed up model loading, thumbnail browsing, and bulk transfers. Automatically invalidates clean cached blocks on external multi-PC modifications and evicts idle handles to avoid SMB sharing conflicts.
  - **Virtual Block Image (`.img`)**: Zero-driver mode for instant side-by-side read/write caching benchmarks.
- **L1 RAM + L2 SSD Multi-Tier Caching & Shared L2 Storage Pools**
  - Configurable block granularity from **4 KB to 512 KB**, supporting pure-L2 mode (`L1 = 0`) with **lazy on-demand L2 slot allocation** (near-zero initial memory footprint for empty L2 volumes);
  - **Shared L2 Storage Pools**: Create a shared pool directory and allocate independent capacity quotas across multiple tasks (with live quota accounting and automatic cleanup), alongside dedicated single-task `.tcl2` volumes;
  - Flexible read/write space allocation for both L1 and L2: **Auto Dynamic Shared Pool**, interactive **slider + manual percentage inputs (`0–100%`)**, plus 6 one-click presets;
  - Persistent L2 SSD cache using a **compact binary index (`*.idx.bin` + IEEE CRC32 + `u32` slots)** for millisecond startup/shutdown, hot-data persistence across reboots, SSD TRIM reclamation, lock-free concurrent contiguous batch reads, and zero-copy aligned cold reads.
- **High-Throughput Defer-Write & Intelligent Scheduling**
  - **Disabled by default** to prioritize strict write durability (opt-in per task); five write-back scheduling modes: `Native`, `Intelligent`, `IdleFlush`, `Buffer`, and `Average`;
  - **Foreground-Priority Flush Yielding**: Background flushing automatically yields when active foreground reads/writes or metadata operations occur (while dirty ratio `< 80%`), eliminating bandwidth contention stalls;
  - Duplicate overwrite coalescing (Trimmed Write), contiguous sequential write aggregation, optional Free-Cache-on-Written, and **automatic 2 MB sequential cold-read Read-Ahead**.
- **Removable Drive Protection & End-to-End Data Safety**
  - **Strict Volume Identity Pinning (`Volume GUID` + `Volume Serial`)**: Verifies exact hardware volume identity on every reattach/recovery so swapping USB drives under the same drive letter or reformatting a disk can never flush stale cache/dirty blocks onto the wrong drive;
  - **Hot-Unplug Detection & One-Click Flush-and-Detach**: Combines Windows `WM_DEVICECHANGE` hooks with periodic background volume health probes to immediately unmount zombie virtual drives and pop tray alerts on unexpected unplugs; preserves pending dirty blocks in memory/WAL and automatically flushes & recovers when the original drive is replugged. Includes a one-click **Safe Eject (Flush & Detach)** action to flush, release handles, and restore the original drive letter before Windows Safely Remove Hardware;
  - **Concurrency Correctness & Crash Recovery**: L2 slot read pinning (`L2ReadPinGuard`), Copy-on-Write dirty updates, and `write_epoch` guards prevent wrong-block reads and stale cold-read poisoning; CRC32-framed L2 Dirty WAL (`*.dirty.wal`) + write-through `takeover_journal.json`; strict flush/delete error propagation with exponential backoff;
  - **Authenticated Local Control API**: Per-launch 256-bit `X-TurboCache-Token` authentication with wildcard CORS removed;
  - Automatic pre-sleep flushing (`PowerModeChanged`), Windows shutdown protection (`ShutdownBlockReasonCreate`), and live dirty-data drain progress on exit.
- **Real-Task Benchmarking & Native Desktop Experience**
  - **Real Mounted Task Benchmark**: Measures direct vs. cached sequential cold read, sequential warm read, random 4 KiB read/write, and sequential write directly on active mounted tasks, reporting origin read, read-ahead, and L1/L2 hit breakdowns;
  - Single-file `TurboCache.exe` (embeds the Rust backend service and UAC administrator manifest), system tray residency with live flush/device status tooltips, **UAC-free auto-start on logon** (Windows Task Scheduler), task context menu, 3 one-click scenario presets with live metadata RAM estimation, real-time 60-second throughput/hit-rate charts, and 5 MB log rotation (`service.log`).

---

## Quick Start

### 1. Prerequisite (for Original Drive Takeover or Folder / NAS Acceleration)
Install Microsoft-signed [WinFsp](https://winfsp.dev/rel/) (one-time setup):

```powershell
winget install WinFsp.WinFsp
```

### 2. Download & Run
Download the latest **`TurboCache.exe`** from [GitHub Releases](https://github.com/2508184793/turbocache/releases/latest) and double-click to launch (embeds both the Rust backend service and administrator manifest).

> **Tip**: Before unplugging an accelerated portable HDD, click **Safe Eject** in TurboCache to flush dirty data and restore the original drive letter, then confirm removal via Windows Safely Remove Hardware.

---

## Recommended Presets

| Workload | Mode | L1 RAM | L2 SSD Allocation | Block Size | Defer-Write |
| --- | --- | --- | --- | --- | --- |
| **LAN NAS / Ollama Models** | Folder Proxy (`\\NAS\share` → `X:`) | `0 MB` (zero RAM) | Auto Shared (or 70R / 30W) | `64 KB` | Opt-in (`Intelligent` · `10s`) |
| **HDD Game Library** | In-Place Drive Takeover (e.g. `F:`) | `256 – 512 MB` | Auto Shared (or 80R / 20W) | `64 KB` | Off by default (or `10s` with UPS) |
| **Heavy Write / Media Scratch** | Drive Takeover or Folder Proxy | `256 MB` | `50% Read / 50% Write` | `32 KB` | `Buffer` · `15s` |

*(All three presets are built directly into the top bar of the **New Cache Task** wizard.)*

---

## Architecture

```text
TurboCache
├── crates/
│   ├── turbocache-core/        # Rust cache engine (SLRU+LFU, L1/L2, Defer-Write, Read-Ahead, Dirty WAL, binary index)
│   ├── turbocache-service/     # Token-authenticated local service + zero-dep WinFsp 2.1 FFI + drive takeover/pinning + benchmarks
│   │   ├── src/winfsp/         # Modular WinFsp layer (ffi / cross_session / slots / callbacks)
│   │   └── src/benchmark/      # Direct-vs-cached real mounted task benchmark runner
│   └── turbocache-cli/         # Command-line tool (turbocache-cli.exe)
├── ui/
│   └── TurboCache.Wpf/         # C# WPF (.NET Framework 4.8) standalone desktop app (embedded service + UAC manifest)
├── scripts/
│   ├── build-all.ps1           # Full release build + unit tests + single-file TurboCache.exe
│   └── run-app.ps1             # Quick development launcher
└── .github/workflows/
    └── release.yml             # Automated Windows build & GitHub Release publishing on v* tags
```

---

## Build from Source

Requirements: **Rust stable (MSVC)** + **Visual Studio 2022 Build Tools (MSBuild / .NET Framework 4.8)**.

```powershell
# 1. Build Rust release binaries, run unit tests, and package single-file TurboCache.exe
powershell -ExecutionPolicy Bypass -File scripts/build-all.ps1

# 2. Run all workspace unit tests
cargo test --workspace
```

---

## CLI Quick Reference (`turbocache-cli.exe`)

```powershell
turbocache-cli sys                     # Inspect host RAM, volumes, CPU idle state, WinFsp & elevation status
turbocache-cli ls                      # List all cache tasks and L2 storage volumes
turbocache-cli status <task_id>        # Show detailed real-time metrics for a task
turbocache-cli flush <task_id>         # Immediately flush all deferred dirty blocks to backing storage
turbocache-cli bench 250 16            # Run direct-vs-cached comparison benchmark
```
