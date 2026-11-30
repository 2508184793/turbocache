#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define WIN32_NO_STATUS
#include "../include/turbocache_ioctl.h"
#undef WIN32_NO_STATUS
#include <ntstatus.h>

#define NT_SUCCESS(status) ((NTSTATUS)(status) >= 0)
#define POOL_FLAG_NON_PAGED 0
#define IO_NO_INCREMENT 0
#define NotificationEvent 0
#define Executive 0
#define KernelMode 0

typedef struct HostRequest {
    void *Input;
    size_t InputSize;
    void *Output;
    size_t OutputSize;
    ULONG Pid;
    NTSTATUS Status;
    size_t Transferred;
    BOOL Forwarded;
} *WDFREQUEST;

typedef struct _TC_BROKER *PTC_BROKER;
typedef void *PTC_CACHE;
typedef BOOL KEVENT;
typedef struct HostVolume {
    void *Lock;
    PTC_BROKER Broker;
    struct HostVolume *BrokerWork;
    PTC_CACHE Cache;
    UINT64 Generation;
    ULONG PendingMutations;
    UINT64 ReadBytes;
    UINT64 HitBytes;
    UINT64 L2FillBytes;
    UINT64 L2HitBytes;
    UINT64 L2LookupTimeouts;
    UINT64 ReadOps;
    UINT64 L2HitOps;
} *PTC_FILTER_CONTEXT, *WDFWORKITEM, *WDFDEVICE;
typedef void EVT_WDF_WORKITEM(WDFWORKITEM);
typedef struct { WDFDEVICE ParentObject; } WDF_OBJECT_ATTRIBUTES;
typedef struct { EVT_WDF_WORKITEM *Work; BOOL AutomaticSerialization; } WDF_WORKITEM_CONFIG;

#define WDF_OBJECT_ATTRIBUTES_INIT(attr) memset((attr), 0, sizeof(*(attr)))
#define WDF_WORKITEM_CONFIG_INIT(config, callback) ((config)->Work = (callback))
#define TcGetFilterContext(device) (device)
#define WdfWorkItemGetParentObject(work) (work)
#define WdfSpinLockAcquire(lock) ((void)(lock))
#define WdfSpinLockRelease(lock) ((void)(lock))
#define KeInitializeEvent(event, kind, state) ((void)(kind), *(event) = (state))
#define KeClearEvent(event) (*(event) = FALSE)
#define KeSetEvent(event, priority, wait) ((void)(priority), (void)(wait), *(event) = TRUE)
#define WdfRequestGetRequestorProcessId(request) ((request)->Pid)
#define WdfRequestIsCanceled(request) ((void)(request), FALSE)

static UINT64 clockTicks;

static UINT64 KeQueryInterruptTime(void) { return clockTicks; }

static NTSTATUS KeWaitForSingleObject(KEVENT *event, int reason, int mode, BOOL alert, LARGE_INTEGER *timeout)
{
    (void)reason;
    (void)mode;
    (void)alert;
    assert(timeout->QuadPart < 0);
    return *event ? STATUS_SUCCESS : STATUS_TIMEOUT;
}

static void *ExAllocatePool2(int flags, size_t bytes, ULONG tag)
{
    (void)flags;
    (void)tag;
    return calloc(1, bytes);
}

static void ExFreePoolWithTag(void *data, ULONG tag)
{
    (void)tag;
    free(data);
}

static NTSTATUS WdfWorkItemCreate(WDF_WORKITEM_CONFIG *config, WDF_OBJECT_ATTRIBUTES *attr, WDFWORKITEM *work)
{
    assert(config->Work && !config->AutomaticSerialization);
    *work = attr->ParentObject;
    return STATUS_SUCCESS;
}

static NTSTATUS WdfRequestRetrieveInputBuffer(WDFREQUEST request, size_t min, void **out, size_t *len)
{
    if (request->InputSize < min) {
        return STATUS_BUFFER_TOO_SMALL;
    }
    *out = request->Input;
    if (len) {
        *len = request->InputSize;
    }
    return STATUS_SUCCESS;
}

static NTSTATUS WdfRequestRetrieveOutputBuffer(WDFREQUEST request, size_t min, void **out, size_t *len)
{
    if (request->OutputSize < min) {
        return STATUS_BUFFER_TOO_SMALL;
    }
    *out = request->Output;
    if (len) {
        *len = request->OutputSize;
    }
    return STATUS_SUCCESS;
}

static void WdfRequestCompleteWithInformation(WDFREQUEST request, NTSTATUS status, size_t transferred)
{
    request->Status = status;
    request->Transferred = transferred;
}

static void WdfRequestComplete(WDFREQUEST request, NTSTATUS status)
{
    WdfRequestCompleteWithInformation(request, status, 0);
}

static void TcForwardRead(PTC_FILTER_CONTEXT volume, WDFREQUEST request)
{
    (void)volume;
    request->Forwarded = TRUE;
}

static void TcFreeCache(PTC_CACHE cache) { (void)cache; }
VOID TcBrokerFree(PTC_FILTER_CONTEXT Volume);

#define TC_BROKER_HOST_TEST
#include "../src/broker.c"

