// Synchronous, call-scoped replies. SPI methods copy the vendor's row and
// release it before returning. No callback holds a caller's AxCall pointer.
Reply Broker::ask(const AxCall &call, const string &name, const string &operation, Json args) {
    const auto symbol = args.value("InstrumentID", "");
    if (call.meter(call.ctx, view(operation), view(symbol)))
        throw Error("账户额度不足");
    const int id = ++sequence;
    args["id"] = id;
    {
        std::lock_guard guard(mutex);
        requests.try_emplace(id);
    }
    try {
        auto rc = request(name, args);
        if (rc)
            throw rejected(rc, name);
        std::unique_lock guard(mutex);
        auto &reply = requests.at(id);
        while (!reply.done && !lost) {
            auto count = reply.count();
            if (!updated.wait_for(guard, 15s, [&] { return reply.done || lost || reply.count() != count; })) {
                throw Error("CTP " + name + " 等待柜台回报超时");
            }
        }
        if (lost)
            throw Error("CTP 会话中断");
        if (!reply.error.empty())
            throw Error("CTP " + name + " " + reply.error);
        return std::move(requests.extract(id).mapped());
    } catch (...) {
        std::lock_guard guard(mutex);
        requests.erase(id);
        throw;
    }
}

void Broker::connect(const AxCall &call, bool market_only) {
    if (!market_only) {
        step("trader_connection", "running");
        request("connect", nullptr);
    }
    step("market_login", "running");
    request("market", nullptr);
    if (!market_only) {
        {
            std::unique_lock guard(mutex);
            if (!updated.wait_for(guard, 15s, [&] { return trader_front || lost; }) || lost)
                throw Error("CTP 交易前置连接失败");
        }
        step("trader_connection", "passed");
        step("authenticate", "running");
        ask(call, "ReqAuthenticate", "authenticate");
        step("authenticate", "passed");
        step("trader_login", "running");
        auto login = ask(call, "ReqUserLogin", "trader_login");
        if (login.rows.empty() || day.empty() || ref == 0)
            throw Error("CTP 登录缺少交易日或委托号");
        step("trader_login", "passed");
        step("settlement", "running");
        auto confirmed = ask(call, "ReqQrySettlementInfoConfirm", "query_settlement_status");
        bool exists = std::any_of(confirmed.rows.begin(), confirmed.rows.end(),
                                  [this](auto &r) { return r.at("ConfirmDate") == day; });
        if (!exists)
            ask(call, "ReqSettlementInfoConfirm", "confirm_settlement");
        step("settlement", "passed");
    }
    {
        std::unique_lock guard(mutex);
        updated.wait_for(guard, 15s, [&] { return market_up || lost || !market_error.empty(); });
        if (!market_up || lost)
            throw Error("CTP 行情登录失败 " + market_error);
    }
    step("market_login", "passed");
    ready = true;
}

Json Broker::prices(const AxCall &call, const Json &q, bool stream) {
    std::vector<Contract> items;
    std::vector<string> pending;
    for (const auto &key : q.at("symbols").get<std::vector<string>>()) {
        auto spec = q.at("contracts").value(key, Json::object());
        Contract item{key, spec.value("exchange", ""), spec.value("tick", 0.), spec.value("multiplier", 0.)};
        auto local = code(key);
        items.push_back(item);
        if (stream) {
            std::lock_guard lock(mutex);
            contracts[local] = item;
            if (subscribed.insert(local).second)
                pending.push_back(local);
        }
    }
    if (stream) {
        if (!market_up)
            throw Error("CTP 行情未连接");
        if (!pending.empty()) {
            {
                std::lock_guard lock(mutex);
                market_error.clear();
            }
            if (auto rc = subscribe(pending)) {
                {
                    std::lock_guard lock(mutex);
                    for (auto &s : pending)
                        subscribed.erase(s);
                }
                throw rejected(rc, "SubscribeMarketData");
            }
        }
        std::unique_lock lock(mutex);
        updated.wait_for(lock, std::chrono::duration<double>(q.value("timeout", 3.0)), [&] {
            return !market_up || lost || !market_error.empty() ||
                   std::all_of(items.begin(), items.end(),
                               [&](const auto &item) { return books.count(code(item.key)); });
        });
        if (lost || !market_up || !market_error.empty())
            throw Error("CTP 行情订阅失败 " + market_error);
    }
    for (const auto &item : items) {
        const auto local = code(item.key);
        Depth book{};
        bool found = false;
        if (stream) {
            std::lock_guard lock(mutex);
            auto it = books.find(local);
            if (it != books.end()) {
                book = it->second;
                found = true;
            }
        }
        if (!found && trader) {
            auto reply = ask(call, "ReqQryDepthMarketData", "query_depth_market_data",
                             {{"InstrumentID", local}, {"ExchangeID", item.exchange}});
            for (auto &r : reply.quotes) {
                if (field(r.InstrumentID) == local) {
                    book = r;
                    found = true;
                    break;
                }
            }
        }
        if (found)
            price_data(book, item, &call);
    }
    return nullptr;
}

