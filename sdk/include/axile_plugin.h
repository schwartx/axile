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
enum AxileResult { AX_OK=0, AX_INVALID=-1, AX_STALE=-2, AX_UNSUPPORTED=-3, AX_FAILED=-4 };
enum AxileOperation { AX_START=0, AX_QUOTE=1, AX_PROGRESS=2, AX_ORDER=3, AX_LIMIT=4, AX_MARKET=5,
       AX_CANCEL=6, AX_PREPARE_REPLACE=7, AX_REPLACE=8, AX_WAIT_ORDER=9,
       AX_WAIT_QUOTE=10, AX_TIMER=11, AX_TRADE=12, AX_TRACE=13, AX_FINISH=14 };
/* UTF-8 spans are borrowed for one call. Fixed strings are NUL-terminated.
   A zero quantity means all available. Deadlines are absolute host monotonic seconds.
   A replacement refers to the original logical order handle. */
typedef struct { const uint8_t *data; size_t len; } AxileBytes;
typedef struct {
    uint32_t size, op;
    uint64_t handle;
    double deadline, quantity, price;
    uint32_t market, or_quote, blocked;
    char code[96], message[512];
    uint64_t request_id; /* nonzero for submit, ignored by legacy request */
    uint32_t quote_scope; /* use a different slot per independent decision */
} AxileRequestV1;
typedef struct {
    uint32_t size, op;
    uint64_t ticket, handle;
    double now, start, tick, bid, ask, last;
    double price, initial_price, quantity, filled, pending, remaining, available;
    double initial, target, position[5], retry_after;
    uint32_t buy, closing, clearing, book_valid, confirmed, finished, blocked;
    char status[32], code[96], message[512];
    uint64_t request_id; /* zero on START, otherwise echoes submit's id */
    uint32_t quote_scope;
} AxileEventV1;
/* The token is valid only during this on_event on its calling thread.
   request is the original single-action API (ticket echoes token).
   For concurrent use check host size, then submit distinct nonzero instance-local
   ids. Results are serialized in driver order, never delivered inline. withdraw
   suppresses an undelivered result, including one queued in the same batch.
   It does not cancel a resting order. Unknown ids return AX_STALE. AX_FINISH
   ends the instance and withdraws all outstanding requests. Do not mix APIs. */
typedef struct {
    uint32_t abi, size;
    int32_t (*request)(uint64_t token, const AxileRequestV1 *);
    int32_t (*extension)(uint64_t token, uint32_t id, uint32_t version, const void **out);
    int32_t (*submit)(uint64_t token, const AxileRequestV1 *);
    int32_t (*withdraw)(uint64_t token, uint64_t request_id);
} AxileHostV1;
typedef struct {
    uint32_t abi, size;
    AxileBytes id, version; /* immutable until library unload */
    int32_t (*validate)(AxileBytes params);
    void *(*create)(AxileBytes params, AxileBytes symbol, AxileBytes rules);
    int32_t (*on_event)(void *, const AxileHostV1 *, uint64_t token, const AxileEventV1 *);
    void (*stop)(void *);
    void (*destroy)(void *);
} AxilePluginV1;
/* Host preinitializes abi and capacity. Never throw across the ABI.
   Calls for one instance are serialized but may move between threads. */
typedef int32_t (*AxileInitV1)(AxilePluginV1 *);
AXILE_EXPORT int32_t axile_plugin_init(AxilePluginV1 *);
#ifdef __cplusplus
}
#endif
#endif
