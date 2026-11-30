#ifndef TC_BROKER_HOST_TEST
#include "filter.h"
#endif

#define TC_BROKER_TAG 'bCCT'
#define TC_HINT_COUNT 256
#define TC_HEARTBEAT_TICKS (500u * 10000u)
#define TC_LOOKUP_TICKS (30u * 10000u)

typedef struct _TC_BROKER_HINT {
    UINT64 Generation;
    UINT64 Offset;
    ULONG Length;
} TC_BROKER_HINT;

struct _TC_BROKER {
    ULONG OwnerPid;
    UINT64 Session;
    UINT64 NextTicket;
    UINT64 LastPoll;
    TC_BROKER_HINT Hints[TC_HINT_COUNT];
    TC_BROKER_PACKET Fill;
    BOOLEAN FillDelivered;
    TC_BROKER_PACKET Lookup;
    BOOLEAN LookupDelivered;
    BOOLEAN LookupAnswered;
    WDFREQUEST Read;
    KEVENT ReplyEvent;
};

static EVT_WDF_WORKITEM TcBrokerWork;

static TC_BROKER_HINT *TcBrokerHint(PTC_BROKER Broker, UINT64 Offset)
{
    UINT64 block = Offset >> 9;
    return &Broker->Hints[(block ^ (block >> 7) ^ (block >> 15)) % TC_HINT_COUNT];
}

static VOID TcBrokerForgetHint(PTC_BROKER Broker, const TC_BROKER_HEADER *Header)
{
    TC_BROKER_HINT *hint = TcBrokerHint(Broker, Header->Offset);
    if (hint->Offset == Header->Offset &&
        hint->Generation == Header->Generation && hint->Length == Header->Length) {
        hint->Length = 0;
    }
}

static VOID TcBrokerStartPacket(PTC_FILTER_CONTEXT Volume, PTC_BROKER_HEADER Header,
    ULONG Kind, UINT64 Offset, ULONG Length)
{
    PTC_BROKER broker = Volume->Broker;
    RtlZeroMemory(Header, sizeof(*Header));
    Header->Version = TC_PROTOCOL_VERSION;
    Header->Kind = Kind;
    Header->Session = broker->Session;
    Header->Ticket = ++broker->NextTicket;
    Header->Generation = Volume->Generation;
    Header->Offset = Offset;
    Header->Length = Length;
}

NTSTATUS TcBrokerInit(WDFDEVICE Device, PTC_FILTER_CONTEXT Volume)
{
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_WORKITEM_CONFIG config;
    NTSTATUS status;

    Volume->Broker = ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(*Volume->Broker), TC_BROKER_TAG);
    if (!Volume->Broker) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    KeInitializeEvent(&Volume->Broker->ReplyEvent, NotificationEvent, FALSE);
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = Device;
    WDF_WORKITEM_CONFIG_INIT(&config, TcBrokerWork);
    config.AutomaticSerialization = FALSE;
    status = WdfWorkItemCreate(&config, &attributes, &Volume->BrokerWork);
    if (!NT_SUCCESS(status)) {
        TcBrokerFree(Volume);
    }
    return status;
}

VOID TcBrokerFree(PTC_FILTER_CONTEXT Volume)
{
    if (Volume->Broker) {
        ExFreePoolWithTag(Volume->Broker, TC_BROKER_TAG);
        Volume->Broker = NULL;
    }
}

/* The volume lock protects both the protocol and the original I/O generation. */
BOOLEAN TcBrokerReady(PTC_FILTER_CONTEXT Volume)
{
    PTC_BROKER broker = Volume->Broker;
    return broker && broker->Session != 0 &&
        KeQueryInterruptTime() - broker->LastPoll <= TC_HEARTBEAT_TICKS;
}

VOID TcBrokerInvalidate(PTC_FILTER_CONTEXT Volume)
{
    PTC_BROKER broker = Volume->Broker;
    if (!broker) {
        return;
    }
    broker->Fill.Header.Ticket = 0;
    if (broker->Read) {
        broker->Lookup.Header.Result = 0;
        broker->LookupAnswered = TRUE;
        KeSetEvent(&broker->ReplyEvent, IO_NO_INCREMENT, FALSE);
    }
}

BOOLEAN TcBrokerReserveRead(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request, UINT64 Offset, ULONG Length)
{
    PTC_BROKER broker = Volume->Broker;
    TC_BROKER_HINT *hint;

    if (!TcBrokerReady(Volume) || broker->Read || Length == 0 ||
        Length > TC_BROKER_MAX_BYTES || ((Offset | Length) & 511) != 0) {
        return FALSE;
    }
    hint = TcBrokerHint(broker, Offset);
    if (hint->Offset != Offset || hint->Length != Length || hint->Generation != Volume->Generation) {
        return FALSE;
    }
    TcBrokerStartPacket(Volume, &broker->Lookup.Header, TC_BROKER_LOOKUP, Offset, Length);
    broker->LookupDelivered = FALSE;
    broker->LookupAnswered = FALSE;
    broker->Read = Request;
    KeClearEvent(&broker->ReplyEvent);
    return TRUE;
}