static Json instrument(const Json &r, const string &day) {
    const bool option = r.at("ProductClass") == "2" || r.at("ProductClass") == "6";
    if ((!option && r.at("ProductClass") != "1") || r.at("InstLifePhase") == "3")
        return nullptr;
    return {{"exchange", r.at("ExchangeID")},
            {"symbol", r.at("InstrumentID")},
            {"kind", option ? "OPTION" : "FUTURE"},
            {"product", r.at("ProductID")},
            {"multiplier", r.at("VolumeMultiple")},
            {"tick", r.at("PriceTick")},
            {"expiry", r.at("ExpireDate")},
            {"underlying", code(r.at("UnderlyingInstrID"))},
            {"strike", option ? r.at("StrikePrice") : Json(nullptr)},
            {"option_type", option ? r.at("OptionsType") : Json("")},
            {"min_limit", r.at("MinLimitOrderVolume")},
            {"max_limit", r.at("MaxLimitOrderVolume")},
            {"min_market", r.at("MinMarketOrderVolume")},
            {"max_market", r.at("MaxMarketOrderVolume")},
            {"limits_day", day}};
}

static Json position(const Json &r) {
    bool long_side = r.at("PosiDirection") == "2";
    if (!long_side && r.at("PosiDirection") != "3")
        throw Error("未知 CTP 持仓方向");
    return {{"symbol", r.at("InstrumentID")},
            {"long", long_side},
            {"volume", r.at("Position")},
            {"today", r.at("TodayPosition")},
            {"frozen", r.at(long_side ? "ShortFrozen" : "LongFrozen")},
            {"exchange_id", r.at("ExchangeID")},
            {"trading_day", r.at("TradingDay")},
            {"hedge_flag", r.at("HedgeFlag")},
            {"commission", r.at("Commission")},
            {"position_cost", r.at("PositionCost")},
            {"previous_settlement_price", r.at("PreSettlementPrice")},
            {"position_profit", r.at("PositionProfit")},
            {"open_volume", r.at("OpenVolume")},
            {"close_volume", r.at("CloseVolume")},
            {"open_amount", r.at("OpenAmount")},
            {"close_amount", r.at("CloseAmount")},
            {"native", r}};
}

static Json transfers(const Json &rows) {
    Json result = Json::array();
    for (auto &r : rows) {
        const auto flag = r.at("AvailabilityFlag"), trade = r.at("TradeCode");
        if (r.at("ErrorID") != 0 || flag == "0")
            continue;
        const bool deposit = trade == "102001" || trade == "202001";
        auto day = r.at("TradeDate").get<string>();
        auto time = iso(day, r.at("TradeTime"));
        auto serial = r.at("PlateSerial").get<int>();
        if ((flag != "1" && flag != "2") || (!deposit && trade != "102002" && trade != "202002") ||
            r.at("CurrencyID") != "CNY" || serial <= 0 || time.empty() || r.at("TradeAmount").get<double>() <= 0)
            throw Error("CTP 转账流水字段无效");
        result.push_back({{"direction", deposit ? "deposit" : "withdraw"},
                          {"amount", r.at("TradeAmount")},
                          {"occurred_at", time},
                          {"external_id", "ctp:" + day + ":" + std::to_string(serial)},
                          {"cancelled", flag == "2"},
                          {"note", ""}});
    }
    return result;
}

