#include "../include/turbocache_ioctl.h"

#define TC_POOL_TAG 'ChCT'

// 单个被过滤卷的设备上下文
typedef struct _TC_FILTER_CONTEXT {
    WDFDEVICE       Device;
    WDFIOTARGET     LowerTarget;
    WDFSPINLOCK     CacheLock;
    WDFTIMER        DeferFlushTimer;
    BOOLEAN         Enabled;
    BOOLEAN         Paused;
    TC_VOLUME_CONFIG Config;
    TC_VOLUME_STATS  Stats;
    PVOID           L1TableHandle;
} TC_FILTER_CONTEXT, *PTC_FILTER_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(TC_FILTER_CONTEXT, TcGetFilterContext)

// 前置声明（定义在 filter.c / cache_core.c）
EVT_WDF_IO_QUEUE_IO_READ           TcEvtIoRead;
EVT_WDF_IO_QUEUE_IO_WRITE          TcEvtIoWrite;
EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL TcEvtIoDeviceControl;
EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL TcEvtCtrlDeviceControl;
EVT_WDF_TIMER                      TcEvtDeferFlushTimer;
EVT_WDF_DEVICE_D0_EXIT             TcEvtDeviceD0Exit;

NTSTATUS TcCacheInit(_Inout_ PTC_FILTER_CONTEXT Ctx);
VOID     TcCacheDestroy(_Inout_ PTC_FILTER_CONTEXT Ctx);
NTSTATUS TcCacheFlushAll(_Inout_ PTC_FILTER_CONTEXT Ctx);

static WDFDEVICE g_ControlDevice = NULL;

static NTSTATUS TcCreateControlDevice(_In_ WDFDRIVER Driver)
{
    NTSTATUS status;
    PWDFDEVICE_INIT devInit;
    WDF_IO_QUEUE_CONFIG queueConfig;
    DECLARE_CONST_UNICODE_STRING(ntName, TC_DEVICE_NAME);
    DECLARE_CONST_UNICODE_STRING(dosName, TC_DOS_DEVICE_NAME);

    devInit = WdfControlDeviceInitAllocate(Driver, &SDDL_DEVOBJ_SYS_ALL_ADM_ALL);
    if (!devInit) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    status = WdfDeviceInitAssignName(devInit, &ntName);
    if (!NT_SUCCESS(status)) {
        WdfDeviceInitFree(devInit);
        return status;
    }

    status = WdfDeviceCreate(&devInit, WDF_NO_OBJECT_ATTRIBUTES, &g_ControlDevice);
    if (!NT_SUCCESS(status)) {
        WdfDeviceInitFree(devInit);
        return status;
    }

    status = WdfDeviceCreateSymbolicLink(g_ControlDevice, &dosName);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queueConfig, WdfIoQueueDispatchSequential);
    queueConfig.EvtIoDeviceControl = TcEvtCtrlDeviceControl;
    status = WdfIoQueueCreate(g_ControlDevice, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, NULL);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WdfControlFinishInitializing(g_ControlDevice);
    return STATUS_SUCCESS;
}

NTSTATUS TcEvtDeviceAdd(
    _In_    WDFDRIVER       Driver,
    _Inout_ PWDFDEVICE_INIT DeviceInit
)
{
    UNREFERENCED_PARAMETER(Driver);

    NTSTATUS status;
    WDFDEVICE device;
    WDF_OBJECT_ATTRIBUTES attrs;
    WDF_PNPPOWER_EVENT_CALLBACKS pnpCallbacks;
    WDF_IO_QUEUE_CONFIG queueConfig;
    WDF_TIMER_CONFIG timerConfig;
    WDF_OBJECT_ATTRIBUTES timerAttrs;
    PTC_FILTER_CONTEXT ctx;

    // 关键：声明为卷上层过滤驱动（Upper Volume Filter），透明挂载于文件系统与卷管理器之间
    WdfFdoInitSetFilter(DeviceInit);

    // 注册电源退出回调：睡眠/休眠/关机前必须强制将脏数据刷盘！
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnpCallbacks);
    pnpCallbacks.EvtDeviceD0Exit = TcEvtDeviceD0Exit;
    WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnpCallbacks);

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attrs, TC_FILTER_CONTEXT);
    status = WdfDeviceCreate(&DeviceInit, &attrs, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    ctx = TcGetFilterContext(device);
    RtlZeroMemory(ctx, sizeof(TC_FILTER_CONTEXT));
    ctx->Device = device;
    ctx->LowerTarget = WdfDeviceGetIoTarget(device);
    ctx->Config.BlockSizeBytes = 16 * 1024;
    ctx->Config.DeferLatencySecs = 10;

    status = WdfSpinLockCreate(WDF_NO_OBJECT_ATTRIBUTES, &ctx->CacheLock);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = TcCacheInit(ctx);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // 并行 I/O 队列：不阻塞多核并发卷读写
    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queueConfig, WdfIoQueueDispatchParallel);
    queueConfig.EvtIoRead = TcEvtIoRead;
    queueConfig.EvtIoWrite = TcEvtIoWrite;
    queueConfig.EvtIoDeviceControl = TcEvtIoDeviceControl;
    status = WdfIoQueueCreate(device, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, NULL);
    if (!NT_SUCCESS(status)) {
        TcCacheDestroy(ctx);
        return status;
    }

    // 周期 1 秒的延迟写入调度定时器
    WDF_TIMER_CONFIG_INIT_PERIODIC(&timerConfig, TcEvtDeferFlushTimer, 1000);
    WDF_OBJECT_ATTRIBUTES_INIT(&timerAttrs);
    timerAttrs.ParentObject = device;
    status = WdfTimerCreate(&timerConfig, &timerAttrs, &ctx->DeferFlushTimer);
    if (NT_SUCCESS(status)) {
        WdfTimerStart(ctx->DeferFlushTimer, WDF_REL_TIMEOUT_IN_MS(1000));
    }

    return STATUS_SUCCESS;
}

NTSTATUS TcEvtDeviceD0Exit(
    _In_ WDFDEVICE              Device,
    _In_ WDF_POWER_DEVICE_STATE TargetState
)
{
    UNREFERENCED_PARAMETER(TargetState);
    PTC_FILTER_CONTEXT ctx = TcGetFilterContext(Device);
    if (ctx && ctx->Enabled) {
        TcCacheFlushAll(ctx);
    }
    return STATUS_SUCCESS;
}

NTSTATUS DriverEntry(
    _In_ PDRIVER_OBJECT  DriverObject,
    _In_ PUNICODE_STRING RegistryPath
)
{
    NTSTATUS status;
    WDF_DRIVER_CONFIG config;
    WDFDRIVER driver;

    WDF_DRIVER_CONFIG_INIT(&config, TcEvtDeviceAdd);
    status = WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &config, &driver);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = TcCreateControlDevice(driver);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    return STATUS_SUCCESS;
}
