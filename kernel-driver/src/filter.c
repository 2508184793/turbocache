#include "filter.h"

static VOID TcCompleteRead(WDFREQUEST Request, WDFIOTARGET Target,
    PWDF_REQUEST_COMPLETION_PARAMS Params, WDFCONTEXT Opaque)
{
    PTC_FILTER_CONTEXT volume = Opaque;
    PTC_REQUEST_CONTEXT read = TcGetRequestContext(Request);
    SIZE_T transferred = Params->IoStatus.Information;
    PVOID buffer = NULL;
    BOOLEAN bufferValid = FALSE;

    UNREFERENCED_PARAMETER(Target);

    if (NT_SUCCESS(Params->IoStatus.Status) && transferred != 0 && transferred <= read->Length) {
        bufferValid = read->CanFill && NT_SUCCESS(
            WdfRequestRetrieveOutputBuffer(Request, transferred, &buffer, NULL));

        WdfSpinLockAcquire(volume->Lock);
        volume->ReadBytes += transferred;
        ++volume->ReadOps;
        if (bufferValid && volume->PendingMutations == 0 && read->Generation == volume->Generation) {
            TcCacheFill(volume->Cache, read->Offset, buffer, transferred);
            TcBrokerCapture(volume, read->Offset, buffer, (ULONG)transferred);
        }
        WdfSpinLockRelease(volume->Lock);
    }
    WdfRequestCompleteWithInformation(Request, Params->IoStatus.Status, transferred);
}

VOID TcForwardRead(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request)
{
    WdfRequestFormatRequestUsingCurrentType(Request);
    WdfRequestSetCompletionRoutine(Request, TcCompleteRead, Volume);
    if (!WdfRequestSend(Request, Volume->LowerTarget, WDF_NO_SEND_OPTIONS)) {
        WdfRequestComplete(Request, WdfRequestGetStatus(Request));
    }
}

VOID TcEvtIoRead(WDFQUEUE Queue, WDFREQUEST Request, size_t Length)
{
    PTC_FILTER_CONTEXT volume = TcGetFilterContext(WdfIoQueueGetDevice(Queue));
    PTC_REQUEST_CONTEXT read = TcGetRequestContext(Request);
    WDF_REQUEST_PARAMETERS params;
    PVOID buffer = NULL;
    BOOLEAN mapped = FALSE;
    BOOLEAN hit = FALSE;
    BOOLEAN brokerRead = FALSE;

    WDF_REQUEST_PARAMETERS_INIT(&params);
    WdfRequestGetParameters(Request, &params);
    read->Offset = params.Parameters.Read.DeviceOffset;
    read->Length = Length;
    if (Length != 0 && Length <= TC_BROKER_MAX_BYTES) {
        mapped = NT_SUCCESS(WdfRequestRetrieveOutputBuffer(Request, Length, &buffer, NULL));
    }

    WdfSpinLockAcquire(volume->Lock);
    read->Generation = volume->Generation;
    read->CanFill = mapped && volume->PendingMutations == 0 &&
        (volume->Cache != NULL || TcBrokerReady(volume));
    if (read->CanFill) {
        hit = TcCacheRead(volume->Cache, read->Offset, buffer, Length);
        if (hit) {
            volume->ReadBytes += Length;
            volume->HitBytes += Length;
            ++volume->ReadOps;
        } else {
            brokerRead = TcBrokerReserveRead(volume, Request, read->Offset, (ULONG)Length);
        }
    }
    WdfSpinLockRelease(volume->Lock);

    if (hit) {
        WdfRequestCompleteWithInformation(Request, STATUS_SUCCESS, Length);
        return;
    }
    if (brokerRead) {
        WdfWorkItemEnqueue(volume->BrokerWork);
        return;
    }
    TcForwardRead(volume, Request);
}

static VOID TcFinishMutation(PTC_FILTER_CONTEXT Volume, SIZE_T Written)
{
    WdfSpinLockAcquire(Volume->Lock);
    Volume->WriteBytes += Written;
    if (Written != 0) {
        ++Volume->WriteOps;
    }
    --Volume->PendingMutations;
    WdfSpinLockRelease(Volume->Lock);
}

static VOID TcCompleteMutation(WDFREQUEST Request, WDFIOTARGET Target,
    PWDF_REQUEST_COMPLETION_PARAMS Params, WDFCONTEXT Opaque)
{
    const PTC_REQUEST_CONTEXT request = TcGetRequestContext(Request);
    SIZE_T written = request->IsWrite && NT_SUCCESS(Params->IoStatus.Status)
        ? Params->IoStatus.Information : 0;

    UNREFERENCED_PARAMETER(Target);
    TcFinishMutation(Opaque, written);
    WdfRequestCompleteWithInformation(Request, Params->IoStatus.Status, Params->IoStatus.Information);
}

static VOID TcForwardMutation(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request, BOOLEAN IsWrite)
{
    TcGetRequestContext(Request)->IsWrite = IsWrite;
    WdfSpinLockAcquire(Volume->Lock);
    ++Volume->PendingMutations;
    ++Volume->Generation;
    TcCacheInvalidate(Volume->Cache);
    TcBrokerInvalidate(Volume);
    WdfSpinLockRelease(Volume->Lock);

    WdfRequestFormatRequestUsingCurrentType(Request);
    WdfRequestSetCompletionRoutine(Request, TcCompleteMutation, Volume);
    if (!WdfRequestSend(Request, Volume->LowerTarget, WDF_NO_SEND_OPTIONS)) {
        TcFinishMutation(Volume, 0);
        WdfRequestComplete(Request, WdfRequestGetStatus(Request));
    }
}

