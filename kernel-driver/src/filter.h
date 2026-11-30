#pragma once

#include "../include/turbocache_ioctl.h"

C_ASSERT(sizeof(TC_READ_CACHE_CONFIG) == 16);
C_ASSERT(sizeof(TC_VOLUME_INFO) == 112);
C_ASSERT(sizeof(TC_BROKER_SESSION) == 16);
C_ASSERT(sizeof(TC_BROKER_HEADER) == 48);
C_ASSERT(sizeof(TC_BROKER_PACKET) == 48 + TC_BROKER_MAX_BYTES);

typedef struct _TC_CACHE TC_CACHE, *PTC_CACHE;
typedef struct _TC_BROKER TC_BROKER, *PTC_BROKER;

typedef struct _TC_FILTER_CONTEXT {
    WDFIOTARGET LowerTarget;
    WDFSPINLOCK Lock;
    PTC_CACHE Cache;
    PTC_BROKER Broker;
    WDFWORKITEM BrokerWork;
    UINT64 Generation;
    ULONG PendingMutations;
    UINT64 ReadBytes;
    UINT64 HitBytes;
    UINT64 WriteBytes;
    UINT64 L2FillBytes;
    UINT64 L2HitBytes;
    UINT64 L2LookupTimeouts;
    UINT64 ReadOps;
    UINT64 WriteOps;
    UINT64 L2HitOps;
} TC_FILTER_CONTEXT, *PTC_FILTER_CONTEXT;

typedef struct _TC_REQUEST_CONTEXT {
    UINT64 Offset;
    UINT64 Generation;
    SIZE_T Length;
    BOOLEAN CanFill;
    BOOLEAN IsWrite;
} TC_REQUEST_CONTEXT, *PTC_REQUEST_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(TC_FILTER_CONTEXT, TcGetFilterContext)
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(TC_REQUEST_CONTEXT, TcGetRequestContext)

NTSTATUS TcAllocateCache(const TC_READ_CACHE_CONFIG *Config, PTC_CACHE *Cache);
VOID TcFreeCache(PTC_CACHE Cache);
BOOLEAN TcCacheRead(PTC_CACHE Cache, UINT64 Offset, PVOID Buffer, SIZE_T Length);
VOID TcCacheFill(PTC_CACHE Cache, UINT64 Offset, const VOID *Buffer, SIZE_T Length);
VOID TcCacheInvalidate(PTC_CACHE Cache);
VOID TcCacheDescribe(PTC_CACHE Cache, PTC_VOLUME_INFO Info);

NTSTATUS TcBrokerInit(WDFDEVICE Device, PTC_FILTER_CONTEXT Volume);
VOID TcBrokerFree(PTC_FILTER_CONTEXT Volume);
VOID TcBrokerInvalidate(PTC_FILTER_CONTEXT Volume);
BOOLEAN TcBrokerReady(PTC_FILTER_CONTEXT Volume);
BOOLEAN TcBrokerReserveRead(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request, UINT64 Offset, ULONG Length);
VOID TcBrokerCapture(PTC_FILTER_CONTEXT Volume, UINT64 Offset, const VOID *Buffer, ULONG Length);
NTSTATUS TcBrokerControl(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request, ULONG Code, SIZE_T *Bytes);
VOID TcForwardRead(PTC_FILTER_CONTEXT Volume, WDFREQUEST Request);

EVT_WDF_IO_QUEUE_IO_READ TcEvtIoRead;
EVT_WDF_IO_QUEUE_IO_WRITE TcEvtIoWrite;
EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL TcEvtIoDeviceControl;
EVT_WDF_IO_QUEUE_IO_INTERNAL_DEVICE_CONTROL TcEvtIoInternalDeviceControl;
EVT_WDF_DEVICE_D0_EXIT TcEvtD0Exit;
EVT_WDF_OBJECT_CONTEXT_CLEANUP TcEvtDeviceCleanup;
