# TurboCache 原盘 L2 驱动测试包

适用于可回滚的 Windows 11 x64 测试虚拟机。驱动和目录文件使用随包的自签名测试证书，尚未经过真实卷运行验证或微软发布签名。桌面端的常规使用不会安装这个驱动。

## 测试前

- 先创建虚拟机快照，准备两块独立的虚拟数据磁盘。示例中 F: 是测试源卷，另一块磁盘用来存放 L2。
- 测试环境须已允许加载测试签名驱动。在虚拟机内由管理员信任 driver/TurboCache-Test.cer 作为测试证书。绑定脚本会核对签名和 Windows 的当前策略。
- SHA256SUMS.txt 包含文件的 SHA-256 校验值。

## 测试流程

1. 在虚拟机的管理员 PowerShell 中运行绑定脚本预览结果。核对磁盘号、分区号和设备实例。

       .\Bind-TestVolume.ps1 -Drive F: -Action Preview

2. 使用同一脚本给测试源卷安装并登记过滤器，然后重启虚拟机。

       .\Bind-TestVolume.ps1 -Drive F: -Action Attach

3. 以管理员身份启动包内的 TurboCache.exe，创建「原盘符整盘 L2」任务。源盘选 F:，L2 选另一块虚拟磁盘上的文件。任务状态显示接管后，用验收脚本验证填充和命中。脚本会先清空指定任务的缓存，再对原盘上的同一文件做两次非缓冲读取并核对内容。`task-example` 应换成实际任务 ID。

       .\Test-OriginalVolumeL2.ps1 -TaskId task-example -File 'F:\sample.bin'
4. 结束时可解除卷绑定并重启虚拟机，或者恢复测试前的快照。

       .\Bind-TestVolume.ps1 -Drive F: -Action Detach

脚本使用 Windows 卷接口重新识别目标，只更新这个测试卷实例上的过滤器设置，不写入卷类全局设置，不更改盘符、启动策略或磁盘内容。若接管后无法读取测试卷，请恢复虚拟机快照。
