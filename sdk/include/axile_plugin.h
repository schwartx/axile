#ifndef AXILE_PLUGIN_H
#define AXILE_PLUGIN_H
#include <stdint.h>
#include <stddef.h>
#ifdef _WIN32
#define AXILE_EXPORT __declspec(dllexport)
#else
#define AXILE_EXPORT __attribute__((visibility("default")))
#endif
#ifdef __cplusplus
extern "C" {
#endif
#define AXILE_ABI 1u
enum AxileResult { AX_OK=0, AX_INVALID=-1, AX_STALE=-2, AX_UNSUPPORTED=-3, AX_FAILED=-4,
    AX_RECOVERY=-5 /* on_event: abort execution and require session recovery */ };
enum AxileOperation { AX_START=0, AX_QUOTE=1, AX_PROGRESS=2, AX_ORDER=3, AX_LIMIT=4, AX_MARKET=5,
       AX_CANCEL=6, AX_PREPARE_REPLACE=7, AX_REPLACE=8, AX_WAIT_ORDER=9,
       AX_WAIT_QUOTE=10, AX_TIMER=11, AX_TRADE=12, AX_TRACE=13, AX_FINISH=14,
       AX_ORDERS=15, AX_TRADES=16, AX_STREAM_OPEN=17, AX_STREAM_CLOSE=18,
       AX_MARKET_TRADE=19, AX_VOLUME=20, AX_MEMORY=21, AX_CLOCK=22, AX_EXERCISE=23, AX_WAKE=24,
       AX_PROTECTED=25, AX_PROTECT_POSITION=26, AX_CANCEL_PROTECTION=27, AX_CONDITIONAL_DETAIL=28, AX_DIRECT=29, AX_RESIDENT=30 };
/* AX_TIMER accepts a monotonic deadline, or deadline=0 and one JSON member:
   {"due_us":Unix microseconds}, {"after_us":duration}, or {"minutes":open trading minutes}.
   The normal request cancellation and task deadline still apply. */
/* lifecycle=resident only. The host delivers AX_RESIDENT with request_id=0
   and a UTF-8 event object. Submit AX_RESIDENT with a nonzero request_id and
   a command object during the callback. The callback may return without
   submitting. No task request, polling or wake capability is issued.
   Trading commands produce a later "receipt" event. See resident-runtime.md. */
/* UTF-8 spans are borrowed for one call. Fixed strings are NUL-terminated.
   has_quantity=0 requires quantity=0 and selects all available. Explicit quantities must be positive. Deadlines are absolute host monotonic seconds.
   A replacement refers to the original logical order handle. */
typedef struct { const uint8_t *data; size_t len; } AxileBytes;
typedef struct {
    uint32_t size, op;
    uint64_t request_id, handle; /* request_id must be nonzero */
    double deadline, quantity, price;
    uint32_t market, or_quote, blocked;
    char code[96], message[512];
    uint32_t has_quantity, retain, details, no_deadline; /* 1 omits the request deadline, never the task deadline */
    uint64_t quote_id, stream; /* zero selects current snapshot / coalesced feed */
    double retry_after; /* AX_FINISH only, in seconds when has_retry_after=1 */
    uint32_t has_retry_after;
} AxileRequestV1;
typedef struct {
    uint32_t size, op;
    uint64_t request_id, handle; /* zero request_id on START/WAKE, otherwise echoes submit */
    double now, start, tick, bid, ask, last;
    double price, initial_price, quantity, filled, pending, remaining, available;
    double initial, target, position[5], retry_after;
    uint32_t buy, closing, clearing, book_valid, confirmed, finished, blocked;
    char status[32], code[96], message[512];
    uint64_t quote_id, stream;
    int64_t timestamp;
    double volume;
    uint32_t volume_known, volume_is_cumulative, buyer_maker, details;
    uint32_t more; /* further events are ready in this batch */
} AxileEventV1;
/* The token is valid only during this on_event on its calling thread.
   Check host size, then submit distinct nonzero instance-local request ids.
   Results are serialized in driver order, never delivered inline. withdraw
   suppresses an undelivered result, including one queued in the same batch.
   It does not cancel a resting order. Unknown ids return AX_STALE. AX_FINISH
   ends the instance and withdraws all outstanding requests. */
typedef struct {
    uint32_t abi, size;
    /* JSON object for MEMORY writes, EXERCISE, conditional operations and structured TRACE, empty otherwise.
       on_event returns borrowed JSON for variable-length results (see SDK). */
    int32_t (*submit)(uint64_t token, const AxileRequestV1 *, AxileBytes json);
    int32_t (*withdraw)(uint64_t token, uint64_t request_id);
    int32_t (*extension)(uint64_t token, uint32_t id, uint32_t version, const void **out);
    /* Each delivered nonzero quote_id owns one reference for this instance.
       These calls are synchronous, use the current callback token, and have
       no completion event. Retain once per additional owner, release once per
       owner. Invalid, foreign or released IDs return AX_STALE. A successful
       submit pins its own decision snapshot before returning. Releasing the
       caller's reference cannot revoke that request or extend quote freshness.
       The host reclaims outstanding references on instance teardown. */
    int32_t (*quote_retain)(uint64_t token, uint64_t quote_id);
    int32_t (*quote_release)(uint64_t token, uint64_t quote_id);
    /* Optional asynchronous producers. Obtain an instance id inside START.
       Zero means the host requires deterministic synchronous polling (sim).
       Only wake and its opaque id may cross threads. Wake accepts no actions,
       coalesces notifications into AX_WAKE (request_id=0), returns AX_STALE
       after stop. Join producers before destroy returns. */
    uint64_t (*waker)(uint64_t token);
    int32_t (*wake)(uint64_t id);
} AxileHostV1;
typedef struct {
    uint32_t abi, size;
    AxileBytes id, version; /* immutable until library unload */
    /* Write validation diagnostics to the host buffer as bounded UTF-8 with a terminating NUL. */
    int32_t (*validate)(AxileBytes params, char *error, size_t capacity);
    void *(*create)(AxileBytes params, AxileBytes symbol, AxileBytes rules);
    int32_t (*on_event)(void *, const AxileHostV1 *, uint64_t token, const AxileEventV1 *, AxileBytes json);
    void (*stop)(void *);
    void (*destroy)(void *);
} AxilePluginV1;
/* Optional axile_algorithm_features export, evaluated on validated parameters.
   Bit 0 selects the Driver's existing exercise-only execution mode. */
typedef uint32_t (*AxileFeaturesV1)(AxileBytes params);
/* Host preinitializes abi and capacity. Never throw across the ABI.
   Calls for one instance are serialized but may move between threads. */
typedef int32_t (*AxileInitV1)(AxilePluginV1 *);
AXILE_EXPORT int32_t axile_plugin_init(AxilePluginV1 *);
#ifdef __cplusplus
}
#endif
#endif
