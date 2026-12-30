#ifndef AXILE_BROKER_H
#define AXILE_BROKER_H

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

/* v6 separates submission acknowledgements from venue snapshots.
   Rebuild the host and all brokers together. */
#define AX_BROKER_ABI 6u

/* Optional axile_broker_trace_link_v1 export, independent of the AxHost layout.
   The scope invokes body(data) exactly once, synchronously on the same thread.
   Neither the closure nor its data may escape or unwind across the ABI. */
typedef void (*AxTraceBody)(void *data);
typedef void (*AxTraceScope)(AxTraceBody body, void *data);

/* UTF-8, borrowed for the call only. NULL is allowed only for an empty slice. */
typedef struct { const uint8_t *data; size_t len; } AxStr;

/* axile_broker_trace_build_v1 returns a static 32-hex-digit module id.
   Unversioned extensions can still trade. Their records are not collected. */
typedef AxStr (*AxTraceBuild)(void);
/* The host passes the validated build id back once, independent of the trading ABI.
   Layouts and field arrays are borrowed. The scalar tags below are AXTRACE4 wire tags.
   Numbers use their bit pattern in bits. For strings and bytes use data. */
enum {
    AX_TRACE_NULL, AX_TRACE_BOOL, AX_TRACE_U64, AX_TRACE_I64,
    AX_TRACE_F32, AX_TRACE_F64, AX_TRACE_UTF8, AX_TRACE_BYTES
};
enum { AX_TRACE_MAX_FIELDS = 31 };
/* A pending query may resume on an SDK thread. Copy only this process-local
   identity. The caller owns the request until all matching replies finish. */
typedef struct { uint64_t context, leg; } AxTraceContext;
typedef AxTraceContext (*AxTraceCapture)(void);
typedef struct { uint32_t site; AxStr types; AxTraceContext owner; } AxTraceLayout;
typedef struct { uint64_t bits; AxStr data; } AxTraceValue;
/* A miss on a resumed task suppresses its completion marker. This return
   value is for the adapter only and never changes a broker decision. */
typedef bool (*AxTraceWrite)(uint64_t hi, uint64_t lo, const AxTraceLayout *, const AxTraceValue *);
/* Independent maintenance (for example, a renewal) gets one ordinary
   Context. There is no live writer or heap handle to release on cancellation. */
typedef void (*AxTraceComplete)(uint64_t context);
typedef struct { uint64_t context; AxTraceComplete complete; } AxTraceTask;
typedef AxTraceTask (*AxTraceOpen)(void *host);
typedef void (*AxTraceLink)(uint64_t hi, uint64_t lo, AxTraceWrite write, AxTraceScope scope,
                            AxTraceCapture capture, AxTraceOpen open_task);

typedef struct {
    /* For Chinese futures and options symbol is the local contract code.
       Preserve decimal strikes. Only instrument includes the exchange prefix. */
    AxStr symbol, direction, order_type; /* BUY/SELL, LIMIT/MARKET */
    double volume, price;
    AxStr offset; /* open, close, close_today, close_yesterday */
    AxStr position_side; /* LONG or SHORT in position-side mode, empty otherwise */
    uint8_t reduce_only; /* closing intent in position-side mode */
    AxStr instrument; /* exchange-qualified key, when available */
    double tick;
    AxStr execution_id;
} AxOrderRequest;

/* Identity fields are unique UTF-8 pairs. Preserve spaces and empty values.
   NULL with zero count means absent. A non-NULL empty slice means {}.
   All arrays, keys and values are borrowed only for the call. */
typedef struct { AxStr key, value; } AxIdentityField;
typedef struct { const AxIdentityField *fields; size_t count; } AxIdentity;


typedef struct {
    AxStr symbol, order_id, event_id;
    AxIdentity identity;
} AxCancelRequest;

