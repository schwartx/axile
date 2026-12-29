#pragma once
#include "fields.hpp"
#include "trace.hpp"
#include <chrono>
#include <cstring>
#include <condition_variable>
#include <filesystem>
#include <map>
#include <memory>
#include <mutex>
#include <random>
#include <optional>

namespace ctp {
using Info = CThostFtdcRspInfoField;
using Trader = CThostFtdcTraderApi;
using Market = CThostFtdcMdApi;
using Depth = CThostFtdcDepthMarketDataField;
using Order = CThostFtdcOrderField;
using Trade = CThostFtdcTradeField;
using namespace std::chrono_literals;

struct Error {
    Json data;
    explicit Error(const string &message) : data{{"message", message}} {}
    static Error timeout(const string &message) {
        Error error(message);
        error.data["timed_out"] = true;
        return error;
    }
};

struct Reply {
    diagnostic::Context context;
    Json rows = Json::array();
    std::vector<Order> orders;
    std::vector<Trade> trades;
    std::vector<Depth> quotes;
    std::vector<CThostFtdcInstrumentField> instruments;
    std::vector<CThostFtdcSettlementInfoField> documents;
    int error_id = 0;
    bool done = false;
    size_t count() const {
        return rows.size() + orders.size() + trades.size() + quotes.size() + instruments.size() + documents.size();
    }
};

struct Contract {
    string key, exchange;
    double tick = 0, unit = 0;
};

struct Subscription {
    Contract spec;
    std::optional<Depth> book;
    bool valuation = false, execution = false;
    string error;
};

inline string code(const string &key) {
    // 交易所名只含大写字母，期权行权价中的小数点属于本地合约代码。
    const auto end = key.find_first_not_of("ABCDEFGHIJKLMNOPQRSTUVWXYZ");
    return end != string::npos && key[end] == '.' ? key.substr(end + 1) : key;
}

struct Connection {
    const AxHost &host;
    Json config;
    std::atomic<bool> closed{false}, lost{false}, market_up{false}, ready{false};
    std::atomic<int> sequence{0};
    std::atomic<long long> ref{0};
    string day;
    int front = 0, session = 0;
    Trader *trader = nullptr;
    Market *market = nullptr;
    string td_address, md_address;
    std::filesystem::path flow;
    std::mutex mutex;
    std::condition_variable updated;
    std::map<int, Reply> requests;
    // 同一委托可能多次报撤，迟到的拒绝只能按 RequestID 关联。
    struct Cancel {
        string event, symbol, order;
    };
    std::map<int, Cancel> cancellations;
    struct OptionRequest {
        bool abandon;
        string status = "submitted";
    };
    std::map<string, OptionRequest> options;
    // 行情请求按批次变更订阅。SPI 只用 mutex，首次推送可以在订阅调用内到达。
    std::timed_mutex price_requests;
    std::map<string, Subscription> subscriptions;
    bool trader_front = false;
    int md_login = 0;
    Info market_error{};

