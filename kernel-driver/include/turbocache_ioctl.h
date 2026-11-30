#pragma once

#ifdef _KERNEL_MODE
#include <ntddk.h>
#include <wdf.h>
#else
#include <windows.h>
#include <winioctl.h>
#endif

#define TC_DEVICE_NAME          L"\\Device\\TurboCacheCtrl"
#define TC_DOS_DEVICE_NAME      L"\\DosDevices\\TurboCacheCtrl"
#define TC_USER_SYMLINK         L"\\\\.\\TurboCacheCtrl"

#define FILE_DEVICE_TURBOCACHE  0x8099

#define IOCTL_TC_CONFIGURE_VOL  CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x801, METHOD_BUFFERED, FILE_ANY_ACCESS)
#define IOCTL_TC_FLUSH_VOL      CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x802, METHOD_BUFFERED, FILE_ANY_ACCESS)
#define IOCTL_TC_GET_STATS      CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x803, METHOD_BUFFERED, FILE_ANY_ACCESS)
#define IOCTL_TC_SET_PAUSE      CTL_CODE(FILE_DEVICE_TURBOCACHE, 0x804, METHOD_BUFFERED, FILE_ANY_ACCESS)

typedef enum _TC_CACHE_STRATEGY {
    TcStrategyReadWrite = 0,
    TcStrategyReadOnly  = 1,
    TcStrategyWriteOnly = 2
} TC_CACHE_STRATEGY;

typedef enum _TC_DEFER_WRITE_MODE {
    TcDeferNative      = 0,
    TcDeferIntelligent = 1,
    TcDeferIdleFlush   = 2,
    TcDeferBuffer      = 3,
    TcDeferAverage     = 4
} TC_DEFER_WRITE_MODE;

typedef struct _TC_VOLUME_CONFIG {
    WCHAR               VolumeLetter;        // 例如 L'D'
    ULONG               BlockSizeBytes;      // 4096 .. 524288
    ULONG               L1SizeMb;            // 非分页池 L1 缓存大小
    TC_CACHE_STRATEGY   Strategy;
    BOOLEAN             DeferWriteEnabled;
    ULONG               DeferLatencySecs;
    TC_DEFER_WRITE_MODE DeferMode;
    BOOLEAN             FreeCacheOnWritten;
    BOOLEAN             TrimEnabled;
} TC_VOLUME_CONFIG, *PTC_VOLUME_CONFIG;

typedef struct _TC_VOLUME_STATS {
    WCHAR   VolumeLetter;
    BOOLEAN Paused;
    UINT64  TotalReadBytes;
    UINT64  CachedReadBytes;
    UINT64  TotalWriteBytes;
    UINT64  DeferredWriteBytes;
    UINT64  FlushedWriteBytes;
    UINT64  TrimmedWriteBytes;
    UINT64  L1UsedBytes;
    UINT64  L1DirtyBytes;
} TC_VOLUME_STATS, *PTC_VOLUME_STATS;

typedef struct _TC_PAUSE_REQUEST {
    WCHAR   VolumeLetter;
    BOOLEAN Pause;
} TC_PAUSE_REQUEST, *PTC_PAUSE_REQUEST;
