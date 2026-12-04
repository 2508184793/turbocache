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

Built on Microsoft-signed [WinFsp](https://winfsp.dev/rel/), TurboCache requires no unsigned kernel drivers, no Test Mode, and no disabling Secure Boot—delivering **in-place original drive-letter takeover** and transparent cache mounts in a single standalone executable.

---

## Screenshots

### Main Console (In-Place Drive Takeover & Shared L2 On-Demand Pool)
![TurboCache Main Console](pic/main.png)

### Built-In Real-Task Benchmark (Single-File + 1024 Randomized Multi-File Suite)
![TurboCache Real-Task Benchmark](pic/test.png)

---

## Key Features

### 1. Three Transparent Acceleration Modes (Including Multi-Volume Groups)
- **In-Place Original Drive Takeover (Single or Multi-Volume Group, e.g. `F:`, `G:`)**: Accelerates one or more mechanical/portable HDD partitions under their original drive letters sharing a unified L1/L2 cache pool (with isolated block namespaces and per-volume stats) without changing any app or game paths. Automatically restores physical mount points on exit, task removal, or one-click Flush & Detach, with transactional validation and rollback for multi-letter detach.
- **Folder & NAS / SMB Share Acceleration (e.g. `\\192.168.1.x\share` → `X:`)**: Mounts any local folder or network share as a cached virtual drive to accelerate LLM loading, source trees, and bulk transfers. Features bounded-timeout online/offline UNC reachability probes with debounced verification (auto-unmount on disconnect, auto-reconnect on recovery), automatic clean-cache invalidation on external changes, and idle handle eviction.
- **Virtual Block Image (`.img`)**: Zero-driver mode for instant read/write caching and defer-write testing.

### 2. L1 RAM + L2 SSD Multi-Tier Caching & Dynamic Shared L2 Pools
- **Flexible Block Granularity & Low Memory Overhead**: Supports **4 KB – 512 KB** block sizes and pure-L2 mode (`L1 = 0`) with **lazy on-demand L2 slot allocation** (near-zero initial memory footprint for empty L2 caches).
- **Shared L2 Storage Pools (Fixed Quota & On-Demand Auto-Allocation)**:
  - Share one SSD pool directory across multiple tasks alongside dedicated single-task `.tcl2` volumes;
  - **On-Demand Auto-Allocation (Borrow & Reclaim)**: Starts with equal shares and automatically lends unused headroom from idle tasks when an active task approaches full capacity (`≤ 20%` free), while allowing tasks below their fair share to reclaim capacity when needed—persisting quota shrinks before growing receivers to prevent overcommit on crash;
  - Transactional rebalancing on task create/update/delete or pool resize, with in-place same-path resize preserving warm cache and full rollback on failure.
- **Flexible Read/Write Ratios**: Auto dynamic shared read/write pool, interactive sliders, manual `0–100%` inputs, and 6 quick presets for both L1 and L2.
- **High-Performance Persistent L2 Engine**: Compact binary index (`*.idx.bin` + IEEE CRC32 + `u32` slots) for millisecond startup/shutdown and warm-cache persistence across reboots, with SSD TRIM reclamation, lock-free concurrent contiguous batch reads, and zero-copy aligned cold reads.

### 3. High-Throughput Defer-Write & Intelligent Scheduling
- **Disabled by default** to prioritize strict durability (opt-in per task), with five scheduling modes: `Native`, `Intelligent`, `IdleFlush`, `Buffer`, and `Average`.
- **Foreground-Priority Flush Yielding**: Background flushing automatically yields to foreground reads/writes and metadata operations (while dirty ratio `< 80%`) to prevent bandwidth contention; random L2 flushes batch backing-storage syncs to minimize seek overhead.
- Duplicate overwrite coalescing (Trimmed Write), sequential write aggregation, optional Free-Cache-on-Written, and **automatic 2 MB sequential cold-read Read-Ahead**.

### 4. WinFsp Hot-Path Optimization & End-to-End Data Safety
- **Small-File & Directory Hot-Path Optimizations**: Metadata caching and write-handle reuse on `cb_create`/`cb_close`, allocation-minimal path building in `cb_read_directory`, and read-lock fast paths on unmodified opens that avoid locking the cache engine.
- **Strict Volume Identity Pinning (`Volume GUID` + `Volume Serial`)**: Verifies exact hardware volume identity on every mount/recovery so swapped USB drives or reformatted partitions never receive stale cache or dirty blocks.
- **Hot-Unplug Detection & One-Click Flush & Detach**: Combines Windows `WM_DEVICECHANGE` hooks with periodic volume health probes to immediately unmount zombie drives and alert via tray notifications; retains pending dirty blocks and resumes flushing upon replug.
- **Offline Task Maintenance**: Supports editing clean task configs and clearing cache while a target drive is offline, plus explicit double-confirmed force clear when pending dirty WAL data exists.
- **Concurrency Correctness & Crash Recovery**: L2 slot read pinning (`L2ReadPinGuard`), Copy-on-Write dirty updates, and `write_epoch` guards prevent wrong-block reads and stale cold-read poisoning; CRC32-framed `.dirty.wal` persists before slot commit and before slot retirement, repairs truncated crash tails automatically, and never truncates on lock/read errors; multi-handle authoritative file length tracking preserves partial-block prefixes on shrink.
- **Local Control Security & Power Safety**: Per-launch 256-bit `X-TurboCache-Token` authentication with wildcard CORS removed; pre-sleep flushing and Windows `ShutdownBlockReasonCreate` drain protection.

### 5. Built-In Real-Task Benchmark Suite & Native Desktop Console
- **4 Real-Task Benchmark Suites**: **Full**, **Read-Heavy (Games & Assets)**, **Multi-File**, and **Quick Single-File** covering sequential cold/warm reads, random 4 KiB read/write, 4-thread concurrent random reads, 70/30 mixed random I/O, sequential writes, multi-file cold/warm/concurrent reads, batch file creation, directory listing, file open overhead, and **P95 latency (ms)**.
- **Flexible Multi-File Sizes & Markdown Export**: Supports arbitrary multi-file counts, fixed sizes (`64 / 256 / 512 / 1024 KiB`, 4 KiB-aligned unbuffered reads) or **randomized sizes (4 KiB up to cap, identical distribution on direct and cached paths)** with free-space prechecks; displays 4 KPI cards, color-coded speedup bars, automatic environment diagnostics (Defender scan overhead, write-through mode, drive DRAM cache), retry-safe clipboard copy, and one-click Markdown report export.
- **Single-File Native WPF App**: Standalone `TurboCache.exe` embedding the Rust service and UAC manifest, featuring live L2 usage/quota progress & on-demand/fixed badges, 60-second live throughput/hit-rate charts, 3 wizard presets with live metadata RAM estimation, tray residency, **UAC-free logon auto-start** (Windows Task Scheduler), and 5 MB rotating `service.log`.

---

## Quick Start

### 1. Prerequisite (for Original Drive Takeover or Folder / NAS Acceleration)
Install Microsoft-signed [WinFsp](https://winfsp.dev/rel/) (one-time setup):

```powershell
winget install WinFsp.WinFsp
```

### 2. Download & Run
Download the latest **`TurboCache.exe`** from [GitHub Releases](https://github.com/2508184793/turbocache/releases/latest) and double-click to launch (embeds both the Rust backend service and administrator manifest).

> **Tip**: Before unplugging an accelerated portable HDD, click **Flush & Detach** in TurboCache to flush dirty data and restore the original drive letter, then confirm removal via Windows Safely Remove Hardware.

---

## Recommended Presets

| Workload | Mode | L1 RAM | L2 SSD Allocation | Block Size | Defer-Write |
| --- | --- | --- | --- | --- | --- |
| **LAN NAS / Ollama Models** | Folder Proxy (`\\NAS\share` → `X:`) | `0 MB` (zero RAM) | Shared Pool Auto (or 70R / 30W) | `64 KB` | Opt-in (`Intelligent` · `10s`) |
| **HDD Game Library** | In-Place Drive Takeover (e.g. `F:`) | `256 – 512 MB` | Shared Pool Auto (or 80R / 20W) | `64 KB` | Off by default (or `10s` with UPS) |
| **Heavy Write / Media Scratch** | Drive Takeover or Folder Proxy | `256 MB` | `50% Read / 50% Write` | `32 KB` | `Buffer` · `15s` |

*(All three presets are built directly into the top bar of the **New Cache Task** wizard.)*

---

## Architecture

```text
TurboCache
├── crates/
│   ├── turbocache-core/        # Rust cache engine (SLRU+LFU, L1/L2, Defer-Write, Read-Ahead, Dirty WAL, binary index)
│   ├── turbocache-service/     # Token-authenticated service + WinFsp 2.1 FFI + drive takeover + shared L2 scheduler + benchmarks
│   │   ├── src/state/          # Background shared L2 on-demand capacity lending/reclaiming & state persistence
│   │   ├── src/winfsp/         # Modular WinFsp layer (ffi / cross_session / slots / callbacks)
│   │   └── src/benchmark/      # Direct-vs-cached real mounted task benchmark & latency runner
│   └── turbocache-cli/         # Command-line tool (turbocache-cli.exe)
├── ui/
│   └── TurboCache.Wpf/         # C# WPF (.NET Framework 4.8) standalone desktop app (embedded service + UAC manifest)
├── scripts/
│   ├── build-all.ps1           # Full release build + unit tests + single-file TurboCache.exe
│   └── run-app.ps1             # Quick development launcher
└── .github/workflows/
    └── release.yml             # Automated Windows build, old release cleanup & GitHub Release publishing on v* tags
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
