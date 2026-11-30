#include "../include/turbocache_ioctl.h"

#define TC_HASH_BUCKETS 1024
#define TC_POOL_TAG     'ChCT'

typedef struct _TC_CACHE_ENTRY {
    LIST_ENTRY  HashLink;
    LIST_ENTRY  LruLink;
    UINT64      BlockId;
    BOOLEAN     Dirty;
    LARGE_INTEGER FirstDirtyTick;
    PUCHAR      Data;
} TC_CACHE_ENTRY, *PTC_CACHE_ENTRY;

typedef struct _TC_L1_TABLE {
    ULONG       BlockSize;
    ULONG       MaxBlocks;
    ULONG       CurrentBlocks;
    LIST_ENTRY  Buckets[TC_HASH_BUCKETS];
    LIST_ENTRY  LruList;
} TC_L1_TABLE, *PTC_L1_TABLE;

typedef struct _TC_FILTER_CONTEXT {
    WDFDEVICE       Device;
    WDFIOTARGET     LowerTarget;
    WDFSPINLOCK     CacheLock;
    WDFTIMER        DeferFlushTimer;
    BOOLEAN         Enabled;
    BOOLEAN         Paused;
    TC_VOLUME_CONFIG Config;
    TC_VOLUME_STATS  Stats;
    PTC_L1_TABLE    L1TableHandle;
} TC_FILTER_CONTEXT, *PTC_FILTER_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(TC_FILTER_CONTEXT, TcGetFilterContext)

NTSTATUS TcCacheInit(_Inout_ PTC_FILTER_CONTEXT Ctx)
{
    PTC_L1_TABLE tbl = (PTC_L1_TABLE)ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(TC_L1_TABLE), TC_POOL_TAG);
    if (!tbl) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    tbl->BlockSize = Ctx->Config.BlockSizeBytes ? Ctx->Config.BlockSizeBytes : (16 * 1024);
    tbl->MaxBlocks = 1024; // 由 IOCTL_TC_CONFIGURE_VOL 按配置动态调整
    tbl->CurrentBlocks = 0;
    InitializeListHead(&tbl->LruList);
    for (ULONG i = 0; i < TC_HASH_BUCKETS; i++) {
        InitializeListHead(&tbl->Buckets[i]);
    }
    Ctx->L1TableHandle = tbl;
    return STATUS_SUCCESS;
}

VOID TcCacheDestroy(_Inout_ PTC_FILTER_CONTEXT Ctx)
{
    PTC_L1_TABLE tbl = Ctx->L1TableHandle;
    if (!tbl) return;

    WdfSpinLockAcquire(Ctx->CacheLock);
    while (!IsListEmpty(&tbl->LruList)) {
        PLIST_ENTRY le = RemoveHeadList(&tbl->LruList);
        PTC_CACHE_ENTRY entry = CONTAINING_RECORD(le, TC_CACHE_ENTRY, LruLink);
        RemoveEntryList(&entry->HashLink);
        if (entry->Data) {
            ExFreePoolWithTag(entry->Data, TC_POOL_TAG);
        }
        ExFreePoolWithTag(entry, TC_POOL_TAG);
    }
    Ctx->L1TableHandle = NULL;
    WdfSpinLockRelease(Ctx->CacheLock);

    ExFreePoolWithTag(tbl, TC_POOL_TAG);
}

static PTC_CACHE_ENTRY TcLookupLocked(_In_ PTC_L1_TABLE Tbl, UINT64 BlockId)
{
    ULONG bucket = (ULONG)(BlockId % TC_HASH_BUCKETS);
    for (PLIST_ENTRY cur = Tbl->Buckets[bucket].Flink; cur != &Tbl->Buckets[bucket]; cur = cur->Flink) {
        PTC_CACHE_ENTRY e = CONTAINING_RECORD(cur, TC_CACHE_ENTRY, HashLink);
        if (e->BlockId == BlockId) {
            return e;
        }
    }
    return NULL;
}

BOOLEAN TcCacheTryRead(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, PVOID Buffer, SIZE_T Length)
{
    PTC_L1_TABLE tbl = Ctx->L1TableHandle;
    if (!tbl) return FALSE;

    // 骨架版本先处理单块对齐/块内读命中，跨块读回退下层或按块切分
    UINT64 blockId = Offset / tbl->BlockSize;
    SIZE_T inOff = (SIZE_T)(Offset % tbl->BlockSize);
    if (inOff + Length > tbl->BlockSize) {
        return FALSE;
    }

    BOOLEAN hit = FALSE;
    WdfSpinLockAcquire(Ctx->CacheLock);
    PTC_CACHE_ENTRY e = TcLookupLocked(tbl, blockId);
    if (e && e->Data) {
        RtlCopyMemory(Buffer, e->Data + inOff, Length);
        RemoveEntryList(&e->LruLink);
        InsertHeadList(&tbl->LruList, &e->LruLink);
        hit = TRUE;
    }
    WdfSpinLockRelease(Ctx->CacheLock);
    return hit;
}