VOID TcBrokerCapture(PTC_FILTER_CONTEXT Volume, UINT64 Offset, const VOID *Buffer, ULONG Length)
{
    PTC_BROKER broker = Volume->Broker;

    if (!TcBrokerReady(Volume) || broker->Fill.Header.Ticket != 0 || Length == 0 ||
        Length > TC_BROKER_MAX_BYTES || ((Offset | Length) & 511) != 0) {
        return;
    }
    TcBrokerStartPacket(Volume, &broker->Fill.Header, TC_BROKER_FILL, Offset, Length);
    RtlCopyMemory(broker->Fill.Data, Buffer, Length);
    broker->FillDelivered = FALSE;
}

static VOID TcBrokerWork(WDFWORKITEM WorkItem)
{
    WDFDEVICE device = WdfWorkItemGetParentObject(WorkItem);
    PTC_FILTER_CONTEXT volume = TcGetFilterContext(device);
    PTC_BROKER broker = volume->Broker;
    WDFREQUEST request;
    LARGE_INTEGER until;
    PVOID output = NULL;
    ULONG length;
    NTSTATUS waited;
    BOOLEAN hit = FALSE;

    until.QuadPart = -(LONGLONG)TC_LOOKUP_TICKS;
    waited = KeWaitForSingleObject(&broker->ReplyEvent, Executive, KernelMode, FALSE, &until);

    WdfSpinLockAcquire(volume->Lock);
    request = broker->Read;
    length = broker->Lookup.Header.Length;
    if (waited == STATUS_SUCCESS && broker->LookupAnswered &&
        broker->Lookup.Header.Result == TC_BROKER_OK &&
        broker->Lookup.Header.Session == broker->Session &&
        broker->Lookup.Header.Generation == volume->Generation &&
        volume->PendingMutations == 0 && !WdfRequestIsCanceled(request) &&
        NT_SUCCESS(WdfRequestRetrieveOutputBuffer(request, length, &output, NULL))) {
        RtlCopyMemory(output, broker->Lookup.Data, length);
        volume->ReadBytes += length;
        ++volume->ReadOps;
        volume->HitBytes += length;
        volume->L2HitBytes += length;
        ++volume->L2HitOps;
        hit = TRUE;
    } else {
        if (waited == STATUS_TIMEOUT) {
            ++volume->L2LookupTimeouts;
        }
        TcBrokerForgetHint(broker, &broker->Lookup.Header);
    }
    broker->Read = NULL;
    WdfSpinLockRelease(volume->Lock);

    if (hit) {
        WdfRequestCompleteWithInformation(request, STATUS_SUCCESS, length);
    } else if (WdfRequestIsCanceled(request)) {
        WdfRequestComplete(request, STATUS_CANCELLED);
    } else {
        TcForwardRead(volume, request);
    }
}

static BOOLEAN TcBrokerSameMessage(const TC_BROKER_HEADER *Left, const TC_BROKER_HEADER *Right)
{
    return Left->Kind == Right->Kind && Left->Ticket == Right->Ticket &&
        Left->Generation == Right->Generation && Left->Offset == Right->Offset &&
        Left->Length == Right->Length;
}

