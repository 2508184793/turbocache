# TurboCache — 仿 PrimoCache 双后端硬盘多级缓存加速系统

TurboCache 是一个对标 **PrimoCache** 架构设计的 Windows 硬盘读写缓存加速系统，采用 **Rust 高性能核心引擎 + C# WPF 原生桌面端 + CLI 工具 + Windows KMDF 内核卷过滤驱动源码骨架** 的双后端设计。

## 与 PrimoCache 功能对照表

| 模块 | 功能点 | 实现状态 |
| --- | --- | --- |
| **多级缓存** | L1 物理内存缓存（支持独立读写空间比例） | ✅ `crates/turbocache-core/src/l1.rs` |
| **多级缓存** | L2 SSD 持久化缓存（含崩溃一致性校验、Gather 收集间隔、TRIM） | ✅ `crates/turbocache-core/src/l2.rs` |
| **淘汰算法** | 自适应 LRU + LFU（两段式 SLRU + 频率衰减，抗大文件顺序扫描冲刷） | ✅ `crates/turbocache-core/src/eviction.rs` |
| **块大小与策略** | 4KB ~ 512KB 可调块粒度；读写 / 仅读 / 仅写策略 | ✅ `crates/turbocache-core/src/config.rs` |
| **延迟写入** | 全部 5 种模式：`Native` / `Intelligent` / `IdleFlush` / `Buffer` / `Average` | ✅ `crates/turbocache-core/src/defer_write.rs` |
| **写入优化** | 重复写覆盖合并（Trimmed Write）、连续块顺序聚合刷盘、写入后释放缓存 | ✅ `crates/turbocache-core/src/engine.rs` |
| **预取与锁定** | 开机/启动自动预取热点（Prefetch Last Cache）、Lock Cache 锁定热块 | ✅ `crates/turbocache-core/src/prefetch.rs` |
| **实时监控** | 命中率、L1/L2 命中拆分、写入削减率、脏块占用、近 60 秒实时曲线 | ✅ `crates/turbocache-service` + `ui/TurboCache.Wpf` |
| **任务控制** | 创建/编辑/删除、暂停/恢复、手动立即刷盘、清空缓存、重置统计 | ✅ REST API + WPF + CLI |
| **命令行工具** | 仿 `rxpcc` 命令行工具 `turbocache.exe` | ✅ `crates/turbocache-cli` |
| **双后端扩展** | WinFsp 动态探测桥接 + Windows KMDF Upper Volume Filter 驱动源码骨架 | ✅ `winfsp_bridge.rs` + `kernel-driver/` |

## 快速编译与启动

```powershell
# 1. 一键编译 Rust 引擎/服务/CLI + C# WPF 桌面端并运行单元测试
.\scripts\build-all.ps1

# 2. 一键启动桌面控制台（自动拉起后台 Rust 核心引擎）
.\scripts\run-app.ps1
```

## 配置 L2 缓存

「原盘符整盘 L2」使用现有盘符，要求兼容的卷过滤驱动和位于另一块物理磁盘的 L2 文件。驱动未接管时保留任务配置并显示原因。WinFsp 挂载适用于单独的文件夹任务。整盘驱动仍处于实验验证阶段。

1. 在「L2 存储管理」选择 SSD 上的文件夹，填写存储容量并创建 `.tcl2` 缓存文件。
2. 新建或编辑缓存任务，启用 L2，选择该存储并填写任务容量。任务容量可小于存储容量，每个缓存文件同一时间分配给一个任务。
3. 只使用 L2 时，把 L1 内存大小设为 `0 MB` 并选择包含读缓存的策略。L2 缓存读取数据，写入直接提交给目标，延迟写入和 L1 预取会自动关闭。

## CLI 常用命令（`turbocache.exe`）

```powershell
turbocache sys                     # 查看本机 RAM、逻辑卷、CPU 忙闲与双后端状态
turbocache ls                      # 查看所有缓存任务与 L2 存储卷
turbocache status task-1           # 查看任务详细性能统计
turbocache workload task-1 1200    # 施加热点+随机读写混合负载
turbocache flush task-1            # 手动立即将脏数据刷回磁盘
turbocache bench 250 16            # 实测“未加速直通 vs TurboCache 加速”对比跑分
```
