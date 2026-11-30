#include "../include/turbocache_ioctl.h"
#include <ntddstor.h>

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

BOOLEAN  TcCacheTryRead(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, PVOID Buffer, SIZE_T Length);
VOID     TcCacheOnReadComplete(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, PVOID Buffer, SIZE_T Length);
BOOLEAN  TcCacheTryDeferWrite(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, PVOID Buffer, SIZE_T Length);
VOID     TcCacheInvalidateRange(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, UINT64 Length);
NTSTATUS TcCacheFlushAll(_Inout_ PTC_FILTER_CONTEXT Ctx);

static VOID TcForwardAndForget(_In_ WDFREQUEST Request, _In_ WDFIOTARGET Target)
{
    WDF_REQUEST_SEND_OPTIONS opts;
    WDF_REQUEST_SEND_OPTIONS_INIT(&opts, WDF_REQUEST_SEND_OPTION_SEND_AND_FORGET);
    if (!WdfRequestSend(Request, Target, &opts)) {
        WdfRequestComplete(Request, WdfRequestGetStatus(Request));
    }
}

static VOID TcReadCompletionRoutine(
    _In_ WDFREQUEST                     Request,
    _In_ WDFIOTARGET                    Target,
    _In_ PWDF_REQUEST_COMPLETION_PARAMS Params,
    _In_ WDFCONTEXT                     Context
)
{
    UNREFERENCED_PARAMETER(Target);
    PTC_FILTER_CONTEXT ctx = (PTC_FILTER_CONTEXT)Context;

    if (NT_SUCCESS(Params->IoStatus.Status) && Params->IoStatus.Information > 0) {
        WDF_REQUEST_PARAMETERS reqParams;
        PVOID outBuf = NULL;
        SIZE_T bufLen = 0;

        WDF_REQUEST_PARAMETERS_INIT(&reqParams);
        WdfRequestGetParameters(Request, &reqParams);

        if (NT_SUCCESS(WdfRequestRetrieveOutputBuffer(Request, 1, &outBuf, &bufLen))) {
            TcCacheOnReadComplete(
                ctx,
                (UINT64)reqParams.Parameters.Read.DeviceOffset,
                outBuf,
                (SIZE_T)Params->IoStatus.Information
            );
        }
    }

    WdfRequestComplete(Request, Params->IoStatus.Status);
}

VOID TcEvtIoRead(
    _In_ WDFQUEUE   Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t     Length
)
{
    WDFDEVICE device = WdfIoQueueGetDevice(Queue);
    PTC_FILTER_CONTEXT ctx = TcGetFilterContext(device);
    WDF_REQUEST_PARAMETERS params;
    PVOID outBuf = NULL;
    SIZE_T outLen = 0;

    if (!ctx->Enabled || ctx->Paused || Length == 0) {
        TcForwardAndForget(Request, ctx->LowerTarget);
        return;
    }

    WDF_REQUEST_PARAMETERS_INIT(&params);
    WdfRequestGetParameters(Request, &params);
    InterlockedExchangeAdd64((LONG64*)&ctx->Stats.TotalReadBytes, (LONG64)Length);

    // 1. 尝试直接从内核 L1 缓存命中返回（零磁盘 I/O！）
    if (NT_SUCCESS(WdfRequestRetrieveOutputBuffer(Request, Length, &outBuf, &outLen))) {
        if (TcCacheTryRead(ctx, (UINT64)params.Parameters.Read.DeviceOffset, outBuf, Length)) {
            InterlockedExchangeAdd64((LONG64*)&ctx->Stats.CachedReadBytes, (LONG64)Length);
            WdfRequestCompleteWithInformation(Request, STATUS_SUCCESS, Length);
            return;
        }
    }

    // 2. 未命中：向下层卷驱动转发，并在完成回调中将读回的热数据填充进 L1
    WdfRequestFormatRequestUsingCurrentType(Request);
    WdfRequestSetCompletionRoutine(Request, TcReadCompletionRoutine, ctx);
    if (!WdfRequestSend(Request, ctx->LowerTarget, WDF_NO_SEND_OPTIONS)) {
        WdfRequestComplete(Request, WdfRequestGetStatus(Request));
    }
}