static Json documents(Json rows) {
    std::stable_sort(rows.begin(), rows.end(),
                     [](auto &a, auto &b) { return a.at("SequenceNo") < b.at("SequenceNo"); });
    std::map<std::tuple<string, int, string, string>, string> groups;
    for (auto &r : rows) {
        auto bytes = r.at("Content").get<std::vector<uint8_t>>();
        groups[{r.at("TradingDay"), r.at("SettlementID"), r.at("CurrencyID"), r.at("AccountID")}].append(
            bytes.begin(), bytes.end());
    }
    Json docs = Json::array();
    for (auto &[key, bytes] : groups) {
        const auto &[day, id, currency, account] = key;
        if (bytes.empty())
            continue;
        string content;
        try {
            (void)Json(bytes).dump();
            content = bytes;
        } catch (const Json::type_error &) {
            content = utf8(bytes);
        }
        if (content.empty())
            throw Error("CTP 结算单无法解码");
        docs.push_back(
            {{"trading_day", day}, {"settlement_id", id}, {"currency", currency}, {"content", content}});
    }
    return {{"documents", docs}};
}

static string upper(string s) {
    for (auto &c : s)
        c = static_cast<char>(std::toupper(static_cast<unsigned char>(c)));
    return s;
}
static Json rates(const Json &rows, const string &symbol, bool commission) {
    const string target = upper(symbol);
    const auto product = target.substr(0, target.find_first_of("0123456789"));
    std::vector<const Json *> matches, products;
    for (auto &r : rows) {
        const string name = upper(r.at("InstrumentID"));
        if (commission && name == product)
            products.push_back(&r);
        if (name == target && (commission || r.at("HedgeFlag") == "1"))
            matches.push_back(&r);
    }
    if (matches.empty())
        matches = products;
    if (matches.size() != 1)
        throw Error("CTP 投机保证金或手续费参数缺失或不唯一");
    auto &r = *matches.front();
    Json result;
    if (commission)
        result = {{"open_ratio", r.at("OpenRatioByMoney")},
                  {"open_per_lot", r.at("OpenRatioByVolume")},
                  {"close_ratio", r.at("CloseRatioByMoney")},
                  {"close_per_lot", r.at("CloseRatioByVolume")},
                  {"close_today_ratio", r.at("CloseTodayRatioByMoney")},
                  {"close_today_per_lot", r.at("CloseTodayRatioByVolume")}};
    else
        result = {{"long_ratio", r.at("LongMarginRatioByMoney")},
                  {"long_per_lot", r.at("LongMarginRatioByVolume")},
                  {"short_ratio", r.at("ShortMarginRatioByMoney")},
                  {"short_per_lot", r.at("ShortMarginRatioByVolume")}};
    for (auto &v : result)
        if (!(std::abs(v.get<double>()) < std::numeric_limits<double>::max()))
            throw Error("CTP 费率无效");
    return result;
}

