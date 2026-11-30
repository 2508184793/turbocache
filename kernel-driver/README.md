# TurboCache 原盘符缓存驱动

此目录包含 x64 KMDF 卷过滤驱动原型。实验 SSD L2 使用现有原盘符，由内核按卷拦截读请求，在用户态将被读取的完整块存入另一块物理盘上的 `.tcl2` 文件。命中时，驱动校验请求编号、代次和返回长度后使用缓存数据。写入和存储控制请求直通原盘并使缓存失效。缓存默认关闭。

后台服务失联、数据未命中或回复超时，读请求会转发到原卷。当前原型等待回复的上限为 30 毫秒，按卷只允许一个待回复的命中查询和一个待读取的填充消息，每条消息最多 256 KiB。后端以 4 KiB 完整块填充缓存。每次进程重启使用新的缓存文件。

## 构建

将 WDK x64 解包到独立目录后，把其 `c` 子目录传给 `-KitRoot`，把 MSVC 的 `bin/Hostx64/x64` 传给 `-CompilerBin`。如需补充 SDK 头文件，`-SdkInclude` 接受 SDK 的版本化 Include 目录。

```powershell
.\kernel-driver\build-prototype.ps1 -KitRoot 'D:\wdk\c' -CompilerBin 'D:\msvc\bin\Hostx64\x64' -SdkInclude 'D:\sdk\Include\10.0.26100.0'
```

脚本在 `target/windows-driver` 生成未签名的 `TurboCacheDrv.sys`。现有 INF 不写入卷类的全局过滤器配置，正常桌面安装包不包含该原型。运行验证需要在可回滚的 Windows 测试机上将过滤器绑定到独立测试卷，验证原盘符读取、写入后重读、休眠恢复和卸载。

## 隔离环境联调

过滤器已挂接到独立测试卷后，可以以管理员身份启动桌面端，选择「原盘符整盘 L2」，绑定另一块物理磁盘上的已登记 L2 存储。原盘任务保持用户原来的盘符。桌面端会显示接管状态、实际卷读取量、L2 填充和命中量。后台重启或清空缓存时会重新开始采集，避免复用过滤器离线期间留下的旧数据。

过滤器已挂接到独立测试卷后，可以运行实验后台。下例的 `F:` 是测试源卷，`S:` 是另一块磁盘，缓存路径必须是新文件。

```powershell
cargo build --release --locked -p turbocache-service
.\target\release\turbocache-service.exe --native-l2-broker F: 'S:\tc-probe.tcl2' 128
```

正常启动的后台提供只读诊断接口 `GET /api/driver/volumes/F`，包括 `l2_fill_bytes`、`l2_hit_bytes` 和 `l2_lookup_timeouts`。验收时需要区分 Windows 自身的文件缓存命中与到达卷过滤器的读取。现阶段已通过用户态磁盘文件测试和驱动消息模型测试，真实挂卷还需验证。