typedef struct {
    AxStr symbol, order_id, direction, order_type;
    double volume, price, filled_volume, avg_price;
    AxStr status; /* SUBMITTED PENDING PARTIALLY_FILLED FILLED CANCELED REJECTED EXPIRED UNKNOWN */
    AxStr offset, position_side, client_order_id;
    AxStr trading_day, exchange_id, exchange_order_id;
    AxStr create_time, update_time, exchange_time; /* ISO 8601 */
    AxIdentity identity;
    AxStr native_symbol, message, account_id;
} AxOrder;

/* Submission accepted without a venue order snapshot. */
typedef struct {
    AxStr symbol, order_id, client_order_id, exchange_order_id;
    AxStr trading_day, native_symbol;
    AxIdentity identity;
} AxOrderIdentity;

typedef struct {
    AxStr symbol, order_id, trade_id, direction, offset, trade_time; /* trade_time required, ISO 8601 */
    double volume, price;
    AxStr trading_day, exchange_id, exchange_order_id, position_side, client_order_id;
    AxStr hedge_flag, offset_flag, commission_asset;
    double commission;
    uint8_t has_commission;
    double realized_pnl;
    uint8_t has_realized_pnl;
    int64_t timestamp_ms;
    AxStr quote_asset;
    AxStr native_symbol, account_id;
    double unit; /* optional multiplier for fills with no catalog entry */
    uint8_t weak_identity;
} AxTrade;

/* Optional axile_broker_trade_maker_v1 export. Only call it synchronously on
   the original row during AxHost.trade or AxCall.trades. Return 1 for an
   account maker fill, 0 for taker, -1 if unknown. Do not retain the row.
   This is independent of the buyer's role on the public market stream. */
typedef int32_t (*AxTradeMakerV1)(const AxTrade *);

/* Optional axile_broker_clock_advance_v1 export. The host calls this only
   when advancing a manual clock on a connected trading handle. May run
   concurrently with requests. Check deadlines without waiting for I/O. */
typedef void (*AxClockAdvanceV1)(void *handle, int64_t now_ms);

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
    /* Known volume is cumulative or the increment on this push. The host
       never counts a queried snapshot as a new increment. */
    uint8_t volume_unknown, cumulative;
    int64_t valid_until_us;
    double mark_price, last_trade_price, quote_to_base_rate;
} AxQuote;

/* Borrow AxCall until the enclosing API function returns. Serialize callbacks
   on a given call even when forwarding it to a vendor thread. All arrays and
   strings are copied by the receiver. Times ending in _ms or _us are Unix
   timestamps. No allocator, exception or panic may cross this boundary.

   Immediately before sending an order, cancellation or exercise invoke authorize once
   with the local order id if known. A nonzero result forbids sending. For a submission emit
   exactly one ack (identity only) or receipt (actual order snapshot). A cancellation can return one receipt
   or none. A receipt need not be the final state. On failure call error with
   {message} and return nonzero. Set order_rejected or cancel_rejected only
   for a definite rejection. Otherwise a failed submission after authorize
   is UNKNOWN. Set timed_out for an expired request. For rate limiting add
   limited_until (Unix milliseconds).
   Remove credentials and signatures from all error and trace fields. */
typedef struct {
    void *ctx;
    /* Call before each separately metered subrequest. Stop on nonzero.
       Omit the host's own charge for submission, cancellation, exercise or
       a single order/trade query. Retain any venue-specific limits. */
    int32_t (*meter)(void *, AxStr operation, AxStr symbol);
    int32_t (*authorize)(void *, AxStr order_id);
    void (*ack)(void *, const AxOrderIdentity *);
    void (*receipt)(void *, const AxOrder *);
    void (*orders)(void *, const AxOrder *, size_t count);
    void (*trades)(void *, const AxTrade *, size_t count);
    void (*quotes)(void *, const AxQuote *, size_t count);
    void (*result)(void *, AxStr json);
    void (*error)(void *, AxStr json);
} AxCall;

