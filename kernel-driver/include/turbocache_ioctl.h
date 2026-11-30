#pragma once

#ifdef _KERNEL_MODE
#include <ntddk.h>
#include <wdf.h>
#else
#include <windows.h>
#include <winioctl.h>
#endif

#define FILE_DEVICE_TURBOCACHE  0x8099u
#define TC_PROTOCOL_VERSION     1u
#define TC_CAP_VOLUME_STATS     0x1u
#define TC_CAP_RAM_READ_CACHE   0x2u
#define TC_CAP_SSD_BROKER       0x4u

/* Send these requests to the volume handle (for example \\.\F:). */
#define IOCTL_TC_QUERY_VOLUME CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x805, METHOD_BUFFERED, FILE_READ_ACCESS)
#define IOCTL_TC_SET_READ_CACHE CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x806, METHOD_BUFFERED, FILE_WRITE_ACCESS)
#define IOCTL_TC_BROKER_ATTACH CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x807, METHOD_BUFFERED, FILE_WRITE_ACCESS)
#define IOCTL_TC_BROKER_POLL CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x808, METHOD_OUT_DIRECT, FILE_WRITE_ACCESS)
#define IOCTL_TC_BROKER_REPLY CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x809, METHOD_BUFFERED, FILE_WRITE_ACCESS)
#define IOCTL_TC_BROKER_DETACH CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x80A, METHOD_BUFFERED, FILE_WRITE_ACCESS)

typedef struct _TC_READ_CACHE_CONFIG {
    ULONG Version;
    ULONG BlockBytes;
    UINT64 CapacityBytes; /* Zero disables and discards the cache. */
} TC_READ_CACHE_CONFIG, *PTC_READ_CACHE_CONFIG;

typedef struct _TC_VOLUME_INFO {
    ULONG Version;
    ULONG StructBytes;
    ULONG Capabilities;
    ULONG BlockBytes;
    UINT64 CapacityBytes;
    UINT64 UsedBytes;
    UINT64 ReadBytes;
    UINT64 HitBytes;
    UINT64 WriteBytes;
    UINT64 L2FillBytes;
    UINT64 L2HitBytes;
    UINT64 L2LookupTimeouts;
    UINT64 Generation;
    UINT64 ReadOps;
    UINT64 WriteOps;
    UINT64 L2HitOps;
} TC_VOLUME_INFO, *PTC_VOLUME_INFO;

#define TC_BROKER_MAX_BYTES (256u * 1024u)
#define TC_BROKER_NONE 0u
#define TC_BROKER_FILL 1u
#define TC_BROKER_LOOKUP 2u
#define TC_BROKER_OK 1u

typedef struct _TC_BROKER_SESSION {
    ULONG Version;
    ULONG Reserved;
    UINT64 Session;
} TC_BROKER_SESSION, *PTC_BROKER_SESSION;

typedef struct _TC_BROKER_HEADER {
    ULONG Version;
    ULONG Kind;
    UINT64 Session;
    UINT64 Ticket;
    UINT64 Generation;
    UINT64 Offset;
    ULONG Length;
    ULONG Result;
} TC_BROKER_HEADER, *PTC_BROKER_HEADER;

typedef struct _TC_BROKER_PACKET {
    TC_BROKER_HEADER Header;
    UCHAR Data[TC_BROKER_MAX_BYTES];
} TC_BROKER_PACKET, *PTC_BROKER_PACKET;
