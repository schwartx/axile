#include "session.hpp"
#include <algorithm>

namespace ctp {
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
        receive([&] { return notify(nullptr, e, id, last); });
    }
    void OnRspError(Info *e, int id, bool last) override {
        receive([&] { return notify(nullptr, e, id, last); });
    }
    void OnRspUserLogin(CThostFtdcRspUserLoginField *p, Info *e, int id, bool last) override {
        receive([&] {
            if (p && (!e || !e->ErrorID) && !lost && day.empty()) {
                front = p->FrontID;
                session = p->SessionID;
                day = field(p->TradingDay);
                if (day.size() != 8 || event("trading_day", {{"day", day}}))
                    return -1;
                auto max = trimmed(field(p->MaxOrderRef));
                if (max.size() > 12 || max.find_first_not_of("0123456789") != string::npos)
                    return -1;
                ref = (max.empty() ? 0 : std::stoll(max)) + 1;
            }
            return notify(p ? fields(*p) : Json(nullptr), e, id, last);
        });
    }
    void OnRspSettlementInfoConfirm(CThostFtdcSettlementInfoConfirmField *p, Info *e, int id, bool last) override {
        receive([&] { return notify(p ? fields(*p) : Json(nullptr), e, id, last); });
    }

#define QUERY(name)                                                                                               \
    void OnRspQry##name(CThostFtdc##name##Field *p, Info *e, int id, bool last) override {                        \
        receive([&] { return notify(p ? fields(*p) : Json(nullptr), e, id, last); });                             \
    }
    QUERY(SettlementInfoConfirm)
    QUERY(SettlementInfo)
    QUERY(Instrument)
    QUERY(InstrumentCommissionRate)
    QUERY(InstrumentMarginRate)
    QUERY(ExchangeMarginRate)
    QUERY(TradingAccount)
    QUERY(TransferSerial)
    QUERY(InvestorPosition)
#undef QUERY
#define DATA(name, target)                                                                                        \
    void OnRspQry##name(CThostFtdc##name##Field *p, Info *e, int id, bool last) override {                        \
        receive([&] {                                                                                             \
            return complete(id, e, last, [&](Reply &r) {                                                          \
                if (p)                                                                                            \
                    r.target.push_back(*p);                                                                       \
            });                                                                                                   \
        });                                                                                                       \
    }
    DATA(DepthMarketData, quotes)
    DATA(Order, orders)
    DATA(Trade, trades)
