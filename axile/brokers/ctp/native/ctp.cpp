#include "session.hpp"
#include <algorithm>

namespace ctp {
struct Identity {
    string id, json, system;
    Identity(const string &day, int front, int session, const string &ref, const string &sys = "",
             const string &exchange = "")
        : system(trimmed(sys)) {
        // 撤单保留原始系统号。成交关联使用去掉两端空格的系统号。
        Json key{{"order_sys_id", sys}, {"exchange_id", exchange}};
        auto local = trimmed(ref);
        if (front > 0 && !local.empty()) {
            // SessionID 是有符号整数，0 也是有效会话号。
            key["front_id"] = std::to_string(front);
            key["session_id"] = std::to_string(session);
            key["order_ref"] = ref;
            id = day + ":" + std::to_string(front) + ":" + std::to_string(session) + ":" + local;
        } else {
            if (exchange.empty() || system.empty())
                throw Error("CTP 委托缺少可核对的会话或交易所身份");
            id = day + ":sys:" + exchange + ":" + system;
        }
        json = key.dump();
    }
};

struct Broker final : Connection, CThostFtdcTraderSpi {
    MdSpi md{*this};
    using Connection::Connection;
    ~Broker() {
        closed = true;
        if (market) {
            market->RegisterSpi(nullptr);
            market->Release();
        }
        if (trader) {
            trader->RegisterSpi(nullptr);
            trader->Release();
        }
    }

    void OnFrontConnected() override {
        std::lock_guard guard(mutex);
        trader_front = true;
        updated.notify_all();
    }
    void OnFrontDisconnected(int) override { disconnect("CTP 交易前置已断开"); }
    void OnRspAuthenticate(CThostFtdcRspAuthenticateField *, Info *e, int id, bool last) override {
        receive([&] { return acknowledge(id, e, last); });
    }
    void OnRspError(Info *e, int id, bool last) override {
        receive([&] {
            acknowledge(id, e, last);
            return cancel_error(id, e);
        });
    }
    void OnRspUserLogin(CThostFtdcRspUserLoginField *p, Info *e, int id, bool last) override {
        receive([&] {
            if (!p || (e && e->ErrorID))
                return acknowledge(id, e, last);
            {
                std::lock_guard lock(mutex);
                if (!pending(id))
                    return 0;
                const auto trading = field(p->TradingDay);
                const auto max = trimmed(field(p->MaxOrderRef));
                if (trading.size() != 8 || max.size() > 12 ||
                    max.find_first_not_of("0123456789") != string::npos)
                    return -1;
                front = p->FrontID;
                session = p->SessionID;
                day = trading;
                ref = (max.empty() ? 0 : std::stoll(max)) + 1;
            }
            // 先让宿主切换交易日，再唤醒登录请求或接收首批回报。
            if (event("trading_day", {{"day", day}}))
                return -1;
            return acknowledge(id, e, last);
        });
    }
    void OnRspSettlementInfoConfirm(CThostFtdcSettlementInfoConfirmField *, Info *e, int id, bool last) override {
        receive([&] { return acknowledge(id, e, last); });
    }

#define QUERY(name, target, row)                                                                                  \
    void OnRspQry##name(CThostFtdc##name##Field *p, Info *e, int id, bool last) override {                        \
        receive([&] {                                                                                             \
            return complete(id, e, last, [&](Reply &r) {                                                          \
                if (p)                                                                                            \
                    r.target.push_back(row);                                                                       \
            });                                                                                                   \
        });                                                                                                       \
    }
    QUERY(SettlementInfoConfirm, rows, fields(*p))
    QUERY(InstrumentCommissionRate, rows, fields(*p))
    QUERY(InstrumentMarginRate, rows, fields(*p))
    QUERY(ExchangeMarginRate, rows, fields(*p))
    QUERY(TradingAccount, rows, fields(*p))
    QUERY(TransferSerial, rows, fields(*p))
    QUERY(InvestorPosition, rows, fields(*p))
    QUERY(SettlementInfo, documents, *p)
    QUERY(Instrument, instruments, *p)
    QUERY(DepthMarketData, quotes, *p)
    QUERY(Order, orders, *p)
    QUERY(Trade, trades, *p)
#undef QUERY

