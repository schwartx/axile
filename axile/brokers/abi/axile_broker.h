#ifndef AXILE_BROKER_H
#define AXILE_BROKER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define AX_BROKER_ABI 1u

/* UTF-8, borrowed for the call only. NULL is allowed only for an empty slice. */
typedef struct { const uint8_t *data; size_t len; } AxStr;

typedef struct {
    AxStr symbol, direction, order_type; /* BUY/SELL, LIMIT/MARKET */
    double volume, price;
    AxStr offset, position_side;
    uint8_t reduce_only;
    AxStr instrument; /* exchange-qualified key, when available */
    double tick;
    AxStr execution_id;
} AxOrderRequest;

typedef struct {
    AxStr symbol, order_id, event_id;
    AxStr identity; /* optional JSON object returned with the order */
} AxCancelRequest;

typedef struct {
    AxStr symbol, order_id, direction, order_type;
    double volume, price, filled_volume, avg_price;
    AxStr status; /* SUBMITTED PENDING PARTIALLY_FILLED FILLED CANCELED REJECTED EXPIRED UNKNOWN */
    AxStr offset, position_side, client_order_id;
    AxStr trading_day, exchange_id, exchange_order_id;
    AxStr create_time, update_time, exchange_time; /* ISO 8601 */
    AxStr identity, raw; /* optional JSON objects */
    AxStr native_symbol, message, account_id;
} AxOrder;

typedef struct {
    AxStr symbol, order_id, trade_id, direction, offset, trade_time;
    double volume, price;
    AxStr trading_day, exchange_id, exchange_order_id, position_side, client_order_id;
    AxStr hedge_flag, offset_flag, commission_asset;
    double commission;
    uint8_t has_commission;
    int64_t timestamp_ms;
    AxStr quote_asset, raw;
    AxStr native_symbol, account_id;
    double unit; /* optional multiplier for fills with no catalog entry */
    uint8_t weak_identity;
} AxTrade;

typedef struct { double price, volume; } AxLevel;
typedef struct {
    AxStr symbol, exchange_id;
    double last_price, volume, turnover, lower_limit, upper_limit, pre_settlement;
    const AxLevel *bids;
    size_t bid_count;
    const AxLevel *asks;
    size_t ask_count;
    int64_t timestamp_ms;
    AxStr trading_day, action_day, update_time;
    int32_t millisec;
    double price_tick, volume_multiple;
    AxStr source, time_basis, price_basis, native_symbol;
    uint8_t volume_unknown, cumulative;
    int64_t valid_until_us;
    double mark_price, last_trade_price, quote_to_base_rate;
} AxQuote;

/* Borrow AxCall until the enclosing API function returns. Serialize callbacks
   on a given call even when forwarding it to a vendor thread. All arrays and
   strings are copied by the receiver. Times ending in _ms or _us are Unix
   timestamps. No allocator, exception or panic may cross this boundary.

   Immediately before sending an order or cancellation invoke authorize once
   with the local order id if known. A nonzero result forbids sending. Emit a
   single receipt for a submitted order. It need not be the final state.
   On failure call error with {message} and return nonzero. Set order_rejected
   only for a definite rejection. Otherwise a failed submission after authorize
   is UNKNOWN. For rate limiting add limited_until (Unix milliseconds).
   Remove credentials and signatures from all error and raw fields. */
typedef struct {
    void *ctx;
    /* Before each separately metered API request within a composite operation. */
    int32_t (*meter)(void *, AxStr operation, AxStr symbol);
    int32_t (*authorize)(void *, AxStr order_id);
    void (*receipt)(void *, const AxOrder *);
    void (*orders)(void *, const AxOrder *, size_t count);
    void (*trades)(void *, const AxTrade *, size_t count);
    void (*quotes)(void *, const AxQuote *, size_t count);
    void (*result)(void *, AxStr json);
    void (*error)(void *, AxStr json);
} AxCall;

