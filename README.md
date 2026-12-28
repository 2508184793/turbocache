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

**TurboCache** 是一款面向 Windows 10/11 的开源多级存储缓存加速工具，可将闲置的 **物理内存（L1 RAM）** 与 **高速固态硬盘（L2 SSD）** 组合为透明读/写缓存层，用于显著加速 **机械硬盘游戏分区**、**移动硬盘**、**局域网 NAS / SMB 共享目录**（如本地大模型加载、素材读写）以及任意本地目录。

借助微软签名的 [WinFsp](https://winfsp.dev/rel/) 用户态文件系统框架，TurboCache 无需关闭 Secure Boot、无需开启测试模式，即可实现**原盘符无缝原位接管**与透明加速盘挂载，单文件双击开箱即用。

---

## 界面预览

### 主控制台（原盘接管实时监控与共享 L2 按需调度）
![TurboCache 主控制台](pic/main.png)

### 内置实盘读写加速跑分（单文件 + 1024 随机多文件全面对比）
![TurboCache 读写加速跑分](pic/test.png)

---

## 核心特性

### 1. 三种透明加速模式（支持多盘共用缓存）
- **原盘符原位接管（单盘 / 多盘组，如 `F:`、`G:`）**：不改任何游戏、工程或软件路径，直接原位接管一个或多个机械硬盘/移动硬盘分区共用同一份 L1/L2 缓存（独立命名空间隔离块地址，支持分盘读写统计）；退出软件、删除任务或点击「安全弹出」自动无损还原原盘符，多临时盘符解绑支持全量校验与失败原子回滚。
- **指定文件夹 / NAS 共享目录加速（如 `\\192.168.1.x\share` → `X:`）**：将本地目录或局域网 SMB 共享挂载为缓存盘。后台异步检查共享目录，等待响应时保留盘符。只有连续至少 3 次独立查询失败、持续至少 8 秒且没有写入活动时才自动卸载。恢复后自动重连并尝试刷回暂存数据。若文件传输中断，请先保留源文件并核对目标文件，刷盘完成不代表整批传输完成。
- **虚拟块镜像模式（`.img`）**：免安装驱动即可进行读写缓存与延迟写入实测。

### 2. L1 内存 + L2 SSD 多级缓存与共享 L2 动态存储池
- **灵活粒度与极低内存占用**：支持 **4 KB ~ 512 KB** 可调块大小与纯 L2 模式（`L1 = 0`），L2 槽位采用**惰性按需分配**（空 L2 初始内存开销接近 0）。
- **共享 L2 存储池（固定配额 / 按需自动分配）**：
  - 支持创建共享池目录给多个缓存任务共用同一块 SSD 空间，也支持单任务独占 `.tcl2` 缓存文件；
  - **自动分配（按需借用与回收）**：起始平分池内剩余空间，运行中当活跃任务缓存接近用满时，后台自动借用空闲任务的冗余配额；其他任务需要时自动收回应有公平份额，且先落盘配额再扩缩容，避免超分；
  - 增删任务、调整池容量或同路径扩缩容均在内存中原地交接并保留热缓存，中途失败自动回滚配额。
- **精细读写比例控制**：L1/L2 均支持**自动动态共享读写空间（Auto）**、滑块拖动、手输 `0~100%` 读写比例与 6 组快捷预设。
- **高性能 L2 持久化引擎**：采用紧凑二进制索引（`*.idx.bin` + IEEE CRC32 + `u32` 槽位），启停毫秒级加载、重启保留热数据；支持 SSD TRIM 回收、无锁并发批量直读与对齐冷读零拷贝。

### 3. 高吞吐延迟写入（Defer-Write）与智能调度
- **默认关闭以优先保障强落盘**，按需手动开启；内置 5 种调度策略：`Native` / `Intelligent` / `IdleFlush` / `Buffer` / `Average`。
- **前台优先退让刷盘**：后台刷盘自动感知前台读写与元数据活动（脏占比 `< 80%` 时自动让路），杜绝连续拷贝或加载时的带宽争抢掉速；随机 L2 刷盘批量合并源盘同步，大幅减少机械盘磁头寻道。
- 支持重复写消重（Trimmed Write）、连续块顺序聚合刷盘、写入后立即释放缓存，以及 **顺序冷读 2 MB 后台预读（Read-Ahead）**。

### 4. WinFsp 热路径优化与全链路数据安全
- **小文件与目录热路径优化**：`cb_create` / `cb_close` 元数据缓存与写句柄复用、`cb_read_directory` 零冗余路径构建、无修改文件打开走读锁快路径跳过缓存引擎互斥锁，显著降低海量小文件与目录扫描开销。
- **原卷强身份绑定（`Volume GUID` + `Volume Serial`）**：严格校验原盘硬件身份，杜绝拔插串盘或格式化误把旧缓存/脏数据刷写到其他硬盘。
- **热拔出实时监测 & 一键安全弹出**：结合 Windows `WM_DEVICECHANGE` 与后台定时健康巡检，意外拔盘立即卸载僵尸加速盘并弹出托盘告警；未落盘脏数据安全保留，插回原盘后自动续刷并恢复加速；支持一键「刷盘并断开」安全还原原盘符。
- **离线任务维护**：原盘离线或未连接时，支持编辑干净任务配置与清空缓存；存在未落盘待写数据时提供二次确认强制清空。
- **崩溃自愈与并发一致性**：L2 槽位读 Pin 守卫 + Copy-on-Write + `write_epoch` 防错块与旧数据回填；L2 脏块 CRC32 日志（`*.dirty.wal`）先写穿落盘再提交槽位，先确认源盘与日志同步再回收槽位，自动修复断电残尾且遇文件锁绝不误清日志；多句柄共享权威文件长度，截断文件完整保留跨块前半段待写数据。
- **系统级电源与鉴权保护**：每次启动生成 256-bit 随机 `X-TurboCache-Token` 本地鉴权并禁用通配 CORS；监听系统休眠自动刷盘、关机 `ShutdownBlockReasonCreate` 阻塞等待落盘。

### 5. 内置实盘对比跑分与原生桌面控制台
- **4 套实盘读写跑分套件**：支持 **全面测试**、**游戏与素材加载（纯读）**、**专项多文件**、**快速单文件**；覆盖顺序首读/复读、随机 4 KiB 读/写、4 线程并发随机读、70/30 混合随机、顺序写入，以及多文件首读/复读/4 线程并发热读/批量创建写入、目录列举、文件打开开销与 **P95 延迟（ms）**。
- **灵活多文件参数与报告导出**：支持自定义多文件数量、固定大小（`64 / 256 / 512 / 1024 KiB`，4 KiB 对齐无缓冲读）或 **随机大小（4 KiB ~ 上限，双路径同分布）** 与磁盘空间预检；内置 4 格 KPI 概览卡、分类/倍率胶囊进度条、自动环境诊断提示（自动识别 Defender 扫描、直写模式与硬件缓存影响），支持剪贴板重试复制与一键保存 Markdown 报告。
- **现代化单文件桌面端**：单文件 `TurboCache.exe` 内嵌 Rust 后台引擎与管理员清单，支持任务列表实时 L2 已用/配额与按需状态展示、近 60 秒吞吐与命中率曲线、3 套场景向导预设与元数据内存估算、最小化驻留托盘、**免 UAC 弹窗开机自启**（任务计划程序）及 `service.log` 5 MB 自动轮转。

---

## 快速开始

### 1. 安装前提依赖（使用原盘接管或文件夹 / NAS 加速时需要）
安装微软签名的 [WinFsp](https://winfsp.dev/rel/)（仅需安装一次）：

```powershell
winget install WinFsp.WinFsp
```

### 2. 下载并运行
前往 [GitHub Releases](https://github.com/2508184793/turbocache/releases/latest) 下载最新的 **`TurboCache.exe`**，直接双击运行即可（内嵌后台引擎与管理员权限清单，开箱即用）。

> **提示**：拔出已加速的移动硬盘前，建议先在主界面点击 **「刷盘并断开」** 完成刷盘并还原原盘符，再通过 Windows 系统托盘确认安全移除硬件。

---

## 推荐场景配置参考

| 使用场景 | 加速模式 | L1 内存 | L2 SSD 分配 | 块大小 | 延迟写入 |
| --- | --- | --- | --- | --- | --- |
| **局域网 NAS / Ollama 模型** | 指定文件夹（`\\NAS\share` → `X:`） | `0 MB`（零内存占用） | 共享池自动分配（或 70读/30写） | `64 KB` | 按需开启（`Intelligent` · `10s`） |
| **机械盘游戏原盘加速** | 原盘符原位接管（如 `F:`） | `256 ~ 512 MB` | 共享池自动分配（或 80读/20写） | `64 KB` | 默认关闭（有 UPS 可开 `10s`） |
| **高频素材拷贝 / 剪辑盘** | 原盘接管或文件夹挂载 | `256 MB` | `50% 读 / 50% 写` | `32 KB` | `Buffer` · `15s` |

*(以上 3 套配置均已内置在「新建缓存任务」顶部的**快捷场景预设**中，一键即可填充。)*

---

## 项目架构

```text
TurboCache
├── crates/
│   ├── turbocache-core/        # Rust 核心缓存引擎（SLRU+LFU、L1/L2、Defer-Write、预读、Dirty WAL、二进制索引）
│   ├── turbocache-service/     # 鉴权本地服务 + WinFsp 2.1 动态 FFI + 原盘接管/身份绑定 + 共享 L2 自动调度 + 跑分引擎
│   │   ├── src/state/          # 共享 L2 存储池后台按需借用/回收与持久化状态管理
│   │   ├── src/winfsp/         # 模块化文件系统层（ffi / cross_session / slots / callbacks）
│   │   └── src/benchmark/      # 真实挂载任务直通 vs 加速多套件跑分与延迟统计引擎
│   └── turbocache-cli/         # 命令行管理工具（turbocache-cli.exe）
├── ui/
│   └── TurboCache.Wpf/         # C# WPF (.NET Framework 4.8) 单文件原生桌面端（内嵌引擎 exe 与 UAC 清单）
├── scripts/
│   ├── build-all.ps1           # 一键编译 Rust + 单测 + 打包根目录单文件 TurboCache.exe
│   └── run-app.ps1             # 开发模式快速启动脚本
└── .github/workflows/
    └── release.yml             # 打 v* 标签自动构建、清理旧 Release 并发布新版本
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