    Connection(const AxHost &h, Json c) : host(h), config(std::move(c)) {}
    ~Connection() {
        if (!flow.empty()) {
            std::error_code ec;
            std::filesystem::remove_all(flow, ec);
        }
    }
    string path(const char *subdir) {
        if (flow.empty()) {
            auto base =
                std::filesystem::temp_directory_path() / ("axile-ctp-" + std::to_string(std::random_device{}()));
            if (!std::filesystem::create_directory(base))
                throw Error("无法创建 CTP 会话目录");
            flow = base;
            std::filesystem::permissions(flow, std::filesystem::perms::owner_all);
        }
        auto dir = flow / subdir;
        std::filesystem::create_directory(dir);
        return dir.string() + "/";
    }
    int event(string_view name, const Json &value) {
        const auto data = value.dump();
        return host.event(host.ctx, view(name), view(data));
    }
    void step(const char *id, const char *status) { event("step", {{"id", id}, {"status", status}}); }
    void disconnect(const char *message) noexcept {
        {
            std::lock_guard lock(mutex);
            if (lost || closed)
                return;
            lost = true;
            ready = false;
        }
        updated.notify_all();
        try {
            event("disconnected", {{"message", message}});
        } catch (...) {
        }
    }
    template <class F> void receive(F fn) noexcept {
        if (closed || lost)
            return;
        try {
            if (!fn())
                return;
        } catch (...) {
        }
        disconnect("CTP 回报无法入账，需重新核对账户");
    }
    static string message(const Info *e) {
        return e && e->ErrorID ? std::to_string(e->ErrorID) + " " + utf8(field(e->ErrorMsg)) : "";
    }
    Error rejected(int rc, const string &name) {
        Error error("CTP " + name + " 未受理，请求返回 " + std::to_string(rc));
        error.data["return_code"] = rc;
        if (rc == -3)
            error.data["limited_until"] = host.now_ms(host.ctx) + 1000;
        if (rc == -1 || rc == -2) {
            error.data["requires_session_recovery"] = true;
            disconnect("CTP 交易通道未连接或请求队列异常");
        }
        if (name == "ReqOrderInsert")
            error.data["order_rejected"] = true;
        if (name == "ReqOrderAction")
            error.data["cancel_rejected"] = true;
        return error;
    }
    // 仅在持有 mutex 时访问。超时、断线或已结束的请求不再接收回报。
    Reply *pending(int id) {
        auto it = requests.find(id);
        return it == requests.end() || it->second.done || lost ? nullptr : &it->second;
    }
    template <class F> int complete(int id, const Info *e, bool last, F add) {
        std::lock_guard guard(mutex);
        if (auto *reply = pending(id)) {
            diagnostic::Resume scope(reply->context);
            if (e && e->ErrorID)
                reply->error_id = e->ErrorID;
            else
                add(*reply);
            reply->done = last || reply->error_id;
            updated.notify_all();
        }
        return 0;
    }
    int acknowledge(int id, const Info *e, bool last) {
        return complete(id, e, last, [](Reply &) {});
    }
    void login(CThostFtdcReqUserLoginField &r) {
        put(r.BrokerID, config.at("broker_id"));
        put(r.UserID, config.at("investor_id"));
        put(r.Password, config.at("password"));
    }
    string next_ref() {
        auto n = ref.fetch_add(1);
        if (n <= 0 || n > 999999999999LL)
            throw Error("CTP 委托号已超出范围");
        return std::to_string(n);
    }
    int set_market(std::vector<string> &symbols, bool enabled) {
        if (symbols.empty())
            return 0;
        std::vector<char *> ptrs;
        for (auto &s : symbols)
            ptrs.push_back(s.data());
        if (!enabled)
            return market->UnSubscribeMarketData(ptrs.data(), int(ptrs.size()));
        const int rc = market->SubscribeMarketData(ptrs.data(), int(ptrs.size()));
        if (rc) {
            std::lock_guard lock(mutex);
            for (const auto &symbol : symbols)
                subscriptions.at(symbol).error = std::to_string(rc);
            updated.notify_all();
        }
        return rc;
    }

    void update_subscriptions(const std::map<string, Contract> &items, bool stream, bool valuation) {
        std::vector<string> pending, expired;
        {
            std::lock_guard lock(mutex);
            if ((!market_up || lost) && !items.empty())
                throw Error("CTP 行情未连接");
            for (auto &[symbol, sub] : subscriptions) {
                if (valuation)
                    sub.valuation = false;
                else if (stream && (items.empty() || !trader))
                    sub.execution = false;
                if (!sub.valuation && !sub.execution && !items.count(symbol))
                    expired.push_back(symbol);
            }
            for (const auto &[symbol, item] : items) {
                auto [it, added] = subscriptions.try_emplace(symbol);
                auto &sub = it->second;
                sub.spec = item;
                sub.valuation |= valuation;
                sub.execution |= stream && !valuation;
                if (added || !sub.error.empty()) {
                    sub.error.clear();
                    pending.push_back(symbol);
                }
            }
        }
        const int removed = market_up ? set_market(expired, false) : 0;
        if (!removed && !expired.empty()) {
            std::lock_guard lock(mutex);
            for (const auto &symbol : expired)
                subscriptions.erase(symbol);
        }
        if (auto rc = set_market(pending, true))
            throw rejected(rc, "SubscribeMarketData");
        if (removed)
            throw rejected(removed, "UnSubscribeMarketData");
    }

    // 收盘字段可以在相同时间戳下修订，独立于盘口推送。
    void report_close(const Depth &r, const Contract &spec) {
        double close = price(r.ClosePrice), previous = price(r.PreClosePrice);
        if (close || previous)
            event("day_close", {{"symbol", spec.key}, {"day", field(r.TradingDay)},
                                {"close", close}, {"previous", previous}});
    }

