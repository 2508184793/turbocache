#include <assert.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint64_t UINT64;
typedef uint32_t ULONG;
typedef int32_t NTSTATUS;
typedef size_t SIZE_T;
typedef int BOOLEAN;
typedef void VOID;
typedef void *PVOID;
typedef unsigned char UCHAR, *PUCHAR;

#define FALSE 0
#define TRUE 1
#define MAXUINT64 UINT64_MAX
#define POOL_FLAG_NON_PAGED 0
#define STATUS_SUCCESS 0
#define STATUS_REVISION_MISMATCH (-1)
#define STATUS_INVALID_PARAMETER (-2)
#define STATUS_INSUFFICIENT_RESOURCES (-3)
#define RtlCopyMemory memcpy
#define RtlZeroMemory(dst, count) memset((dst), 0, (count))
#ifndef min
#define min(left, right) ((left) < (right) ? (left) : (right))
#endif

#define TC_PROTOCOL_VERSION 1u
typedef struct {
    ULONG Version;
    ULONG BlockBytes;
    UINT64 CapacityBytes;
} TC_READ_CACHE_CONFIG;

typedef struct {
    ULONG BlockBytes;
    UINT64 CapacityBytes;
    UINT64 UsedBytes;
} TC_VOLUME_INFO, *PTC_VOLUME_INFO;

typedef struct _TC_CACHE TC_CACHE, *PTC_CACHE;
VOID TcFreeCache(PTC_CACHE Cache);

static PVOID ExAllocatePool2(ULONG flags, SIZE_T bytes, ULONG tag)
{
    (void)flags;
    (void)tag;
    return calloc(1, bytes);
}

static VOID ExFreePoolWithTag(PVOID data, ULONG tag)
{
    (void)tag;
    free(data);
}

#define TC_CACHE_HOST_TEST
#include "../src/cache_core.c"

int main(void)
{
    unsigned char source[1536];
    unsigned char output[1024];
    TC_VOLUME_INFO info = {0};
    TC_READ_CACHE_CONFIG config = {TC_PROTOCOL_VERSION, 512, 1024};
    PTC_CACHE cache = NULL;

    memset(source, 0x11, 512);
    memset(source + 512, 0x29, 512);
    memset(source + 1024, 0x47, 512);
    assert(TcAllocateCache(&config, &cache) == STATUS_SUCCESS);
    assert(cache);

    TcCacheFill(cache, 1, source + 1, 1023);
    assert(!TcCacheRead(cache, 0, output, 1));
    assert(TcCacheRead(cache, 512, output, 512));
    assert(memcmp(output, source + 512, 512) == 0);

    TcCacheFill(cache, 0, source, 1024);
    assert(TcCacheRead(cache, 200, output, 700));
    assert(memcmp(output, source + 200, 700) == 0);

    TcCacheFill(cache, 1024, source + 1024, 512);
    assert(!TcCacheRead(cache, 0, output, 1024));
    assert(TcCacheRead(cache, 512, output, 1024));
    assert(memcmp(output, source + 512, 1024) == 0);
    TcCacheDescribe(cache, &info);
    assert(info.UsedBytes == 1024 && info.CapacityBytes == 1024);

    TcCacheInvalidate(cache);
    memset(output, 0xEF, sizeof(output));
    assert(!TcCacheRead(cache, 1024, output, 512));
    assert(output[0] == 0xEF);
    TcCacheDescribe(cache, &info);
    assert(info.UsedBytes == 0);
    TcFreeCache(cache);

    config.BlockBytes = 513;
    assert(TcAllocateCache(&config, &cache) == STATUS_INVALID_PARAMETER);
    assert(!cache);
    puts("Block ranges, replacement, and invalidation passed.");
    return 0;
}