VOID TcEvtIoWrite(
    _In_ WDFQUEUE   Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t     Length
)
{
    WDFDEVICE device = WdfIoQueueGetDevice(Queue);
    PTC_FILTER_CONTEXT ctx = TcGetFilterContext(device);
    WDF_REQUEST_PARAMETERS params;
    PVOID inBuf = NULL;
    SIZE_T inLen = 0;

    if (!ctx->Enabled || ctx->Paused || Length == 0) {
        TcForwardAndForget(Request, ctx->LowerTarget);
        return;
    }

    WDF_REQUEST_PARAMETERS_INIT(&params);
    WdfRequestGetParameters(Request, &params);
    InterlockedExchangeAdd64((LONG64*)&ctx->Stats.TotalWriteBytes, (LONG64)Length);

    if (NT_SUCCESS(WdfRequestRetrieveInputBuffer(Request, Length, &inBuf, &inLen))) {
        UINT64 offset = (UINT64)params.Parameters.Write.DeviceOffset;

        // 若启用延迟写入（Write-Back），落入 L1 脏块池后立即向 NTFS 返回成功
        if (ctx->Config.DeferWriteEnabled && ctx->Config.Strategy != TcStrategyReadOnly) {
            if (TcCacheTryDeferWrite(ctx, offset, inBuf, Length)) {
                InterlockedExchangeAdd64((LONG64*)&ctx->Stats.DeferredWriteBytes, (LONG64)Length);
                WdfRequestCompleteWithInformation(Request, STATUS_SUCCESS, Length);
                return;
            }
        }

        // Write-Through 或缓存满兜底：先失效重叠缓存块再转发物理盘，防止脏读
        TcCacheInvalidateRange(ctx, offset, (UINT64)Length);
    }

    TcForwardAndForget(Request, ctx->LowerTarget);
}

VOID TcEvtIoDeviceControl(
    _In_ WDFQUEUE   Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t     OutputBufferLength,
    _In_ size_t     InputBufferLength,
    _In_ ULONG      IoControlCode
)
{
    UNREFERENCED_PARAMETER(OutputBufferLength);
    UNREFERENCED_PARAMETER(InputBufferLength);

    WDFDEVICE device = WdfIoQueueGetDevice(Queue);
    PTC_FILTER_CONTEXT ctx = TcGetFilterContext(device);

    // 拦截 NTFS 发送的 TRIM / UNMAP 指令，同步释放 L1/L2 中已删除文件的脏/干净块
    if (IoControlCode == IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES && ctx->Config.TrimEnabled) {
        PDEVICE_MANAGE_DATA_SET_ATTRIBUTES dsm = NULL;
        SIZE_T len = 0;
        if (NT_SUCCESS(WdfRequestRetrieveInputBuffer(Request, sizeof(DEVICE_MANAGE_DATA_SET_ATTRIBUTES), (PVOID*)&dsm, &len))) {
            if (dsm->Action == DeviceDsmAction_Trim && dsm->DataSetRangesLength > 0) {
                PDEVICE_DATA_SET_RANGE ranges =
                    (PDEVICE_DATA_SET_RANGE)((PUCHAR)dsm + dsm->DataSetRangesOffset);
                ULONG count = dsm->DataSetRangesLength / sizeof(DEVICE_DATA_SET_RANGE);
                for (ULONG i = 0; i < count; i++) {
                    TcCacheInvalidateRange(ctx, (UINT64)ranges[i].StartingOffset, (UINT64)ranges[i].LengthInBytes);
                }
            }
        }
    }

    TcForwardAndForget(Request, ctx->LowerTarget);
}

VOID TcEvtCtrlDeviceControl(
    _In_ WDFQUEUE   Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t     OutputBufferLength,
    _In_ size_t     InputBufferLength,
    _In_ ULONG      IoControlCode
)
{
    UNREFERENCED_PARAMETER(Queue);
    UNREFERENCED_PARAMETER(OutputBufferLength);
    UNREFERENCED_PARAMETER(InputBufferLength);

    NTSTATUS status = STATUS_SUCCESS;
    SIZE_T info = 0;

    switch (IoControlCode) {
    case IOCTL_TC_CONFIGURE_VOL:
    case IOCTL_TC_FLUSH_VOL:
    case IOCTL_TC_SET_PAUSE:
        // TODO: 接入全局卷链表，按 VolumeLetter 路由配置 / Flush / Pause
        status = STATUS_SUCCESS;
        break;
    case IOCTL_TC_GET_STATS: {
        PTC_VOLUME_STATS outStats = NULL;
        SIZE_T outLen = 0;
        status = WdfRequestRetrieveOutputBuffer(Request, sizeof(TC_VOLUME_STATS), (PVOID*)&outStats, &outLen);
        if (NT_SUCCESS(status)) {
            RtlZeroMemory(outStats, sizeof(TC_VOLUME_STATS));
            info = sizeof(TC_VOLUME_STATS);
        }
        break;
    }
    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }

    WdfRequestCompleteWithInformation(Request, status, info);
}