VOID TcEvtIoWrite(WDFQUEUE Queue, WDFREQUEST Request, size_t Length)
{
    UNREFERENCED_PARAMETER(Length);
    TcForwardMutation(TcGetFilterContext(WdfIoQueueGetDevice(Queue)), Request, TRUE);
}

VOID TcEvtIoInternalDeviceControl(WDFQUEUE Queue, WDFREQUEST Request, size_t Out, size_t In, ULONG Code)
{
    UNREFERENCED_PARAMETER(Out);
    UNREFERENCED_PARAMETER(In);
    UNREFERENCED_PARAMETER(Code);
    TcForwardMutation(TcGetFilterContext(WdfIoQueueGetDevice(Queue)), Request, FALSE);
}

VOID TcEvtIoDeviceControl(WDFQUEUE Queue, WDFREQUEST Request, size_t Out, size_t In, ULONG Code)
{
    PTC_FILTER_CONTEXT volume = TcGetFilterContext(WdfIoQueueGetDevice(Queue));
    NTSTATUS status;
    SIZE_T bytes = 0;

    UNREFERENCED_PARAMETER(Out);
    UNREFERENCED_PARAMETER(In);

    if (Code == IOCTL_TC_QUERY_VOLUME) {
        PTC_VOLUME_INFO info;
        status = WdfRequestRetrieveOutputBuffer(Request, sizeof(*info), (PVOID *)&info, NULL);
        if (NT_SUCCESS(status)) {
            RtlZeroMemory(info, sizeof(*info));
            info->Version = TC_PROTOCOL_VERSION;
            info->StructBytes = sizeof(*info);
            info->Capabilities = TC_CAP_VOLUME_STATS | TC_CAP_RAM_READ_CACHE;
            if (volume->Broker) {
                info->Capabilities |= TC_CAP_SSD_BROKER;
            }
            WdfSpinLockAcquire(volume->Lock);
            info->ReadBytes = volume->ReadBytes;
            info->HitBytes = volume->HitBytes;
            info->WriteBytes = volume->WriteBytes;
            info->L2FillBytes = volume->L2FillBytes;
            info->L2HitBytes = volume->L2HitBytes;
            info->L2LookupTimeouts = volume->L2LookupTimeouts;
            info->Generation = volume->Generation;
            info->ReadOps = volume->ReadOps;
            info->WriteOps = volume->WriteOps;
            info->L2HitOps = volume->L2HitOps;
            TcCacheDescribe(volume->Cache, info);
            WdfSpinLockRelease(volume->Lock);
            bytes = sizeof(*info);
        }
    } else if (Code == IOCTL_TC_SET_READ_CACHE) {
        PTC_READ_CACHE_CONFIG input;
        PTC_CACHE cache;
        status = WdfRequestRetrieveInputBuffer(Request, sizeof(*input), (PVOID *)&input, NULL);
        if (NT_SUCCESS(status)) {
            status = TcAllocateCache(input, &cache);
            if (NT_SUCCESS(status)) {
                WdfSpinLockAcquire(volume->Lock);
                if (cache && TcBrokerReady(volume)) {
                    status = STATUS_DEVICE_BUSY;
                } else {
                    PTC_CACHE old = volume->Cache;
                    volume->Cache = cache;
                    cache = old;
                    ++volume->Generation;
                    TcBrokerInvalidate(volume);
                }
                WdfSpinLockRelease(volume->Lock);
                TcFreeCache(cache);
            }
        }
    } else if (Code == IOCTL_TC_BROKER_ATTACH || Code == IOCTL_TC_BROKER_POLL ||
        Code == IOCTL_TC_BROKER_REPLY || Code == IOCTL_TC_BROKER_DETACH) {
        status = TcBrokerControl(volume, Request, Code, &bytes);
    } else {
        TcForwardMutation(volume, Request, FALSE);
        return;
    }
    WdfRequestCompleteWithInformation(Request, status, bytes);
}

NTSTATUS TcEvtD0Exit(WDFDEVICE Device, WDF_POWER_DEVICE_STATE TargetState)
{
    PTC_FILTER_CONTEXT volume = TcGetFilterContext(Device);
    UNREFERENCED_PARAMETER(TargetState);
    WdfSpinLockAcquire(volume->Lock);
    ++volume->Generation;
    TcCacheInvalidate(volume->Cache);
    TcBrokerInvalidate(volume);
    WdfSpinLockRelease(volume->Lock);
    if (volume->BrokerWork) {
        WdfWorkItemFlush(volume->BrokerWork);
    }
    return STATUS_SUCCESS;
}

VOID TcEvtDeviceCleanup(WDFOBJECT Device)
{
    PTC_FILTER_CONTEXT volume = TcGetFilterContext(Device);
    TcFreeCache(volume->Cache);
    volume->Cache = NULL;
    TcBrokerFree(volume);
}
