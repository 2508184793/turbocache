# TurboCache Windows 内核卷过滤驱动（KMDF / WDF）开发与测试指南

本目录提供与 **PrimoCache（`rxfcv.sys`）同层级架构** 的 Windows 内核态 **Volume Upper Filter Driver** C 语言源码骨架，用于原地透明拦截 Windows 逻辑卷（如 `D:`、`E:`）的块级读写与 TRIM I/O。

> **安全警示**：存储卷过滤驱动运行在 Ring 0（`SERVICE_BOOT_START`），任何未验证的代码错误都可能导致系统蓝屏（BSOD）或文件系统数据损坏。**请务必先在 VMware / Hyper-V 虚拟机中开启快照后再安装测试，切勿直接在主力物理机加载未完整压测的驱动！**

---

## 目录结构

| 文件 | 说明 |
| --- | --- |
| `include/turbocache_ioctl.h` | 用户态服务与内核驱动共享的 IOCTL 控制码与结构体（`\\.\TurboCacheCtrl`） |
| `src/driver.c` | `DriverEntry`、`EvtDeviceAdd`（`WdfFdoInitSetFilter`）、控制设备创建、电源退出 `D0Exit` 安全刷盘 |
| `src/filter.c` | 拦截 `EvtIoRead` / `EvtIoWrite` / `IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES (TRIM)` |
| `src/cache_core.c` | 内核非分页池 L1 块表、自旋锁保护、重复写合并统计与定时刷盘钩子 |
| `inf/TurboCacheDrv.inf` | `Volume` 类（`{71A27CDD-812A-11D0-BEC7-08002BE2092F}`）UpperFilters 注册 INF |

---

## 后续 WDK 编译与虚拟机测试步骤

1. **安装 Windows Driver Kit (WDK)**
   - 在 Visual Studio Installer 中勾选「使用 C++ 的桌面开发」与对应版本的「Spectre 缓解库」。
   - 下载并安装与本机 Windows SDK（当前已检测到 `10.0.22621.0`）匹配的 **WDK 10.0.22621** 及 Visual Studio WDK 扩展。
2. **创建 KMDF 驱动工程编译**
   - 在 VS2022 中新建 `Kernel Mode Driver (KMDF)` 项目，加入 `src/*.c` 与 `include/turbocache_ioctl.h`。
   - 选择 `Release | x64` 编译生成 `TurboCacheDrv.sys` 并自动生成测试签名。
3. **在虚拟机中启用测试签名并安装**
   ```cmd
   bcdedit /set testsigning on
   :: 重启虚拟机后，右键 TurboCacheDrv.inf 选择“安装”，或以管理员执行：
   pnputil /add-driver TurboCacheDrv.inf /install
   ```
4. **与上层控制端联动**
   - `turbocache-service` 启动时会自动检测 `\\.\TurboCacheCtrl`，一旦检测到驱动已加载，WPF 界面左上角的「内核驱动」状态徽章将自动变为绿色「已加载」。