#undef DATA

    void OnRtnOrder(Order *p) override {
        if (p)
            receive([&] { return report(*p); });
    }
    int report(const Order &r, const AxCall *call = nullptr, const string &target = "", bool pending = false) {
        auto sys = trimmed(field(r.OrderSysID));
        auto trading = r.TradingDay[0] ? field(r.TradingDay) : day;
        Identity key(trading, r.FrontID, r.SessionID, field(r.OrderRef), sys, field(r.ExchangeID));
        if (!target.empty() && key.id != target)
            return 0;
        const string state = status(r);
        if (pending && state != "SUBMITTED" && state != "PENDING" && state != "PARTIALLY_FILLED" &&
            state != "UNKNOWN")
            return 0;
        auto created = iso(field(r.InsertDate), field(r.InsertTime));
        auto raw = Json{{"hedge_flag", field(r.CombHedgeFlag)},
                        {"native_order_type", field(r.OrderPriceType)},
                        {"submit_status", field(r.OrderSubmitStatus)},
                        {"status_msg", utf8(field(r.StatusMsg))},
                        {"time_condition", field(r.TimeCondition)},
                        {"gtd_date", field(r.GTDDate)},
                        {"volume_condition", field(r.VolumeCondition)},
                        {"min_volume", r.MinVolume},
                        {"contingent_condition", field(r.ContingentCondition)},
                        {"stop_price", r.StopPrice},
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
        o.direction = view(r.Direction == THOST_FTDC_D_Buy ? "BUY" : "SELL");
        o.order_type = view(r.OrderPriceType == THOST_FTDC_OPT_LimitPrice ? "LIMIT" : "MARKET");
        o.volume = r.VolumeTotalOriginal;
        o.price = price(r.LimitPrice);
        o.filled_volume = r.VolumeTraded;
        o.status = view(status(r));
        o.offset = view(offset(r.CombOffsetFlag[0]));
        o.trading_day = view(trading);
        o.exchange_id = view(r.ExchangeID);
        o.exchange_order_id = view(sys);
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
        t.direction = view(r.Direction == THOST_FTDC_D_Buy ? "BUY" : "SELL");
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
        Identity key(day, front, session, field(p->OrderRef), "");
        auto raw = Json{{"error_id", e->ErrorID}, {"error_msg", message(e)}}.dump();
        AxOrder o{};
        o.order_id = view(key.id);
        o.identity = view(key.json);
        o.symbol = view(p->InstrumentID);
        o.exchange_id = view(p->ExchangeID);
        o.direction = view(p->Direction == THOST_FTDC_D_Buy ? "BUY" : "SELL");
        o.order_type = view(p->OrderPriceType == THOST_FTDC_OPT_LimitPrice ? "LIMIT" : "MARKET");
        o.volume = p->VolumeTotalOriginal;
        o.price = price(p->LimitPrice);
        o.offset = view(offset(p->CombOffsetFlag[0]));
        o.status = view("REJECTED");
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
        Json failure;
        {
            std::lock_guard guard(mutex);
            auto it = cancellations.find(id);
            if (it == cancellations.end())
                return 0;
            failure = std::move(it->second);
            cancellations.erase(it);
        }
        failure["message"] = message(e);
        return event("cancel_rejected", failure);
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
        Json &item = it->second;
        if (item["status"] != "submitted")
            return 0;
        if (result == '0')
            item["status"] = item["action"] == "abandon" ? "abandoned" : "executed";
        else if (result == 'c')
            item["status"] = "cancelled";
        else if ((e && e->ErrorID) || submit == '4' || (result && result != 'n' && result != 'a'))
            item["status"] = "failed";
        return 0;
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
    int request(const string &name, const Json &q);
    Reply ask(const AxCall &, const string &, const string &, Json args = Json::object());
    void connect(const AxCall &, bool);
    Json prices(const AxCall &, const Json &, bool);
    Json handle(const AxCall &, const string &, const Json &);
    int order(const AxOrderRequest &r, const AxCall &call);
    int cancel(const AxCancelRequest &r, const AxCall &call);
};

int Broker::request(const string &name, const Json &q) {
    if (closed || lost)
        throw std::runtime_error("closed");
    if (name == "connect") {
        if (trader)
            throw std::logic_error("already connected");
        td_address = config.at("td_front");
        trader = Trader::CreateFtdcTraderApi(path("trader").c_str());
        if (!trader)
            throw std::runtime_error("create trader");
        trader->RegisterSpi(this);
        trader->RegisterFront(td_address.data());
        trader->SubscribePrivateTopic(THOST_TERT_QUICK);
        trader->SubscribePublicTopic(THOST_TERT_QUICK);
        trader->Init();
        return 0;
    }
    if (name == "market") {
        if (market)
            throw std::logic_error("already connected");
        md_address = config.at("md_front");
        market = Market::CreateFtdcMdApi(path("market").c_str());
        if (!market)
            throw std::runtime_error("create md");
        market->RegisterSpi(&md);
        market->RegisterFront(md_address.data());
        market->Init();
        return 0;
    }
    const int id = q.at("id");
    if (!trader)
        throw std::logic_error("not connected");
    if (name == "ReqAuthenticate") {
        CThostFtdcReqAuthenticateField r{};
        put(r.BrokerID, config.at("broker_id"));
        put(r.UserID, config.at("investor_id"));
        put(r.AppID, config.at("app_id"));
        put(r.AuthCode, config.at("auth_code"));
        return trader->ReqAuthenticate(&r, id);
    }
    if (name == "ReqUserLogin") {
        CThostFtdcReqUserLoginField r{};
        login(r);
        if (config.contains("product_info") && !config.at("product_info").is_null())
            put(r.UserProductInfo, config.at("product_info"));
        return trader->ReqUserLogin(&r, id);
    }
    auto symbol = q.value("InstrumentID", "");
    auto exchange = q.value("ExchangeID", "");
#define SEND(method, type, ...)                                                                                   \
    if (name == #method) {                                                                                        \
        CThostFtdc##type##Field r{};                                                                              \
        __VA_ARGS__;                                                                                              \
        return trader->method(&r, id);                                                                            \
    }
    SEND(ReqSettlementInfoConfirm, SettlementInfoConfirm, investor(r))
    SEND(ReqQrySettlementInfoConfirm, QrySettlementInfoConfirm, investor(r))
    SEND(ReqQrySettlementInfo, QrySettlementInfo, investor(r); put(r.TradingDay, q.at("TradingDay")))
    SEND(ReqQryTradingAccount, QryTradingAccount, investor(r))
    SEND(ReqQryInvestorPosition, QryInvestorPosition, investor(r))
    SEND(ReqQryOrder, QryOrder, investor(r); put(r.InstrumentID, symbol))
    SEND(ReqQryTrade, QryTrade, investor(r); put(r.InstrumentID, symbol))
    SEND(ReqQryDepthMarketData, QryDepthMarketData, put(r.ExchangeID, exchange); put(r.InstrumentID, symbol))
    SEND(ReqQryInstrument, QryInstrument, put(r.ExchangeID, exchange); put(r.ProductID, q.value("ProductID", ""));
         put(r.InstrumentID, symbol))
    SEND(ReqQryInstrumentMarginRate, QryInstrumentMarginRate, investor(r); put(r.InstrumentID, symbol);
         put(r.ExchangeID, exchange); r.HedgeFlag = THOST_FTDC_HF_Speculation)
    SEND(ReqQryExchangeMarginRate, QryExchangeMarginRate, put(r.BrokerID, config.at("broker_id"));
         put(r.InstrumentID, symbol); r.HedgeFlag = THOST_FTDC_HF_Speculation)
    SEND(ReqQryInstrumentCommissionRate, QryInstrumentCommissionRate, investor(r); put(r.InstrumentID, symbol);
         put(r.ExchangeID, exchange))
    SEND(ReqQryTransferSerial, QryTransferSerial, put(r.BrokerID, config.at("broker_id"));
         put(r.AccountID, config.at("investor_id")); put(r.CurrencyID, "CNY"))
    SEND(ReqExecOrderInsert, InputExecOrder, investor(r); put(r.InstrumentID, symbol);
         put(r.ExecOrderRef, q.at("ref")); r.Volume = q.at("volume"); r.HedgeFlag = THOST_FTDC_HF_Speculation;
         r.ActionType = q.at("exercise").get<bool>() ? THOST_FTDC_ACTP_Exec : THOST_FTDC_ACTP_Abandon;
         r.PosiDirection = THOST_FTDC_PD_Long; r.ReservePositionFlag = THOST_FTDC_EOPF_Reserve;
         r.CloseFlag = THOST_FTDC_EOCF_NotToClose)
    SEND(ReqOptionSelfCloseInsert, InputOptionSelfClose, investor(r); put(r.InstrumentID, symbol);
         put(r.OptionSelfCloseRef, q.at("ref")); r.Volume = q.at("volume");
         r.HedgeFlag = THOST_FTDC_HF_Speculation; r.OptSelfCloseFlag = THOST_FTDC_OSCF_CloseSelfOptionPosition)
    SEND(ReqExecOrderAction, InputExecOrderAction, investor(r); put(r.InstrumentID, symbol);
         put(r.ExecOrderRef, q.at("ref")); put(r.ExecOrderSysID, q.at("sys_id")); put(r.ExchangeID, exchange);
         r.ActionFlag = THOST_FTDC_AF_Delete)
    SEND(ReqOptionSelfCloseAction, InputOptionSelfCloseAction, investor(r); put(r.InstrumentID, symbol);
         put(r.OptionSelfCloseRef, q.at("ref")); put(r.OptionSelfCloseSysID, q.at("sys_id"));
         put(r.ExchangeID, exchange); r.ActionFlag = THOST_FTDC_AF_Delete)
#undef SEND
    throw std::invalid_argument("unsupported CTP request");
}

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
    if (flag == "0" || flag == "open")
        req.CombOffsetFlag[0] = THOST_FTDC_OF_Open;
    else if (flag == "1" || flag == "close")
        req.CombOffsetFlag[0] = THOST_FTDC_OF_Close;
    else if (flag == "3" || flag == "close_today")
        req.CombOffsetFlag[0] = THOST_FTDC_OF_CloseToday;
    else if (flag == "4" || flag == "close_yesterday")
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
    Identity key(day, front, session, order_ref, "");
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
    put(req.OrderRef, key.at("order_ref"));
    req.ActionFlag = THOST_FTDC_AF_Delete;
    req.FrontID = std::stoi(key.at("front_id").get<string>());
    req.SessionID = std::stoi(key.at("session_id").get<string>());
    req.RequestID = ++sequence;
    if (!req.FrontID || !req.SessionID) {
        if (key.value("exchange_id", "").empty() || key.value("order_sys_id", "").empty())
            throw Error("CTP 撤单缺少交易所委托号");
        put(req.ExchangeID, key.at("exchange_id"));
        put(req.OrderSysID, key.at("order_sys_id"));
    }
    if (call.meter(call.ctx, view("cancel_order_ctp"), r.symbol))
        return -1;
    if (call.authorize(call.ctx, {}))
        return -1;
    if (lost)
        throw rejected(-1, "ReqOrderAction");
    {
        std::lock_guard guard(mutex);
        cancellations[req.RequestID] = {
            {"event_id", str(r.event_id)}, {"symbol", str(r.symbol)}, {"order_id", str(r.order_id)}};
        if (cancellations.size() > 4096)
            cancellations.erase(cancellations.begin());
    }
    const auto rc = trader->ReqOrderAction(&req, req.RequestID);
    if (rc) {
        {
            std::lock_guard guard(mutex);
            cancellations.erase(req.RequestID);
        }
        throw rejected(rc, "ReqOrderAction");
    }
    call.result(call.ctx, view("true"));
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
                                    ctp::request,  ctp::send_order,     ctp::send_cancel};
    return &api;
}