/* Required, read-only rows borrowed only until callback return. Copy any
   retained data, including symbol. Nonempty symbol, positive Unix milliseconds
   and positive finite price/quantity. Market trades are not account fills. */
typedef struct {
    AxStr symbol;
    int64_t timestamp_ms; /* event time */
    double price;
} AxMark;

typedef struct {
    AxStr symbol;
    int64_t timestamp_ms; /* trade time */
    double price, quantity;
    uint8_t is_maker; /* 1 if buyer is maker, 0 otherwise */
} AxMarketTrade;

/* Absolute values for changed rows only. Amount is signed, zero clears
   the indicated side. Entry price is positive when present. */
#define AX_WALLET_NET 0u
#define AX_WALLET_LONG 1u
#define AX_WALLET_SHORT 2u
typedef struct {
    AxStr asset;
    double balance;
} AxWalletBalance;

typedef struct {
    AxStr symbol, quote_asset;
    double amount, entry_price;
    uint8_t side; /* AX_WALLET_* */
    uint8_t has_entry_price; /* 0: ignore entry_price, 1: present */
} AxWalletPosition;

/* Borrow both arrays and their nonempty UTF-8 strings until callback return.
   Counts are elements. Either array may be empty (NULL only for zero count).
   Numbers must be finite. Both arrays share one transaction and timestamp. */
typedef struct {
    const AxWalletBalance *balances;
    size_t balance_count;
    const AxWalletPosition *positions;
    size_t position_count;
    int64_t timestamp_ms; /* positive Unix transaction time */
    uint8_t is_order; /* 1 for order-related changes, otherwise 0 */
} AxWalletUpdate;

/* Valid through destroy(). Callbacks may run on foreign threads, including
   before send_order returns. A nonzero callback result is failure. Use the
   same order and trade identifiers in callbacks and query results.

   event names and JSON payloads
     step {id,status,details}     trading_day {day: "YYYYMMDD"}
     disconnected, uncertain {message}
     cancel_rejected {event_id?,symbol,order_id,message}
     observation {status,observed_at,kind,...}
     invalidate, market_changed, clear_books, clear_trades null
     clear_marks symbol or null
   Publish trading_day before returning from connect when the venue supplies it. */
typedef struct {
    void *ctx;
    int64_t (*now_ms)(void *);
    int32_t (*order)(void *, const AxOrder *);
    int32_t (*trade)(void *, const AxTrade *, const AxOrder *optional_order);
    int32_t (*quote)(void *, const AxQuote *);
    int32_t (*event)(void *, AxStr name, AxStr json);
    /* catalog {symbols} returns local instrument metadata. Simulated accounts
       can read signal_parameters {symbols}, signal_quotes
       {symbols,starts,include_depth_ids?} and signal_contract
       {symbol,mark,rate,params}. The signal_quotes lookup returns a map
       of symbol to quote with follow_events and, when requested and
       provided by the source, depth_id. signal_restore null
       returns saved assets or null. signal_save accepts settled assets.
       The host binds all storage and sources to the current account.
       Supply result/error callbacks on the scoped call. */
    int32_t (*lookup)(void *, AxStr name, AxStr params, const AxCall *call);
    int32_t (*mark)(void *, const AxMark *);
    int32_t (*market_trade)(void *, const AxMarketTrade *);
    int32_t (*wallet)(void *, const AxWalletUpdate *);
} AxHost;

