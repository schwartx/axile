/* Compile against the public header alone. Request a passive limit, observe
 * one trade (or timeout), then cancel only if the logical order is still open. */
#include "axile_plugin.h"
#include <stdlib.h>
#include <string.h>

typedef struct { uint64_t order, last_token; double deadline; } State;
static int32_t validate(AxileBytes params, char *error, size_t capacity) { (void)error; (void)capacity; return params.len ? AX_OK : AX_INVALID; }
static void *create(AxileBytes params, AxileBytes symbol, AxileBytes rules) {
    (void)params; (void)rules;
    return symbol.len ? calloc(1, sizeof(State)) : NULL;
}
static int32_t step(void *instance, const AxileHostV1 *host, uint64_t token, const AxileEventV1 *e, AxileBytes json) {
    (void)json;
    State *s = instance;
    if (host->abi != AXILE_ABI || host->size < sizeof(*host) || e->size < sizeof(*e)) return AX_INVALID;
    AxileRequestV1 r = {0};
    r.size = sizeof(r);
    r.request_id = e->request_id + 1;
    /* A token from the previous callback must never enqueue another action. */
    if (s->last_token && host->submit(s->last_token, &r, (AxileBytes){0}) != AX_STALE) return AX_FAILED;
    s->last_token = token;
    r.handle = s->order;
    r.deadline = s->deadline;
    if (e->code[0]) {
        r.op = AX_FINISH;
        memcpy(r.code, e->code, sizeof(r.code));
        memcpy(r.message, e->message, sizeof(r.message));
        r.blocked = e->blocked;
    } else switch (e->op) {
        case AX_START:
            s->deadline = e->now + 1;
            r.op = AX_QUOTE;
            break;
        case AX_QUOTE:
            if (!e->book_valid) return AX_FAILED;
            r.op = AX_LIMIT;
            r.quote_id = e->quote_id;
            r.price = e->buy ? e->bid : e->ask;
            break;
        case AX_LIMIT:
            s->order = e->handle;
            /* Stop waiting on the first trade or a shorter timer. */
            r.op = AX_TRADE;
            r.request_id = 10;
            if (host->submit(token, &r, (AxileBytes){0}) != AX_OK) return AX_FAILED;
            r.request_id = 11;
            r.op = AX_TIMER;
            r.deadline = s->deadline - 0.25;
            break;
        case AX_TIMER:
        case AX_TRADE:
            if (host->withdraw(token, e->request_id == 10 ? 11 : 10) != AX_OK) return AX_FAILED;
            r.request_id = 12;
            r.op = AX_ORDER;
            break;
        case AX_ORDER:
            r.op = e->pending > 0 ? AX_CANCEL : AX_FINISH;
            r.deadline = e->now + 1;
            break;
        case AX_CANCEL:
            r.op = AX_FINISH;
            break;
        default: return AX_INVALID;
    }
    int32_t rc = host->submit(token, &r, (AxileBytes){0});
    /* submit has already captured its own copy, even before on_event returns. */
    if (e->quote_id && host->quote_release(token, e->quote_id) != AX_OK) return AX_FAILED;
    return rc;
}
static void stop(void *instance) { (void)instance; }
AXILE_EXPORT int32_t axile_plugin_init(AxilePluginV1 *out) {
    if (!out || out->abi != AXILE_ABI || out->size < sizeof(*out)) return AX_INVALID;
    *out = (AxilePluginV1){
        AXILE_ABI, sizeof(*out),
        {(const uint8_t *)"example.passive", sizeof("example.passive")-1},
        {(const uint8_t *)"1.0.0", 5},
        validate, create, step, stop, free
    };
    return AX_OK;
}
