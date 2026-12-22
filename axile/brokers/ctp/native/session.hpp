#pragma once
#include "fields.hpp"
#include <chrono>
#include <condition_variable>
#include <filesystem>
#include <map>
#include <memory>
#include <mutex>
#include <random>
#include <set>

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
};

struct Reply {
    Json rows = Json::array();
    std::vector<Order> orders;
    std::vector<Trade> trades;
    std::vector<Depth> quotes;
    string error;
    bool done = false;
    size_t count() const { return rows.size() + orders.size() + trades.size() + quotes.size(); }
};

struct Contract {
    string key, exchange;
    double tick = 0, unit = 0;
};

inline string code(const string &key) {
    auto split = key.find('.');
    return split == string::npos ? key : key.substr(split + 1);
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
    std::map<int, Json> cancellations;
    std::map<string, Json> options;
    std::map<string, Contract> contracts;
    std::map<string, Depth> books;
    std::set<string> subscribed;
    bool trader_front = false;
    int md_login = 0;
    string market_error;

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
        if (!lost.exchange(true) && !closed) {
            ready = false;
            updated.notify_all();
            try {
                event("disconnected", {{"message", message}});
            } catch (...) {
            }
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
    template <class F> int complete(int id, const Info *e, bool last, F add) {
        std::lock_guard guard(mutex);
        auto it = requests.find(id);
        if (it == requests.end())
            return 0; // Timed-out calls no longer own a response.
        auto &reply = it->second;
        if (e && e->ErrorID)
            reply.error = message(e);
        else
            add(reply);
        reply.done = last || !reply.error.empty();
        updated.notify_all();
        return 0;
    }
    int notify(const Json &row, const Info *e, int id, bool last) {
        return complete(id, e, last, [&](Reply &r) {
            if (!row.is_null())
                r.rows.push_back(row);
        });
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
    int subscribe(std::vector<string> symbols) {
        if (symbols.empty())
            return 0;
        std::vector<char *> ptrs;
        for (auto &s : symbols)
            ptrs.push_back(s.data());
        return market->SubscribeMarketData(ptrs.data(), int(ptrs.size()));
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
        BOOK(3) BOOK(4) BOOK(5)
#undef BOOK
            q.symbol = view(spec.key);
        q.exchange_id = r.ExchangeID[0] ? view(r.ExchangeID) : view(spec.exchange);
        q.price_tick = spec.tick;
        q.volume_multiple = spec.unit;
        q.last_price = price(r.LastPrice);
        q.volume = r.Volume;
        q.turnover = r.Turnover;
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
                c.market_error.clear();
            }
            return c.market->ReqUserLogin(&req, id);
        });
    }
    void OnFrontDisconnected(int) override {
        c.market_up = false;
        c.receive([&] {
            {
                std::lock_guard lock(c.mutex);
                c.books.clear();
                c.md_login = 0;
            }
            c.updated.notify_all();
            return c.event("clear_books", nullptr);
        });
    }
    void OnRspUserLogin(CThostFtdcRspUserLoginField *, Info *e, int id, bool) override {
        c.receive([&] {
            std::vector<string> symbols;
            {
                std::lock_guard lock(c.mutex);
                if (id != c.md_login)
                    return 0;
                c.market_error = c.message(e);
                c.market_up = c.market_error.empty();
                symbols.assign(c.subscribed.begin(), c.subscribed.end());
            }
            c.updated.notify_all();
            return c.market_up ? c.subscribe(std::move(symbols)) : 0;
        });
    }
    void OnRspError(Info *e, int, bool) override {
        c.receive([&] {
            std::lock_guard lock(c.mutex);
            c.market_error = c.message(e);
            c.updated.notify_all();
            return 0;
        });
    }
    void OnRspSubMarketData(CThostFtdcSpecificInstrumentField *, Info *e, int id, bool last) override {
        if (e && e->ErrorID)
            OnRspError(e, id, last);
    }
    void OnRtnDepthMarketData(Depth *p) override {
        if (!p || !c.market_up)
            return;
        c.receive([&] {
            Contract spec;
            {
                std::lock_guard lock(c.mutex);
                auto symbol = field(p->InstrumentID);
                auto it = c.contracts.find(symbol);
                if (it == c.contracts.end())
                    return 0;
                spec = it->second;
                c.books[symbol] = *p;
            }
            c.updated.notify_all();
            return c.price_data(*p, spec);
        });
    }
};
} // namespace ctp