/* Valid through destroy(). Callbacks may run on foreign threads, including
   before send_order returns. A nonzero callback result is failure. Use the
   same order and trade identifiers in callbacks and query results.

   event names and JSON payloads
     step {id,status,details}     trading_day {day: "YYYYMMDD"}
     disconnected, uncertain {message}
     cancel_rejected {event_id,symbol,order_id,message}
     observation {status,observed_at,kind,...}
     invalidate, market_changed, clear_books null
     market_trade [symbol,timestamp_ms,price,volume,is_maker]
     mark [symbol,price,timestamp_ms]    clear_marks symbol or null
     wallet [balances,positions,timestamp_ms,is_order]
   Publish trading_day before returning from connect when the venue supplies it. */
typedef struct {
    void *ctx;
    int64_t (*now_ms)(void *);
    int32_t (*order)(void *, const AxOrder *);
    int32_t (*trade)(void *, const AxTrade *, const AxOrder *optional_order);
    int32_t (*quote)(void *, const AxQuote *);
    int32_t (*event)(void *, AxStr name, AxStr json);
    /* Scoped read of catalog or signal_parameters for a simulated account.
       Only result/error callbacks on the supplied call are used. */
    int32_t (*lookup)(void *, AxStr name, AxStr params, const AxCall *call);
} AxHost;

/* request receives a UTF-8 operation and a JSON argument (null if unused).
   Return 0 on success. Emit rows through orders, trades or quotes in zero or
   more batches. Use result once for a JSON return value. Unsupported requests
   must fail rather than reporting an empty position or order collection.

   connect {login,validation?} or market_connect null for a public session
   state null -> {connected,revision,recovering,market_status,account_mark,
                  split_positions,parameter_model}
   assets {refresh?,execution_id?} -> one of
     {cash:{total,available,currency,trading_day,commission?}} with a separate
     positions request, {snapshot:BasisRow} or {wallet:[snapshot,funds,details]}.
     refresh allows a cash-only result. Include concurrent fills with trades.
   order, open_orders, recent_orders {symbol,order_id} -> orders
   order_trades, recent_trades {symbol,order_id} -> trades
     A null filter means all symbols or orders in the current session.
   quotes, subscribe {symbols,contracts,timeout?} -> quotes
     contracts maps symbols to {exchange,tick,multiplier}. timeout is in seconds.
   instruments {keys,by_product} -> Instrument[] (account.proto)
   instrument_rules [symbols] -> per-symbol rules
   Optional operations depend on the installed descriptor. Settlement venues
   can supply statement(day), cash_flows(null), margin_rates, commission_rates,
   signal_rates({symbol,exchange}), exercise and query_exercise. Historical
   venues can supply income_start(null), income(day), history_trades(orders),
   history_prices({symbol,closes,currency?}), signal_quotes and signal_contract.

   The API table lives for the library lifetime. Each handle owns one session.
   Requests can overlap. The host drains calls before destroy, which must stop
   and join all event producers before returning. No exceptions cross the ABI. */
typedef struct {
    uint32_t abi_version, struct_size;
    /* config is {broker_type,account_config,account_id?,market?,market_only?}.
       Public sessions only receive the declared market_fields. Never resolve a
       filename or module from account input. On failure return NULL. */
    void *(*create)(const AxHost *, AxStr config, const AxCall *);
    void (*destroy)(void *);
    int32_t (*request)(void *, AxStr name, AxStr params, const AxCall *);
    int32_t (*send_order)(void *, const AxOrderRequest *, const AxCall *);
    int32_t (*send_cancel)(void *, const AxCancelRequest *, const AxCall *);
} AxBrokerApi;

#ifdef _WIN32
#define AX_EXPORT __declspec(dllexport)
#else
#define AX_EXPORT __attribute__((visibility("default")))
#endif
AX_EXPORT const AxBrokerApi *axile_broker_init(void);

#ifdef __cplusplus
}
#endif
#endif
