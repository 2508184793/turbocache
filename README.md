<div align="center">

# TurboCache

**轻量、高性能的 Windows 多级硬盘与 NAS 读写缓存加速工具**  
*Rust 高性能核心引擎 · WinFsp 透明文件系统挂载 · C# WPF 原生单文件桌面端*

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

**简体中文** | [English](README_EN.md)

</div>

---

## 项目简介

**TurboCache** 是一款面向 Windows 10/11 的开源多级存储加速工具，可将闲置的 **物理内存（L1 RAM）** 与 **高速固态硬盘（L2 SSD）** 组合为透明读/写缓存层，用于显著加速 **机械硬盘游戏分区**、**移动硬盘**、**局域网 NAS / SMB 共享目录**（如本地大模型加载、素材读写）及任意本地目录。

与传统需要自签内核驱动或关闭 Secure Boot 的方案不同，TurboCache 借助微软签名的 [WinFsp](https://winfsp.dev/rel/) 实现**免内核签名原盘符无缝接管**与透明加速盘挂载，开箱即用、单文件双击运行。

---

## 核心特性

- **三种透明加速模式（支持多盘共用缓存）**
  - **原盘符原位接管（单盘 / 多盘组，如 `F:`、`G:`）**：无需关闭 Secure Boot、无需开启测试模式、不改任何游戏或软件路径，直接原位接管一个或多个机械硬盘/移动硬盘分区共用同一份 L1/L2 缓存（独立命名空间隔离块地址与分盘读写统计）；退出软件、删除任务或点击「安全弹出」自动无损还原原盘符。
  - **指定文件夹 / NAS 共享目录加速（如 `\\192.168.1.x\share` → `X:`）**：将任意本地目录或局域网 SMB 共享挂载为高速缓存盘，显著加速 Ollama 大模型加载、批量图片与素材拷贝；自动检测其他设备外部改动并失效干净缓存，及时回收空闲句柄避免多机共享冲突。
  - **虚拟块镜像模式（`.img`）**：免安装任何驱动即可实测读写缓存与延迟写入对比跑分。
- **L1 内存 + L2 SSD 多级缓存 & 共享 L2 存储池**
  - 支持 **4 KB ~ 512 KB** 可调块粒度，支持纯 L2 模式（`L1 = 0`）且 L2 槽位采用**惰性按需分配**（空 L2 初始内存开销接近 0）；
  - **共享 L2 存储池**：支持创建共享池目录按需给多个缓存任务划分独立子配额，也支持单任务独占 L2 文件，动态扩容/解绑自动回收空间；
  - 支持 **自动动态共享读写空间（Auto）**、滑块拖动、手输任意 `0~100%` 读/写比例以及 6 个快捷比例预设；
  - L2 SSD 持久化缓存采用**紧凑二进制索引（`*.idx.bin` + CRC32 + `u32` 槽位）**，启停毫秒级加载、重启保留热数据，支持 SSD TRIM 回收、无锁并发批量直读与对齐冷读零拷贝。
- **高吞吐延迟写入（Defer-Write）与智能调度**
  - **默认关闭以优先保障强落盘**，按需手动开启；内置 5 种调度模式：`Native` / `Intelligent` / `IdleFlush` / `Buffer` / `Average`；
  - **前台优先退让刷盘**：后台刷盘自动感知前台读写与元数据活动（脏占比 `< 80%` 时自动让路），杜绝连续复制或读写时的带宽争抢掉速；
  - 支持重复写消重（Trimmed Write）、连续块顺序聚合刷盘、写入后立即释放缓存，以及 **顺序冷读 2 MB 后台预读（Read-Ahead）**。
- **移动硬盘拔出保护与全链路数据安全**
  - **原卷强身份绑定（`Volume GUID` + `Volume Serial`）**：严格校验原盘身份，彻底防止拔盘后串盘或格式化误把旧缓存/脏数据刷写到别的硬盘；
  - **热拔出实时监测 & 一键刷盘断开**：结合 Windows `WM_DEVICECHANGE` 与后台定时卷健康巡检，意外拔盘时立即卸载僵尸加速盘并弹出托盘告警；若有未落盘脏数据则暂存保留，重新插回原盘后自动续刷并恢复加速；工具栏/右键提供一键「安全弹出（刷盘并还原原盘符）」；
  - **并发读写与崩溃自愈**：L2 槽位并发读 Pin 守卫 + Copy-on-Write + `write_epoch` 防错块与旧数据回填污染；L2 脏块 CRC32 崩溃恢复日志（`*.dirty.wal`）+ `takeover_journal.json` 写穿落盘；刷盘失败指数退避重试，删任务/退出遇到刷盘失败绝不静默丢数据；
  - **本地控制接口鉴权**：每次启动生成 256-bit 随机 `X-TurboCache-Token` 鉴权并禁止通配跨域访问；
  - 监听系统睡眠自动刷盘、关机 `ShutdownBlockReasonCreate` 阻塞等待、托盘退出实时展示剩余脏数据刷盘进度。
- **内置真实任务对比跑分 & 现代化原生桌面体验**
  - **真实挂载任务对比跑分**：直接对已挂载的原盘/多盘/NAS 任务执行顺序首读、顺序复读、随机 4 KiB 读写与顺序写入对比，并细分统计回源流量、预读回源与 L1/L2 命中量；
  - 单文件 `TurboCache.exe`（内嵌 Rust 核心服务与管理员清单），支持最小化驻留托盘、**免 UAC 弹窗开机自动启动**（任务计划程序）、任务列表右键菜单、3 套向导一键场景预设、元数据内存实时估算、近 60 秒吞吐与命中率曲线以及 `service.log` 5 MB 自动轮转。

---

## 快速开始

### 1. 安装前提依赖（使用原盘接管或文件夹/NAS 加速时需要）
安装微软签名的 [WinFsp](https://winfsp.dev/rel/)（仅需安装一次）：

```powershell
winget install WinFsp.WinFsp
```

### 2. 下载并运行
前往 [GitHub Releases](https://github.com/2508184793/turbocache/releases/latest) 下载最新的 **`TurboCache.exe`**，直接双击运行即可（内嵌后台引擎与管理员权限清单，开箱即用）。

> **提示**：拔出已加速的移动硬盘前，建议先在主界面点击 **「安全弹出」** 完成刷盘并还原原盘符，再通过 Windows 系统托盘确认安全移除硬件。

---

## 推荐场景配置参考

| 使用场景 | 加速模式 | L1 内存 | L2 SSD 分配 | 块大小 | 延迟写入 |
| --- | --- | --- | --- | --- | --- |
| **局域网 NAS / Ollama 模型** | 指定文件夹（`\\NAS\share` → `X:`） | `0 MB`（零内存占用） | 自动动态共享（或 70读/30写） | `64 KB` | 按需开启（`Intelligent` · `10s`） |
| **机械盘游戏原盘加速** | 原盘符原位接管（如 `F:`） | `256 ~ 512 MB` | 自动动态共享（或 80读/20写） | `64 KB` | 默认关闭（有 UPS 可开 `10s`） |
| **高频素材拷贝 / 剪辑盘** | 原盘接管或文件夹挂载 | `256 MB` | `50% 读 / 50% 写` | `32 KB` | `Buffer` · `15s` |

*(以上 3 套配置均已内置在「新建缓存任务」顶部的**快捷场景预设**中，一键即可填充。)*

---

## 项目架构

```text
TurboCache
├── crates/
│   ├── turbocache-core/        # Rust 核心缓存引擎（SLRU+LFU、L1/L2、Defer-Write、预读、Dirty WAL、二进制索引）
│   ├── turbocache-service/     # 鉴权本地控制服务 + WinFsp 2.1 零依赖动态 FFI + 原盘符接管/身份绑定 + 真实任务跑分
│   │   ├── src/winfsp/         # 模块化文件系统层（ffi / cross_session / slots / callbacks）
│   │   └── src/benchmark/      # 真实挂载任务直通 vs 加速对比基准引擎
│   └── turbocache-cli/         # 命令行管理工具（turbocache-cli.exe）
├── ui/
│   └── TurboCache.Wpf/         # C# WPF (.NET Framework 4.8) 单文件原生桌面端（内嵌引擎 exe 与 UAC 清单）
├── scripts/
│   ├── build-all.ps1           # 一键编译 Rust + 单测 + 打包根目录单文件 TurboCache.exe
│   └── run-app.ps1             # 开发模式快速启动脚本
└── .github/workflows/
    └── release.yml             # 打 v* 标签自动构建并发布 GitHub Release
```

---

## 从源码编译

环境要求：**Rust stable (MSVC)** + **Visual Studio 2022 Build Tools (MSBuild / .NET Framework 4.8)**。

```powershell
# 1. 一键编译 Rust Release、运行全量单元测试并生成单文件 TurboCache.exe
powershell -ExecutionPolicy Bypass -File scripts/build-all.ps1

# 2. 运行全部工作区单元测试
cargo test --workspace
```

---

## CLI 常用命令（`turbocache-cli.exe`）

```powershell
turbocache-cli sys                     # 查看本机 RAM、逻辑卷、CPU 忙闲与 WinFsp/权限状态
turbocache-cli ls                      # 查看所有缓存任务与 L2 存储卷
turbocache-cli status <task_id>        # 查看指定任务详细实时性能统计
turbocache-cli flush <task_id>         # 手动立即将指定任务脏数据刷回物理盘
turbocache-cli bench 250 16            # 运行“直通 vs TurboCache 加速”对比基准跑分
```