/* request receives a UTF-8 operation and a JSON argument (null if unused).
   Return 0 on success. Emit rows through orders, trades or quotes in zero or
   more batches. Use result once for a JSON return value. Unsupported requests
   must fail rather than reporting an empty position or order collection.

   A broker.json with {"adapter":"<id>"} supplies multiple broker types.
   Before create, adapters receive request(NULL, operation, args, call).
   Only result/error are available. These operations never open a session.
   manifest null -> array of broker.json objects for the adapter catalog
   manifest broker_type -> matching broker.json object or JSON null
   validate_config {broker_type,account_config} -> normalized account_config
   validate_schedule {broker_type,target,market,settings} -> normalized settings
   algorithm_scopes {broker_type,codes} -> normalized keys in input order
     Only for adapters declaring custom_algorithm_scopes:true. The host
     checks algorithm_scope.pattern and handles standard futures and
     uppercase_symbols normalization without an additional request.

   connect {login,validation?} for a trading session. For a public session,
   the host calls market_connect null once after create, before any queries.
   state null -> {connected,revision,recovering,market_status,account_mark,
                  split_positions,parameter_model}
     Increment revision on reconnection so the host can reconcile again.
   assets {refresh?,execution_id?} -> one of
     {cash:{total,available,currency,trading_day,commission?}} with a separate
     positions request, {snapshot:BasisRow} or {wallet:[snapshot,funds,details]}.
     A simulated liquidation may use {liquidation:BasisRow} outside refresh.
     wallet funds has 5 fields. BasisRow[0][6] has 10 fields. The last field
     in both is required: null for converted cash (including a real zero),
     or [original_available,currency] if conversion is unavailable. In the
     latter case the numeric available field must be zero.
     refresh allows a cash-only result. With a full snapshot send all trades
     for the trading day, including trades(ctx, NULL, 0) for a verified empty
     set. Omit trades only for synchronous matching without a fill snapshot.
   positions null -> [{symbol,long,volume,today_volume,frozen,exchange_id,
     trading_day,hedge_flag?,position_cost?,position_profit?,commission?,
     previous_settlement_price?,open_volume?,open_amount?,close_volume?,close_amount?}]
     Include flat rows with today's fees or turnover. Missing numeric values
     are null. Only send public business fields, never account identifiers.
   order, open_orders, recent_orders {symbol,order_id} -> orders
   order_trades, recent_trades {symbol,order_id} -> trades
     A null filter means all symbols or orders in the current session,
     except recent_trades on brokers declaring metered_recent_trades: true.
     For those brokers recent_trades requires one explicit symbol. The host
     charges the first lookup. Meter each additional page before requesting it.
   metered_recent_trades null or discovery -> trades for all symbols
     A complete unfiltered recent_orders query may also return
     {trade_discovery: discovery} via result. During that same combined
     query the host passes this opaque value back to the same broker.
     Use one cutoff for both windows. With null, discover independently.
     Required for brokers declaring metered_recent_trades: true. The host
     makes no initial charge. Call meter before each discovery request and
     before every trade lookup, including the first, with its actual symbol.
     Stop when meter denies a request. An empty discovery set is distinct
     from null and must not repeat the order query.
   quotes, subscribe {symbols,contracts,timeout?,valuation?} -> quotes
     contracts maps symbols to {exchange,tick,multiplier}. timeout is in seconds.
     Public sessions must return quotes via AxCall.quotes. A trading session
     may push initial books via AxHost.quote before subscribe returns.
     A subscribe with valuation:true replaces the symbols needed
     for position valuation. Other account subscriptions request execution feeds.
     An empty list releases the corresponding demand, even after failure.
     Keep any feeds needed by the other use. No metering on release.
   select_equity [symbols] or null -> bool. Replace the set of symbols needed
     for real-time equity. Null clears it. Return true if updates are active.
     For mark-based valuation, send positive mark prices, clear_marks for
     removed symbols and clear_marks null on stream loss. On reconnect
     restore subscriptions without waiting for the host to repeat them.
   require_market_trades symbol -> success only after subscription is confirmed.
     Trades pushed during confirmation count from the first read.
     Participation uses quote volume when known. For books without volume,
     deliver market_trade events. Emit clear_books or clear_trades on loss
     of the respective stream to invalidate incomplete increments.
   instruments {keys,by_product} -> Instrument[] (account.proto)
   instrument_rules [symbols] -> {symbol:{multiplier,tick?,quantity_step?,
     min_quantity?,max_quantity?,min_reduce_quantity?,min_notional?,quote_asset?,
     market_quantity_step?,market_min_quantity?,market_max_quantity?,tradable?}}
     A market step selects the market bounds instead of the limit bounds.
     A linear contract may provide a separate minimum for closing orders.
     When omitted, min_quantity applies to both legs. Quantity steps and
     opening constraints still apply.
   Optional operations depend on the installed descriptor. Settlement venues
   can supply statement(day), cash_flows(null), margin_rates, commission_rates,
   signal_rates({symbol,exchange}), exercise({symbol,exchange,action,volume})
   and query_exercise(order_ref). Both exercise requests return {order_ref,status}.
   income_start null -> earliest date, income day -> Income[] (account.proto)
   history_trades [orders] -> fills
     Each order carries known_fills keyed by trade ID with {volume,price}.
     Verify all known fills against the complete order, then return only
     missing fills. Do not supplement an order with conflicting evidence.
   history_prices {symbol,closes,currency?} -> {close_ms:price}, closes in ms
   simulation_rules null -> {hedge,rows:[{symbol,leverage,isolated,tiers,instrument}],failures:[{symbol,reason,action}]}
     on explicit import from a trading session with simulation_import.
   signal_hold [symbols] retains public valuation streams between executions.
   signal_subscribe {symbols} selects execution depth and trade streams.
   signal_parameters {symbols,fee_bps,tiers,instruments,overrides?} on a market-only session with
     independent_parameters. instruments holds the imported tick, step, minimum,
     maximum, notional, liquidation and bound for each symbol. overrides maps symbols to {fee_bps,leverage,isolated}.
     tiers maps a symbol or "*" to ordered rows
     {cap,rate,leverage}. Rates are fractions, caps are in quote units.
   signal_quotes {symbols,starts,include_depth_ids?} -> quotes via AxCall.quotes
     and one result {"events":{...},"depth_ids":{...}}. Both maps are
     required, even for an empty symbols list. starts maps symbols to the
     exclusive start in milliseconds. events maps a symbol to a list of
     [timestamp_ms,mark_price,funding_rate_or_null]. Omit the symbol if
     history was not supplied. An empty list confirms no events.
     Only fill depth_ids when include_depth_ids is true and native book
     identifiers are available. Values are positive signed 64-bit integers,
     independent of quote timestamps.
   signal_contract {symbol,mark,rate,params} -> simulation contract terms

   The API table lives for the library lifetime. Each handle owns one session.
   Requests can overlap. The host drains calls before destroy, which must stop
   and join all event producers before returning. No exceptions cross the ABI. */