    void OnRtnOrder(Order *p) override {
        if (p)
            receive([&] { return report(*p); });
    }
    int report(const Order &r, const AxCall *call = nullptr, const string &target = "", bool pending = false) {
        const auto trading = r.TradingDay[0] ? field(r.TradingDay) : day;
        Identity key(trading, r.FrontID, r.SessionID, field(r.OrderRef), field(r.OrderSysID), field(r.ExchangeID));
        if (!target.empty() && key.id != target)
            return 0;
        const string_view state = status(r);
        if (pending && state != "SUBMITTED" && state != "PENDING" && state != "PARTIALLY_FILLED" &&
            state != "UNKNOWN")
            return 0;
        auto created = iso(field(r.InsertDate), field(r.InsertTime));
        auto reason = utf8(field(r.StatusMsg));
        auto raw = Json{{"hedge_flag", field(r.CombHedgeFlag)},
                        {"native_order_type", field(r.OrderPriceType)},
                        {"submit_status", field(r.OrderSubmitStatus)},
                        {"status_msg", reason},
                        {"time_condition", field(r.TimeCondition)},
                        {"gtd_date", field(r.GTDDate)},
                        {"volume_condition", field(r.VolumeCondition)},
                        {"min_volume", r.MinVolume},
                        {"contingent_condition", field(r.ContingentCondition)},
                        {"stop_price", field(r.StopPrice)},
                        {"active_time", field(r.ActiveTime)},
                        {"suspend_time", field(r.SuspendTime)},
                        {"native_update_time", field(r.UpdateTime)},
                        {"cancel_time", field(r.CancelTime)},
                        {"order_local_id", field(r.OrderLocalID)},
                        {"force_close_reason", field(r.ForceCloseReason)}}
                       .dump();
        AxOrder o{};
        o.symbol = view(r.InstrumentID);
        o.order_id = view(key.id);
        o.identity = view(key.json);
        o.direction = direction(r.Direction);
        o.order_type = view(r.OrderPriceType == THOST_FTDC_OPT_LimitPrice ? "LIMIT" : "MARKET");
        o.volume = r.VolumeTotalOriginal;
        o.price = price(r.LimitPrice);
        o.filled_volume = r.VolumeTraded;
        o.status = view(state);
        o.message = view(reason);
        o.offset = view(offset(r.CombOffsetFlag[0]));
        o.trading_day = view(trading);
        o.exchange_id = view(r.ExchangeID);
        o.exchange_order_id = view(key.system);
        o.create_time = view(created);
        o.raw = view(raw);
        if (call) {
            call->orders(call->ctx, &o, 1);
            return 0;
        }
        return host.order(host.ctx, &o);
    }
    void OnRtnTrade(Trade *p) override {
        if (p)
            receive([&] { return report(*p); });
    }
    int report(const Trade &r, const AxCall *call = nullptr) {
        const auto sys = trimmed(field(r.OrderSysID)), at = iso(field(r.TradeDate), field(r.TradeTime));
        const auto raw = Json{{"order_ref", field(r.OrderRef)},
                              {"event_date", field(r.TradeDate)},
                              {"event_clock", field(r.TradeTime)}}
                             .dump();
        AxTrade t{};
        t.symbol = view(r.InstrumentID);
        t.trade_id = view(r.TradeID);
        t.direction = direction(r.Direction);
        const auto exchange = field(r.ExchangeID);
        const bool yesterday = r.OffsetFlag == THOST_FTDC_OF_Close && (exchange == "SHFE" || exchange == "INE");
        t.offset = view(yesterday ? "CLOSEYESTERDAY" : offset(r.OffsetFlag));
        t.trade_time = view(at);
        t.volume = r.Volume;
        t.price = r.Price;
        t.trading_day = r.TradingDay[0] ? view(r.TradingDay) : view(day);
        t.exchange_id = view(exchange);
        t.exchange_order_id = view(sys);
        t.hedge_flag = view(string_view(&r.HedgeFlag, 1));
        t.offset_flag = view(string_view(&r.OffsetFlag, 1));
        t.raw = view(raw);
        if (call) {
            call->trades(call->ctx, &t, 1);
            return 0;
        }
        return host.trade(host.ctx, &t, nullptr);
    }
    int rejected_order(const CThostFtdcInputOrderField *p, Info *e) {
        if (!e || !e->ErrorID)
            return 0;
        if (!p || !p->OrderRef[0] || !p->InstrumentID[0])
            return event("uncertain", {{"message", "CTP 拒单缺少委托身份"}});
        Identity key(day, front, session, field(p->OrderRef));
        auto reason = message(e);
        auto raw = Json{{"error_id", e->ErrorID}, {"error_msg", reason}}.dump();
        AxOrder o{};
        o.order_id = view(key.id);
        o.identity = view(key.json);
        o.symbol = view(p->InstrumentID);
        o.exchange_id = view(p->ExchangeID);
        o.direction = direction(p->Direction);
        o.order_type = view(p->OrderPriceType == THOST_FTDC_OPT_LimitPrice ? "LIMIT" : "MARKET");
        o.volume = p->VolumeTotalOriginal;
        o.price = price(p->LimitPrice);
        o.offset = view(offset(p->CombOffsetFlag[0]));
        o.status = view("REJECTED");
        o.message = view(reason);
        o.trading_day = view(day);
        o.raw = view(raw);
        return host.order(host.ctx, &o);
    }
    void OnRspOrderInsert(CThostFtdcInputOrderField *p, Info *e, int, bool) override {
        receive([&] { return rejected_order(p, e); });
    }
    void OnErrRtnOrderInsert(CThostFtdcInputOrderField *p, Info *e) override {
        receive([&] { return rejected_order(p, e); });
    }
    int cancel_error(int id, Info *e) {
        if (!e || !e->ErrorID)
            return 0;
        Cancel request;
        {
            std::lock_guard guard(mutex);
            auto it = cancellations.extract(id);
            if (it.empty())
                return 0;
            request = std::move(it.mapped());
        }
        return event("cancel_rejected", {{"event_id", request.event},
                                         {"symbol", request.symbol},
                                         {"order_id", request.order},
                                         {"message", message(e)}});
    }
    void OnRspOrderAction(CThostFtdcInputOrderActionField *p, Info *e, int id, bool) override {
        receive([&] { return cancel_error(id ? id : (p ? p->RequestID : 0), e); });
    }
    void OnErrRtnOrderAction(CThostFtdcOrderActionField *p, Info *e) override {
        receive([&] { return cancel_error(p ? p->RequestID : 0, e); });
    }
    int option_report(const string &ref, const Info *e, char result = 0, char submit = 0) {
        std::lock_guard guard(mutex);
        auto it = options.find(ref);
        if (it == options.end())
            return 0;
        auto &item = it->second;
        if (item.status != "submitted")
            return 0;
        if (result == THOST_FTDC_OER_OK)
            item.status = item.abandon ? "abandoned" : "executed";
        else if (result == THOST_FTDC_OER_Canceled)
            item.status = "cancelled";
        else if ((e && e->ErrorID) || submit == THOST_FTDC_OSS_InsertRejected ||
                 (result && result != THOST_FTDC_OER_NoExec && result != THOST_FTDC_OER_Unknown))
            item.status = "failed";
        return 0;
    }
    Json option_state(const string &reference) {
        std::lock_guard guard(mutex);
        return {{"order_ref", reference}, {"status", options.at(reference).status}};
    }
#define OPTION(type)                                                                                              \
    void OnRsp##type##Insert(CThostFtdcInput##type##Field *p, Info *e, int, bool) override {                      \
        if (p)                                                                                                    \
            receive([&] { return option_report(field(p->type##Ref), e); });                                       \
    }                                                                                                             \
    void OnErrRtn##type##Insert(CThostFtdcInput##type##Field *p, Info *e) override {                              \
        if (p)                                                                                                    \
            receive([&] { return option_report(field(p->type##Ref), e); });                                       \
    }                                                                                                             \
    void OnRtn##type(CThostFtdc##type##Field *p) override {                                                       \
        if (p)                                                                                                    \
            receive([&] {                                                                                         \
                if (event("invalidate", nullptr))                                                                  \
                    return -1;                                                                                    \
                if (p->FrontID != front || p->SessionID != session)                                               \
                    return 0;                                                                                     \
                return option_report(field(p->type##Ref), nullptr, p->ExecResult, p->OrderSubmitStatus);          \
            });                                                                                                   \
    }
    OPTION(ExecOrder)
    OPTION(OptionSelfClose)
#undef OPTION

    template <class T> void investor(T &r) {
        put(r.BrokerID, config.at("broker_id"));
        put(r.InvestorID, config.at("investor_id"));
    }
    template <typename Request>
    Reply ask(const AxCall &, const string &, int (Trader::*)(Request *, int), Request &, string_view symbol = {});
    void connect(const AxCall &, bool);
    Json prices(const AxCall &, const Json &, bool);
    Json handle(const AxCall &, const string &, const Json &);
    int order(const AxOrderRequest &r, const AxCall &call);
    int cancel(const AxCancelRequest &r, const AxCall &call);
};

static int report_error(const AxCall &call, const Error &e) noexcept {
    try {
        const auto message = e.data.dump();
        call.error(call.ctx, view(message));
    } catch (...) {
    }
    return -1;
}
int Broker::order(const AxOrderRequest &r, const AxCall &call) {
    if (!trader || lost || !market_up || ref == 0 || !std::isfinite(r.volume) || r.volume <= 0 ||
        r.volume > INT32_MAX || std::trunc(r.volume) != r.volume)
        throw std::invalid_argument("session or quantity");
    CThostFtdcInputOrderField req{};
    investor(req);
    put(req.UserID, config.at("investor_id"));
    put(req.InstrumentID, code(str(r.symbol)));
    const auto order_ref = next_ref();
    put(req.OrderRef, order_ref);
    const auto side = str(r.direction), type = str(r.order_type), flag = str(r.offset);
    if (side != "BUY" && side != "SELL")
        throw std::invalid_argument("direction");
    if (type != "LIMIT" && type != "MARKET")
        throw std::invalid_argument("order type");
    req.Direction = side == "BUY" ? THOST_FTDC_D_Buy : THOST_FTDC_D_Sell;
    req.OrderPriceType = type == "LIMIT" ? THOST_FTDC_OPT_LimitPrice : THOST_FTDC_OPT_AnyPrice;
    if (flag == "open")
        req.CombOffsetFlag[0] = THOST_FTDC_OF_Open;
    else if (flag == "close")
        req.CombOffsetFlag[0] = THOST_FTDC_OF_Close;
    else if (flag == "close_today")
        req.CombOffsetFlag[0] = THOST_FTDC_OF_CloseToday;
    else if (flag == "close_yesterday")
        req.CombOffsetFlag[0] = THOST_FTDC_OF_CloseYesterday;
    else
        throw std::invalid_argument("offset");
    req.CombHedgeFlag[0] = THOST_FTDC_HF_Speculation;
    req.LimitPrice = r.price;
    req.VolumeTotalOriginal = int(r.volume);
    req.TimeCondition = THOST_FTDC_TC_GFD;
    req.VolumeCondition = THOST_FTDC_VC_AV;
    req.MinVolume = 1;
    req.ContingentCondition = THOST_FTDC_CC_Immediately;
    req.ForceCloseReason = THOST_FTDC_FCC_NotForceClose;
    req.RequestID = ++sequence;
    Identity key(day, front, session, order_ref);
    AxOrder out{};
    out.order_id = view(key.id);
    out.identity = view(key.json);
    out.symbol = r.symbol;
    out.direction = r.direction;
    out.order_type = r.order_type;
    out.price = r.price;
    out.volume = r.volume;
    out.offset = view(offset(req.CombOffsetFlag[0]));
    out.status = view("SUBMITTED");
    out.trading_day = view(day);
    if (call.authorize(call.ctx, out.order_id))
        return -1;
    if (lost || !market_up)
        throw rejected(-1, "ReqOrderInsert");
    const auto rc = trader->ReqOrderInsert(&req, req.RequestID);
    if (rc)
        throw rejected(rc, "ReqOrderInsert");
    call.receipt(call.ctx, &out);
    return 0;
}

int Broker::cancel(const AxCancelRequest &r, const AxCall &call) {
    if (!trader || lost || ref == 0)
        throw std::logic_error("disconnected");
    const auto key = Json::parse(str(r.identity));
    CThostFtdcInputOrderActionField req{};
    investor(req);
    put(req.UserID, config.at("investor_id"));
    put(req.InstrumentID, code(str(r.symbol)));
    req.ActionFlag = THOST_FTDC_AF_Delete;
    if (key.contains("order_ref")) {
        put(req.OrderRef, key.at("order_ref"));
        req.FrontID = std::stoi(key.at("front_id").get<string>());
        req.SessionID = std::stoi(key.at("session_id").get<string>());
    } else {
        put(req.ExchangeID, key.at("exchange_id"));
        put(req.OrderSysID, key.at("order_sys_id"));
    }
    if (call.meter(call.ctx, view("cancel_order_ctp"), r.symbol))
        return -1;
    {
        std::lock_guard guard(mutex);
        req.RequestID = ++sequence;
        cancellations.emplace(req.RequestID, Cancel{str(r.event_id), str(r.symbol), str(r.order_id)});
        // 撤成回报只有委托号，保留最近的请求供迟到的拒绝定位。
        if (cancellations.size() > 512)
            cancellations.erase(cancellations.begin());
    }
    if (call.authorize(call.ctx, {})) {
        std::lock_guard guard(mutex);
        cancellations.erase(req.RequestID);
        return -1;
    }
    const auto rc = lost ? -1 : trader->ReqOrderAction(&req, req.RequestID);
    if (rc) {
        {
            std::lock_guard guard(mutex);
            cancellations.erase(req.RequestID);
        }
        throw rejected(rc, "ReqOrderAction");
    }
    return 0;
}

#include "queries.hpp"

static int failure(const AxCall *call) noexcept {
    call->error(call->ctx, view(R"({"message":"CTP 会话不可用或原生请求参数无效"})"));
    return -1;
}
static void *create(const AxHost *host, AxStr config, const AxCall *call) noexcept {
    try {
        return new Broker(*host, Json::parse(str(config)).at("account_config"));
    } catch (...) {
        failure(call);
        return nullptr;
    }
}
static void destroy(void *ctx) noexcept { delete static_cast<Broker *>(ctx); }
static int request(void *ctx, AxStr op, AxStr params, const AxCall *call) noexcept {
    try {
        auto &b = *static_cast<Broker *>(ctx);
        const auto name = str(op);
        const auto result = b.handle(*call, name, Json::parse(str(params)));
        const auto data = result.dump();
        call->result(call->ctx, view(data));
        return 0;
    } catch (const Error &e) {
        return report_error(*call, e);
    } catch (...) {
        return failure(call);
    }
}
static int send_order(void *ctx, const AxOrderRequest *r, const AxCall *call) noexcept {
    try {
        return static_cast<Broker *>(ctx)->order(*r, *call);
    } catch (const Error &e) {
        return report_error(*call, e);
    } catch (...) {
        return failure(call);
    }
}
static int send_cancel(void *ctx, const AxCancelRequest *r, const AxCall *call) noexcept {
    try {
        return static_cast<Broker *>(ctx)->cancel(*r, *call);
    } catch (const Error &e) {
        return report_error(*call, e);
    } catch (...) {
        return failure(call);
    }
}
} // namespace ctp

extern "C" AX_EXPORT const AxBrokerApi *axile_broker_init() {
    static const AxBrokerApi api = {AX_BROKER_ABI, sizeof(AxBrokerApi), ctp::create,     ctp::destroy,
                                    ctp::request,  ctp::send_order,     ctp::send_cancel,
                                    sizeof(AxHost), sizeof(AxMark), sizeof(AxMarketTrade),
                                    sizeof(AxWalletUpdate), sizeof(AxWalletBalance), sizeof(AxWalletPosition)};
    return &api;
}