Json Broker::handle(const AxCall &call, const string &name, const Json &args) {
    if (name == "state")
        return {{"connected", ready && !lost},
                {"revision", 1},
                {"recovering", false},
                {"market_status", market_up ? "ready" : "disconnected"},
                {"split_positions", true},
                {"parameter_model", "offset"},
                {"account_mark", "ctp_" + config.value("broker_id", "") + "_" + config.value("investor_id", "")}};
    if (name == "connect" || name == "market_connect") {
        connect(call, name == "market_connect");
        if (args.is_object() && args.value("validation", false)) {
            step("instruments", "running");
            if (ask(call, "ReqQryInstrument", "query_instruments").rows.empty())
                throw Error("CTP 未返回合约信息");
            step("instruments", "passed");
        }
        step("broker_ready", "passed");
        return nullptr;
    }
    if (!ready || lost)
        throw Error("CTP 尚未登录或交易会话已断开");
    if (name == "quotes" || name == "subscribe")
        return prices(call, args, name == "subscribe");
    if (name == "assets") {
        auto rows = ask(call, "ReqQryTradingAccount", "query_account").rows;
        for (auto &r : rows)
            if (r.at("CurrencyID") == "CNY" || r.at("CurrencyID") == "") {
                return {{"cash",
                         {{"total", r.at("Balance")},
                          {"available", r.at("Available")},
                          {"currency", "CNY"},
                          {"commission", r.at("Commission")},
                          {"trading_day", r.at("TradingDay")}}}};
            }
        throw Error("CTP 未返回人民币资金账户");
    }
    if (name == "positions") {
        auto rows = ask(call, "ReqQryInvestorPosition", "query_positions").rows;
        for (auto &r : rows)
            r = position(r);
        return rows;
    }
    if (name == "open_orders" || name == "order" || name == "recent_orders") {
        auto symbol = args.at("symbol").is_null() ? string{} : code(args.at("symbol"));
        auto target = name == "order" ? args.at("order_id").get<string>() : string{};
        auto reply = ask(call, "ReqQryOrder", "query_orders", {{"InstrumentID", symbol}});
        for (auto &r : reply.orders)
            if (symbol.empty() || symbol == field(r.InstrumentID))
                report(r, &call, target, name == "open_orders");
        return nullptr;
    }
    if (name == "order_trades" || name == "recent_trades") {
        auto symbol = args.at("symbol").is_null() ? string{} : code(args.at("symbol"));
        auto reply = ask(call, "ReqQryTrade", "ctp_query_trades", {{"InstrumentID", symbol}});
        for (auto &r : reply.trades)
            if (symbol.empty() || symbol == field(r.InstrumentID))
                report(r, &call);
        return nullptr;
    }
    if (name == "cash_flows")
        return transfers(ask(call, "ReqQryTransferSerial", "query_account").rows);
    if (name == "statement")
        return documents(ask(call, "ReqQrySettlementInfo", "query_settlement_info", {{"TradingDay", args}}).rows);
    if (name == "instruments") {
        const bool product = args.at("by_product");
        Json result = Json::array();
        for (auto &key : args.at("keys").get<std::vector<string>>()) {
            auto local = code(key), exchange = key == local ? "" : key.substr(0, key.find('.'));
            if (local.empty())
                throw Error("查询合约代码不能为空");
            auto rows = ask(call, "ReqQryInstrument", "query_instruments",
                            {{"ExchangeID", exchange}, {product ? "ProductID" : "InstrumentID", local}})
                            .rows;
            for (auto &r : rows) {
                if (product && (!r.at("IsTrading").get<int>() || r.at("ProductClass") != "1" ||
                                r.at("ProductID") != local || r.at("ExchangeID") != exchange))
                    continue;
                auto spec = instrument(r, day);
                if (!spec.is_null())
                    result.push_back(std::move(spec));
            }
        }
        return result;
    }
    if (name == "margin_rates" || name == "commission_rates" || name == "signal_rates") {
        const string symbol = args.at("symbol");
        const Json input = {{"InstrumentID", symbol}, {"ExchangeID", args.at("exchange")}};
        Json result = {{"instrument_id", symbol}};
        if (name != "commission_rates") {
            auto rows = ask(call, "ReqQryInstrumentMarginRate", "query_margin_rates", input).rows;
            auto margin = rates(rows, symbol, false);
            auto it = std::find_if(rows.begin(), rows.end(), [&](auto &r) {
                return upper(r.at("InstrumentID")) == upper(symbol) && r.at("HedgeFlag") == "1";
            });
            const int relative = it->at("IsRelative");
            if (relative < 0 || relative > 1)
                throw Error("CTP 保证金相对标记无效");
            if (name == "margin_rates")
                result["is_relative"] = bool(relative);
            else if (relative) {
                auto base =
                    rates(ask(call, "ReqQryExchangeMarginRate", "query_margin_rates", input).rows, symbol, false);
                for (auto &[key, v] : margin.items())
                    v = v.get<double>() + base.at(key).get<double>();
            }
            result.update(margin);
        }
        if (name != "margin_rates")
            result.update(rates(ask(call, "ReqQryInstrumentCommissionRate", "query_commission_rates", input).rows,
                                symbol, true));
        return result;
    }
    if (name == "exercise") {
        const string reference = next_ref(), action = args.at("action");
        const string method = action == "self_close" ? "ReqOptionSelfCloseInsert" : "ReqExecOrderInsert";
        {
            std::lock_guard lock(mutex);
            options[reference] = {{"order_ref", reference}, {"status", "submitted"}, {"action", action}};
        }
        auto rc = request(method, {{"id", ++sequence},
                                   {"ref", reference},
                                   {"InstrumentID", code(args.at("symbol"))},
                                   {"volume", args.at("volume")},
                                   {"ExchangeID", args.at("exchange")},
                                   {"exercise", action == "exercise"}});
        if (rc)
            throw rejected(rc, method);
        std::lock_guard lock(mutex);
        return options.at(reference);
    }
    if (name == "query_exercise") {
        std::lock_guard lock(mutex);
        return options.at(args.get<string>());
    }
    throw Error("CTP 不支持该请求");
}