typedef struct {
    uint32_t abi_version, struct_size;
    /* config is {broker_type,account_config,account_id?,market?,market_only?}.
       Public prices only receive the declared market_fields. income_start and
       signal_contract use an empty account_config. Never resolve a filename
       or module from account input. On failure return NULL. Configuration
       errors can report code "CONNECTION.INVALID_CONFIG" for draft editing. */
    void *(*create)(const AxHost *, AxStr config, const AxCall *);
    void (*destroy)(void *);
    int32_t (*request)(void *, AxStr name, AxStr params, const AxCall *);
    int32_t (*send_order)(void *, const AxOrderRequest *, const AxCall *);
    int32_t (*send_cancel)(void *, const AxCancelRequest *, const AxCall *);
    /* Plugin sizeof values, verified by the loader before any API call. */
    uint32_t host_size, mark_size, market_trade_size;
    uint32_t wallet_update_size, wallet_balance_size, wallet_position_size;
    uint32_t order_size, trade_size, cancel_size;
    uint32_t identity_size, identity_field_size;
} AxBrokerApi;

#ifdef _WIN32
#define AX_EXPORT __declspec(dllexport)
#else
#define AX_EXPORT __attribute__((visibility("default")))
#endif
typedef const AxBrokerApi *AxBrokerInit(void);
AX_EXPORT AxBrokerInit axile_broker_init;

#ifdef __cplusplus
}
#endif
#endif