static NTSTATUS control(PTC_FILTER_CONTEXT volume, ULONG code, void *input, size_t inBytes,
    void *output, size_t outBytes, ULONG pid, size_t *transferred)
{
    struct HostRequest request = {0};
    request.Input = input;
    request.InputSize = inBytes;
    request.Output = output;
    request.OutputSize = outBytes;
    request.Pid = pid;
    *transferred = 0;
    return TcBrokerControl(volume, &request, code, transferred);
}

static void capture_and_ack(PTC_FILTER_CONTEXT volume, TC_BROKER_SESSION *session,
    PTC_BROKER_PACKET packet, const void *input, ULONG length)
{
    size_t bytes;
    TcBrokerCapture(volume, 4096, input, length);
    assert(control(volume, IOCTL_TC_BROKER_POLL, session, sizeof(*session), packet, sizeof(*packet), 19, &bytes) == STATUS_SUCCESS);
    assert(bytes == sizeof(packet->Header) + length);
    assert(packet->Header.Kind == TC_BROKER_FILL && !memcmp(packet->Data, input, length));
    packet->Header.Result = TC_BROKER_OK;
    assert(control(volume, IOCTL_TC_BROKER_REPLY, &packet->Header, sizeof(packet->Header), NULL, 0, 19, &bytes) == STATUS_SUCCESS);
}

int main(void)
{
    struct HostVolume volume = {0};
    struct HostRequest read = {0};
    TC_BROKER_SESSION version = { TC_PROTOCOL_VERSION, 0, 0 };
    TC_BROKER_SESSION session = {0};
    PTC_BROKER_PACKET packet = calloc(1, sizeof(*packet));
    UCHAR payload[4096], output[4096];
    size_t bytes;

    volume.Generation = 1;
    assert(packet && TcBrokerInit(&volume, &volume) == STATUS_SUCCESS);
    assert(control(&volume, IOCTL_TC_BROKER_ATTACH, &version, sizeof(version), &session, sizeof(session), 19, &bytes) == STATUS_SUCCESS);
    assert(bytes == sizeof(session) && session.Session != 0);
    assert(control(&volume, IOCTL_TC_BROKER_POLL, &session, sizeof(session), packet, sizeof(*packet), 20, &bytes) == STATUS_ACCESS_DENIED);

    read.Output = output;
    read.OutputSize = sizeof(output);
    memset(payload, 0x5a, sizeof(payload));
    assert(!TcBrokerReserveRead(&volume, &read, 4096, sizeof(payload)));
    capture_and_ack(&volume, &session, packet, payload, sizeof(payload));
    assert(TcBrokerReserveRead(&volume, &read, 4096, sizeof(payload)));
    assert(control(&volume, IOCTL_TC_BROKER_POLL, &session, sizeof(session), packet, sizeof(*packet), 19, &bytes) == STATUS_SUCCESS);
    assert(packet->Header.Kind == TC_BROKER_LOOKUP && bytes == sizeof(packet->Header));
    packet->Header.Result = TC_BROKER_OK;
    memcpy(packet->Data, payload, sizeof(payload));
    assert(control(&volume, IOCTL_TC_BROKER_REPLY, packet, sizeof(packet->Header) + sizeof(payload), NULL, 0, 19, &bytes) == STATUS_SUCCESS);
    TcBrokerWork(volume.BrokerWork);
    assert(!read.Forwarded && read.Transferred == sizeof(payload));
    assert(volume.HitBytes == sizeof(payload) && !memcmp(output, payload, sizeof(payload)));
    assert(volume.L2FillBytes == sizeof(payload) && volume.L2HitBytes == sizeof(payload));

    assert(TcBrokerReserveRead(&volume, &read, 4096, sizeof(payload)));
    assert(control(&volume, IOCTL_TC_BROKER_POLL, &session, sizeof(session), packet, sizeof(*packet), 19, &bytes) == STATUS_SUCCESS);
    ++volume.Generation;
    TcBrokerInvalidate(&volume);
    packet->Header.Result = TC_BROKER_OK;
    assert(control(&volume, IOCTL_TC_BROKER_REPLY, packet, sizeof(packet->Header) + sizeof(payload), NULL, 0, 19, &bytes) == STATUS_SUCCESS);
    TcBrokerWork(volume.BrokerWork);
    assert(read.Forwarded && volume.HitBytes == sizeof(payload));
    assert(!TcBrokerReserveRead(&volume, &read, 4096, sizeof(payload)));

    capture_and_ack(&volume, &session, packet, payload, sizeof(payload));
    assert(TcBrokerReserveRead(&volume, &read, 4096, sizeof(payload)));
    read.Forwarded = FALSE;
    TcBrokerWork(volume.BrokerWork);
    assert(read.Forwarded && !TcBrokerReserveRead(&volume, &read, 4096, sizeof(payload)));
    assert(volume.L2LookupTimeouts == 1);
    clockTicks += TC_HEARTBEAT_TICKS + 1;
    assert(!TcBrokerReady(&volume));
    TcBrokerFree(&volume);
    free(packet);
    puts("Kernel broker model: cold capture, reply, write invalidation, timeout, and ownership passed.");
    return 0;
}