    int price_data(const Depth &r, const Contract &spec, const AxCall *reply = nullptr) {
        AxLevel bids[5], asks[5];
        AxQuote q{};
        q.bids = bids;
        q.asks = asks;
#define BOOK(n)                                                                                                   \
    if (price(r.BidPrice##n))                                                                                     \
        bids[q.bid_count++] = {r.BidPrice##n, double(r.BidVolume##n)};                                            \
    if (price(r.AskPrice##n))                                                                                     \
        asks[q.ask_count++] = {r.AskPrice##n, double(r.AskVolume##n)};
        BOOK(1)
        BOOK(2)
        BOOK(3)
        BOOK(4)
        BOOK(5)
#undef BOOK
        q.symbol = view(spec.key);
        q.exchange_id = r.ExchangeID[0] ? view(r.ExchangeID) : view(spec.exchange);
        q.price_tick = spec.tick;
        q.volume_multiple = spec.unit;
        q.last_price = price(r.LastPrice);
        q.volume = r.Volume;
        q.cumulative = 1;
        q.turnover = price(r.Turnover);
        q.pre_settlement = price(r.PreSettlementPrice);
        q.upper_limit = price(r.UpperLimitPrice);
        q.lower_limit = price(r.LowerLimitPrice);
        q.trading_day = view(r.TradingDay);
        q.action_day = view(r.ActionDay);
        q.update_time = view(r.UpdateTime);
        q.millisec = r.UpdateMillisec;
        q.source = view("ctp");
        q.time_basis = view("exchange");
        q.price_basis = view("last");
        if (reply) {
            report_close(r, spec);
            reply->quotes(reply->ctx, &q, 1);
            return 0;
        }
        return host.quote(host.ctx, &q);
    }
};

struct MdSpi final : CThostFtdcMdSpi {
    Connection &c;
    explicit MdSpi(Connection &state) : c(state) {}
    void OnFrontConnected() override {
        c.receive([&] {
            CThostFtdcReqUserLoginField req{};
            c.login(req);
            int id = ++c.sequence;
            {
                std::lock_guard lock(c.mutex);
                c.md_login = id;
                c.market_error = {};
            }
            return c.market->ReqUserLogin(&req, id);
        });
    }
    void OnFrontDisconnected(int) override {
        c.receive([&] {
            {
                std::lock_guard lock(c.mutex);
                c.market_up = false;
                c.md_login = 0;
                for (auto &[_, sub] : c.subscriptions)
                    sub.book.reset();
            }
            c.updated.notify_all();
            return c.event("clear_books", nullptr);
        });
    }
    void OnRspUserLogin(CThostFtdcRspUserLoginField *, Info *e, int id, bool) override {
        c.receive([&] {
            std::unique_lock batch(c.price_requests);
            std::vector<string> symbols;
            {
                std::lock_guard lock(c.mutex);
                // 部分行情前置返回 0，只在有待处理登录时接收一次。
                if (!c.md_login || (id != 0 && id != c.md_login))
                    return 0;
                c.md_login = 0;
                c.market_error = e ? *e : Info{};
                c.market_up = !c.market_error.ErrorID;
                for (const auto &[symbol, sub] : c.subscriptions)
                    if (sub.error.empty())
                        symbols.push_back(symbol);
            }
            c.updated.notify_all();
            if (c.market_up && c.set_market(symbols, true))
                return -1;
            batch.unlock();
            return c.event("market_changed", nullptr);
        });
    }
    void OnRspError(Info *e, int, bool) override {
        c.receive([&] {
            std::lock_guard lock(c.mutex);
            if (!c.market_up)
                c.market_error = e ? *e : Info{};
            else
                for (auto &[_, sub] : c.subscriptions)
                    if (!sub.book)
                        sub.error = c.message(e);
            c.updated.notify_all();
            return 0;
        });
    }
    void OnRspSubMarketData(CThostFtdcSpecificInstrumentField *p, Info *e, int id, bool last) override {
        if (!e || !e->ErrorID)
            return;
        if (!p)
            return OnRspError(e, id, last);
        c.receive([&] {
            std::lock_guard lock(c.mutex);
            auto it = c.subscriptions.find(field(p->InstrumentID));
            if (it != c.subscriptions.end()) {
                it->second.error = c.message(e);
                it->second.book.reset();
                c.updated.notify_all();
            }
            return 0;
        });
    }
    void OnRtnDepthMarketData(Depth *p) override {
        if (!p || !c.market_up)
            return;
        c.receive([&] {
            Contract spec;
            bool changed;
            {
                std::lock_guard lock(c.mutex);
                auto it = c.subscriptions.find(field(p->InstrumentID));
                if (!c.market_up || it == c.subscriptions.end() || !it->second.error.empty())
                    return 0;
                spec = it->second.spec;
                const auto &old = it->second.book;
                changed = !old || old->PreClosePrice != p->PreClosePrice || old->ClosePrice != p->ClosePrice ||
                          std::memcmp(old->TradingDay, p->TradingDay, sizeof(p->TradingDay)) != 0;
                it->second.book = *p;
            }
            c.updated.notify_all();
            if (changed) c.report_close(*p, spec);
            return c.price_data(*p, spec);
        });
    }
};
} // namespace ctp