static NTSTATUS TcBrokerReply(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request)
{
    PTC_BROKER broker = Volume->Broker;
    PTC_BROKER_PACKET packet;
    SIZE_T inputSize;
    NTSTATUS status = WdfRequestRetrieveInputBuffer(Request,
        sizeof(TC_BROKER_HEADER), (PVOID *)&packet, &inputSize);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    WdfSpinLockAcquire(Volume->Lock);
    if (!broker->Session || packet->Header.Version != TC_PROTOCOL_VERSION ||
        packet->Header.Session != broker->Session ||
        WdfRequestGetRequestorProcessId(Request) != broker->OwnerPid) {
        status = STATUS_ACCESS_DENIED;
    } else if (packet->Header.Kind == TC_BROKER_FILL && broker->Fill.Header.Ticket != 0 &&
        TcBrokerSameMessage(&packet->Header, &broker->Fill.Header)) {
        if (packet->Header.Result == TC_BROKER_OK &&
            Volume->PendingMutations == 0 && packet->Header.Generation == Volume->Generation) {
            TC_BROKER_HINT *hint = TcBrokerHint(broker, packet->Header.Offset);
            hint->Generation = packet->Header.Generation;
            hint->Offset = packet->Header.Offset;
            hint->Length = packet->Header.Length;
            Volume->L2FillBytes += packet->Header.Length;
        }
        broker->Fill.Header.Ticket = 0;
    } else if (packet->Header.Kind == TC_BROKER_LOOKUP && broker->Read &&
        broker->LookupDelivered && !broker->LookupAnswered &&
        TcBrokerSameMessage(&packet->Header, &broker->Lookup.Header)) {
        if (packet->Header.Result == TC_BROKER_OK &&
            inputSize - sizeof(TC_BROKER_HEADER) >= broker->Lookup.Header.Length &&
            Volume->PendingMutations == 0 && packet->Header.Generation == Volume->Generation) {
            RtlCopyMemory(broker->Lookup.Data, packet->Data, broker->Lookup.Header.Length);
            broker->Lookup.Header.Result = TC_BROKER_OK;
        }
        broker->LookupAnswered = TRUE;
        KeSetEvent(&broker->ReplyEvent, IO_NO_INCREMENT, FALSE);
    }
    WdfSpinLockRelease(Volume->Lock);
    return status;
}

NTSTATUS TcBrokerControl(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request, ULONG Code, SIZE_T *Bytes)
{
    PTC_BROKER broker = Volume->Broker;
    PTC_BROKER_SESSION input, session = NULL;
    PTC_BROKER_PACKET output = NULL;
    TC_BROKER_SESSION supplied;
    NTSTATUS status;
    ULONG pid;
    PTC_CACHE oldCache = NULL;

    if (!broker) {
        return STATUS_NOT_SUPPORTED;
    }
    if (Code == IOCTL_TC_BROKER_REPLY) {
        return TcBrokerReply(Volume, Request);
    }
    status = WdfRequestRetrieveInputBuffer(Request, sizeof(*input), (PVOID *)&input, NULL);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    supplied = *input;
    if (supplied.Version != TC_PROTOCOL_VERSION) {
        return STATUS_REVISION_MISMATCH;
    }
    if (Code == IOCTL_TC_BROKER_ATTACH) {
        status = WdfRequestRetrieveOutputBuffer(Request, sizeof(*session), (PVOID *)&session, NULL);
    } else if (Code == IOCTL_TC_BROKER_POLL) {
        status = WdfRequestRetrieveOutputBuffer(Request, sizeof(*output), (PVOID *)&output, NULL);
    }
    if (!NT_SUCCESS(status)) {
        return status;
    }
    pid = WdfRequestGetRequestorProcessId(Request);
    WdfSpinLockAcquire(Volume->Lock);
    if (Code == IOCTL_TC_BROKER_ATTACH) {
        if (TcBrokerReady(Volume)) {
            status = STATUS_DEVICE_BUSY;
        } else {
            ++Volume->Generation;
            TcBrokerInvalidate(Volume);
            oldCache = Volume->Cache;
            Volume->Cache = NULL;
            broker->Session = ++broker->NextTicket;
            broker->OwnerPid = pid;
            broker->LastPoll = KeQueryInterruptTime();
            *session = supplied;
            session->Session = broker->Session;
            *Bytes = sizeof(*session);
        }
    } else if (!broker->Session || broker->Session != supplied.Session || broker->OwnerPid != pid) {
        status = STATUS_ACCESS_DENIED;
    } else if (Code == IOCTL_TC_BROKER_DETACH) {
        ++Volume->Generation;
        TcBrokerInvalidate(Volume);
        broker->Session = 0;
    } else if (Code == IOCTL_TC_BROKER_POLL) {
        broker->LastPoll = KeQueryInterruptTime();
        *Bytes = sizeof(TC_BROKER_HEADER);
        if (broker->Read && !broker->LookupDelivered && !broker->LookupAnswered) {
            output->Header = broker->Lookup.Header;
            broker->LookupDelivered = TRUE;
        } else if (broker->Fill.Header.Ticket != 0 && !broker->FillDelivered) {
            output->Header = broker->Fill.Header;
            RtlCopyMemory(output->Data, broker->Fill.Data, output->Header.Length);
            *Bytes += output->Header.Length;
            broker->FillDelivered = TRUE;
        } else {
            RtlZeroMemory(&output->Header, sizeof(output->Header));
            output->Header.Version = TC_PROTOCOL_VERSION;
            output->Header.Session = broker->Session;
            output->Header.Generation = Volume->Generation;
        }
    } else {
        status = STATUS_INVALID_DEVICE_REQUEST;
    }
    WdfSpinLockRelease(Volume->Lock);
    TcFreeCache(oldCache);
    return status;
}