VOID TcCacheOnReadComplete(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, PVOID Buffer, SIZE_T Length)
{
    PTC_L1_TABLE tbl = Ctx->L1TableHandle;
    if (!tbl || (Offset % tbl->BlockSize) != 0 || Length != tbl->BlockSize) {
        return;
    }

    UINT64 blockId = Offset / tbl->BlockSize;
    PUCHAR copy = (PUCHAR)ExAllocatePool2(POOL_FLAG_NON_PAGED, tbl->BlockSize, TC_POOL_TAG);
    if (!copy) return;
    RtlCopyMemory(copy, Buffer, tbl->BlockSize);

    WdfSpinLockAcquire(Ctx->CacheLock);
    PTC_CACHE_ENTRY existing = TcLookupLocked(tbl, blockId);
    if (existing) {
        if (!existing->Dirty) {
            RtlCopyMemory(existing->Data, copy, tbl->BlockSize);
        }
        ExFreePoolWithTag(copy, TC_POOL_TAG);
    } else if (tbl->CurrentBlocks < tbl->MaxBlocks) {
        PTC_CACHE_ENTRY entry = (PTC_CACHE_ENTRY)ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(TC_CACHE_ENTRY), TC_POOL_TAG);
        if (entry) {
            entry->BlockId = blockId;
            entry->Dirty = FALSE;
            entry->Data = copy;
            ULONG bucket = (ULONG)(blockId % TC_HASH_BUCKETS);
            InsertHeadList(&tbl->Buckets[bucket], &entry->HashLink);
            InsertHeadList(&tbl->LruList, &entry->LruLink);
            tbl->CurrentBlocks++;
            Ctx->Stats.L1UsedBytes = (UINT64)tbl->CurrentBlocks * tbl->BlockSize;
        } else {
            ExFreePoolWithTag(copy, TC_POOL_TAG);
        }
    } else {
        ExFreePoolWithTag(copy, TC_POOL_TAG);
    }
    WdfSpinLockRelease(Ctx->CacheLock);
}

BOOLEAN TcCacheTryDeferWrite(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, PVOID Buffer, SIZE_T Length)
{
    PTC_L1_TABLE tbl = Ctx->L1TableHandle;
    if (!tbl || (Offset % tbl->BlockSize) != 0 || Length != tbl->BlockSize) {
        return FALSE;
    }

    UINT64 blockId = Offset / tbl->BlockSize;
    BOOLEAN accepted = FALSE;

    WdfSpinLockAcquire(Ctx->CacheLock);
    PTC_CACHE_ENTRY e = TcLookupLocked(tbl, blockId);
    if (e && e->Data) {
        if (e->Dirty) {
            // 重复写合并（Trimmed Write）
            Ctx->Stats.TrimmedWriteBytes += Length;
        } else {
            KeQuerySystemTimePrecise(&e->FirstDirtyTick);
            e->Dirty = TRUE;
            Ctx->Stats.L1DirtyBytes += tbl->BlockSize;
        }
        RtlCopyMemory(e->Data, Buffer, tbl->BlockSize);
        accepted = TRUE;
    }
    WdfSpinLockRelease(Ctx->CacheLock);
    return accepted;
}

VOID TcCacheInvalidateRange(_Inout_ PTC_FILTER_CONTEXT Ctx, UINT64 Offset, UINT64 Length)
{
    PTC_L1_TABLE tbl = Ctx->L1TableHandle;
    if (!tbl || Length == 0) return;

    UINT64 startBlk = Offset / tbl->BlockSize;
    UINT64 endBlk = (Offset + Length + tbl->BlockSize - 1) / tbl->BlockSize;

    WdfSpinLockAcquire(Ctx->CacheLock);
    for (UINT64 b = startBlk; b < endBlk; b++) {
        PTC_CACHE_ENTRY e = TcLookupLocked(tbl, b);
        if (e) {
            RemoveEntryList(&e->HashLink);
            RemoveEntryList(&e->LruLink);
            if (e->Dirty && Ctx->Stats.L1DirtyBytes >= tbl->BlockSize) {
                Ctx->Stats.L1DirtyBytes -= tbl->BlockSize;
            }
            if (e->Data) ExFreePoolWithTag(e->Data, TC_POOL_TAG);
            ExFreePoolWithTag(e, TC_POOL_TAG);
            tbl->CurrentBlocks--;
        }
    }
    Ctx->Stats.L1UsedBytes = (UINT64)tbl->CurrentBlocks * tbl->BlockSize;
    WdfSpinLockRelease(Ctx->CacheLock);
}

NTSTATUS TcCacheFlushAll(_Inout_ PTC_FILTER_CONTEXT Ctx)
{
    // 生产实现：在 PASSIVE_LEVEL 工作线程中遍历脏块链表，按 BlockId 升序聚合后
    // 通过 WdfIoTargetSendWriteSynchronously 写回 Ctx->LowerTarget 并清除 Dirty 标志。
    UNREFERENCED_PARAMETER(Ctx);
    return STATUS_SUCCESS;
}

VOID TcEvtDeferFlushTimer(_In_ WDFTIMER Timer)
{
    WDFDEVICE dev = (WDFDEVICE)WdfTimerGetParentObject(Timer);
    PTC_FILTER_CONTEXT ctx = TcGetFilterContext(dev);
    if (ctx && ctx->Enabled && !ctx->Paused && ctx->Stats.L1DirtyBytes > 0) {
        // 生产实现：将到期脏块投递至 WDFWORKITEM（PASSIVE_LEVEL）执行异步顺序落盘
    }
}
