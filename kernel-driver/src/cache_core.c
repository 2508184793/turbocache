#ifndef TC_CACHE_HOST_TEST
#include "filter.h"
#endif

#define TC_POOL_TAG 'ChCT'
#define TC_MAX_RAM_BYTES (16u * 1024u * 1024u)

typedef struct _TC_CACHE_SLOT {
    UINT64 Block;
    UINT64 Generation;
} TC_CACHE_SLOT;

struct _TC_CACHE {
    ULONG BlockBytes;
    ULONG SlotCount;
    ULONG UsedSlots;
    UINT64 Generation;
    TC_CACHE_SLOT *Slots;
    PUCHAR Data;
};

NTSTATUS TcAllocateCache(const TC_READ_CACHE_CONFIG *Config, PTC_CACHE *Result)
{
    PTC_CACHE cache;

    *Result = NULL;
    if (Config->Version != TC_PROTOCOL_VERSION) {
        return STATUS_REVISION_MISMATCH;
    }
    if (Config->CapacityBytes == 0) {
        return STATUS_SUCCESS;
    }
    if (Config->BlockBytes < 512 || Config->BlockBytes > 65536 ||
        (Config->BlockBytes & (Config->BlockBytes - 1)) != 0 ||
        Config->CapacityBytes > TC_MAX_RAM_BYTES ||
        Config->CapacityBytes % Config->BlockBytes != 0) {
        return STATUS_INVALID_PARAMETER;
    }

    cache = ExAllocatePool2(POOL_FLAG_NON_PAGED, sizeof(*cache), TC_POOL_TAG);
    if (!cache) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    cache->BlockBytes = Config->BlockBytes;
    cache->SlotCount = (ULONG)(Config->CapacityBytes / Config->BlockBytes);
    cache->Generation = 1;
    cache->Slots = ExAllocatePool2(POOL_FLAG_NON_PAGED,
        sizeof(*cache->Slots) * cache->SlotCount, TC_POOL_TAG);
    cache->Data = ExAllocatePool2(POOL_FLAG_NON_PAGED, (SIZE_T)Config->CapacityBytes, TC_POOL_TAG);
    if (!cache->Slots || !cache->Data) {
        TcFreeCache(cache);
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    *Result = cache;
    return STATUS_SUCCESS;
}

VOID TcFreeCache(PTC_CACHE Cache)
{
    if (!Cache) {
        return;
    }
    if (Cache->Data) {
        ExFreePoolWithTag(Cache->Data, TC_POOL_TAG);
    }
    if (Cache->Slots) {
        ExFreePoolWithTag(Cache->Slots, TC_POOL_TAG);
    }
    ExFreePoolWithTag(Cache, TC_POOL_TAG);
}

static ULONG TcSlot(PTC_CACHE Cache, UINT64 Block)
{
    return (ULONG)(Block % Cache->SlotCount);
}

static PUCHAR TcSlotData(PTC_CACHE Cache, ULONG Index)
{
    return Cache->Data + (SIZE_T)Index * Cache->BlockBytes;
}

/* Callers hold the volume lock. A hit requires every requested block. */
BOOLEAN TcCacheRead(PTC_CACHE Cache, UINT64 Offset, PVOID Buffer, SIZE_T Length)
{
    UINT64 first, last;
    SIZE_T remaining;
    PUCHAR out = Buffer;

    if (!Cache || Length == 0 || Length > 65536 || Offset > MAXUINT64 - Length) {
        return FALSE;
    }

    first = Offset / Cache->BlockBytes;
    last = (Offset + Length - 1) / Cache->BlockBytes;
    for (UINT64 block = first; block <= last; ++block) {
        TC_CACHE_SLOT *slot = &Cache->Slots[TcSlot(Cache, block)];
        if (slot->Generation != Cache->Generation || slot->Block != block) {
            return FALSE;
        }
    }

    remaining = Length;
    for (UINT64 block = first; block <= last; ++block) {
        ULONG within = (ULONG)(Offset % Cache->BlockBytes);
        SIZE_T copied = min(remaining, Cache->BlockBytes - within);
        RtlCopyMemory(out, TcSlotData(Cache, TcSlot(Cache, block)) + within, copied);
        out += copied;
        remaining -= copied;
        Offset += copied;
    }
    return TRUE;
}

VOID TcCacheFill(PTC_CACHE Cache, UINT64 Offset, const VOID *Buffer, SIZE_T Length)
{
    ULONG blockBytes;
    SIZE_T skip;
    const UCHAR *in = Buffer;

    if (!Cache || Length == 0 || Length > 65536 || Offset > MAXUINT64 - Length) {
        return;
    }
    blockBytes = Cache->BlockBytes;
    skip = (blockBytes - (SIZE_T)(Offset % blockBytes)) % blockBytes;
    if (skip >= Length) {
        return;
    }
    for (SIZE_T pos = skip; Length - pos >= blockBytes; pos += blockBytes) {
        UINT64 block = (Offset + pos) / blockBytes;
        ULONG index = TcSlot(Cache, block);
        TC_CACHE_SLOT *slot = &Cache->Slots[index];
        if (slot->Generation != Cache->Generation) {
            ++Cache->UsedSlots;
        }
        RtlCopyMemory(TcSlotData(Cache, index), in + pos, blockBytes);
        slot->Block = block;
        slot->Generation = Cache->Generation;
    }
}

VOID TcCacheInvalidate(PTC_CACHE Cache)
{
    if (!Cache) {
        return;
    }
    if (++Cache->Generation == 0) {
        RtlZeroMemory(Cache->Slots, sizeof(*Cache->Slots) * Cache->SlotCount);
        Cache->Generation = 1;
    }
    Cache->UsedSlots = 0;
}

VOID TcCacheDescribe(PTC_CACHE Cache, PTC_VOLUME_INFO Info)
{
    if (Cache) {
        Info->BlockBytes = Cache->BlockBytes;
        Info->CapacityBytes = (UINT64)Cache->BlockBytes * Cache->SlotCount;
        Info->UsedBytes = (UINT64)Cache->BlockBytes * Cache->UsedSlots;
    }
}
