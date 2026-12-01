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

**TurboCache** 是一款面向 Windows 10/11 的开源多级存储加速工具，可将闲置的 **物理内存（L1 RAM）** 与 **高速固态硬盘（L2 SSD）** 组合为透明读/写缓存层，用于显著加速 **机械硬盘游戏分区**、**局域网 NAS / SMB 共享目录**（如本地大模型加载、素材读写）及任意本地目录。

与传统需要自签内核驱动或关闭 Secure Boot 的方案不同，TurboCache 借助微软签名的 [WinFsp](https://winfsp.dev/rel/) 实现**免内核签名原盘符无缝接管**与透明加速盘挂载，开箱即用、单文件双击运行。

---

## 核心特性

- **三种透明加速模式**
  - **原盘符原位接管（如 `F:`）**：无需关闭 Secure Boot、无需开启测试模式、不改任何游戏或软件路径，直接原位接管机械硬盘分区；退出软件或删除任务自动无损还原原盘符（支持断电日志自愈与跨 UAC 会话「此电脑」可见）。
  - **指定文件夹 / NAS 共享目录加速（如 `\\192.168.1.x\share` → `X:`）**：将任意本地目录或局域网 SMB 共享挂载为高速缓存盘，显著加速 Ollama 大模型加载、批量图片与素材拷贝。
  - **虚拟块镜像模式（`.img`）**：免安装任何驱动即可实测读写缓存与延迟写入对比跑分。
- **L1 内存 + L2 SSD 多级缓存（支持纯 L2 / `L1 = 0`）**
  - 支持 **4 KB ~ 512 KB** 可调块粒度；
  - 支持 **自动动态共享读写空间（Auto）**、滑块拖动、手输任意 `0~100%` 读/写比例以及 6 个快捷比例预设；
  - L2 SSD 持久化缓存采用**紧凑二进制索引（`*.idx.bin` + CRC32 + `u32` 槽位）**，启停毫秒级加载、重启保留热数据，支持 SSD TRIM 回收与无锁并发批量直读。
- **高吞吐延迟写入（Defer-Write）与智能调度**
  - 内置 5 种调度模式：`Native` / `Intelligent` / `IdleFlush` / `Buffer` / `Average`；
  - **前台优先退让刷盘**：后台刷盘自动感知前台读写与元数据活动（脏占比 `< 80%` 时自动让路），杜绝连续复制或读写时的带宽争抢掉速；
  - 支持重复写消重（Trimmed Write）、连续块顺序聚合刷盘、写入后立即释放缓存，以及 **顺序冷读 2 MB 后台预读（Read-Ahead）**。
- **全链路数据安全保护**
  - L1 / L2 均具备 `dirty_gen` 写入代号防并发覆写竞态；
  - 刷盘失败（如 NAS 离线/休眠）自动指数退避并告警，恢复后自动续刷；
  - 监听系统睡眠自动刷盘、关机 `ShutdownBlockReasonCreate` 阻塞等待、托盘退出实时展示剩余脏数据刷盘进度；
  - `io_gate` 安全删除机制 + 异步时间戳/属性回写 + 基础 ACL 透传。
- **现代化原生桌面体验**
  - 单文件 `TurboCache.exe`（已内嵌 Rust 核心服务），支持最小化驻留托盘、**免 UAC 弹窗开机自动启动**（任务计划程序）、任务列表右键快捷菜单、3 套向导一键场景预设、元数据内存实时估算、近 60 秒吞吐与命中率实时曲线以及 `service.log` 5 MB 自动轮转。

---

## 快速开始

### 1. 安装前提依赖（使用原盘接管或文件夹/NAS 加速时需要）
安装微软签名的 [WinFsp](https://winfsp.dev/rel/)（仅需安装一次）：

```powershell
winget install WinFsp.WinFsp
```

### 2. 下载并运行
前往 [GitHub Releases](https://github.com/2508184793/turbocache/releases/latest) 下载最新的 **`TurboCache.exe`**，直接双击运行即可（内嵌后台引擎，无需额外配置）。

> **提示**：如需使用「原盘符原位接管」或「开机免 UAC 自启」，点击主界面左上角「点此提权」或右键以管理员身份运行即可。

---

## 推荐场景配置参考

| 使用场景 | 加速模式 | L1 内存 | L2 SSD 分配 | 块大小 | 延迟写入 |
| --- | --- | --- | --- | --- | --- |
| **局域网 NAS / Ollama 模型** | 指定文件夹（`\\NAS\share` → `X:`） | `0 MB`（零内存占用） | 自动动态共享（或 70读/30写） | `64 KB` | `Intelligent` · `10s` |
| **机械盘游戏原盘加速** | 原盘符原位接管（如 `F:`） | `256 ~ 512 MB` | 自动动态共享（或 80读/20写） | `64 KB` | `Intelligent` · `10s` |
| **高频素材拷贝 / 剪辑盘** | 原盘接管或文件夹挂载 | `256 MB` | `50% 读 / 50% 写` | `32 KB` | `Buffer` · `15s` |

*(以上 3 套配置均已内置在「新建缓存任务」顶部的**快捷场景预设**中，一键即可填充。)*

---

## 项目架构

```text
TurboCache
├── crates/
│   ├── turbocache-core/        # Rust 核心缓存引擎（SLRU+LFU、L1/L2、Defer-Write、预读、二进制索引）
│   ├── turbocache-service/     # 本地 HTTP 控制服务 + WinFsp 2.1 零依赖动态 FFI + 原盘符无缝接管
│   │   └── src/winfsp/         # 模块化文件系统层（ffi / cross_session / slots / callbacks）
│   └── turbocache-cli/         # 命令行管理工具（turbocache-cli.exe）
├── ui/
│   └── TurboCache.Wpf/         # C# WPF (.NET Framework 4.8) 单文件原生桌面端（内嵌引擎 exe）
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
