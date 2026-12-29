// Synchronous, call-scoped replies. SPI methods copy the vendor's row and
// release it before returning. No callback holds a caller's AxCall pointer.
template <typename Request>
Reply Broker::ask(const AxCall &call, const string &operation, int (Trader::*send)(Request *, int),
                  Request &request, string_view symbol) {
    if (call.meter(call.ctx, view(operation), view(symbol)))
        throw Error("账户额度不足");
    const int id = ++sequence;
    if (!trader || closed || lost)
        throw Error("CTP 交易会话不可用");
    {
        std::lock_guard guard(mutex);
        requests.try_emplace(id);
    }
    try {
        AX_TRACE(id, operation, symbol);
        auto rc = (trader->*send)(&request, id);
        if (rc) {
            // @trace CTP 未受理请求 {id}
            AX_TRACE(id, rc);
            throw rejected(rc, operation);
        }
        std::unique_lock guard(mutex);
        auto &reply = requests.at(id);
        while (!reply.done && !lost) {
            auto count = reply.count();
            if (!updated.wait_for(guard, 15s, [&] { return reply.done || lost || reply.count() != count; })) {
                reply.done = true;
                // @trace CTP 请求 {id} 等待回报超时
                AX_TRACE(id, count);
                throw Error::timeout("CTP " + operation + " 等待柜台回报超时");
            }
        }
        if (lost) {
            // @trace CTP 请求 {id} 在会话中断时停止
            AX_TRACE(id);
            throw Error("CTP 会话中断");
        }
        if (reply.error_id) {
            // @trace CTP 柜台拒绝请求 {id}
            AX_TRACE(id, reply.error_id);
            Error error("CTP " + operation + " 请求未通过");
            error.data["error_id"] = reply.error_id;
            throw error;
        }
        const auto count = reply.count();
        // @trace CTP 请求 {id} 已收到完整应答
        AX_TRACE(id, count);
        return std::move(requests.extract(id).mapped());
    } catch (...) {
        std::lock_guard guard(mutex);
        requests.erase(id);
        throw;
    }
}

void Broker::connect(const AxCall &call, bool market_only) {
    if (market || trader || lost)
        throw Error("CTP 会话不能重复连接");
    if (!market_only) {
        step("trader_connection", "running");
        td_address = config.at("td_front");
        trader = Trader::CreateFtdcTraderApi(path("trader").c_str());
        if (!trader)
            throw Error("CTP 交易接口初始化失败");
        trader->RegisterSpi(this);
        trader->RegisterFront(td_address.data());
        trader->SubscribePrivateTopic(THOST_TERT_QUICK);
        trader->SubscribePublicTopic(THOST_TERT_QUICK);
        trader->Init();
    }
    step("market_login", "running");
    md_address = config.at("md_front");
    market = Market::CreateFtdcMdApi(path("market").c_str());
    if (!market)
        throw Error("CTP 行情接口初始化失败");
    market->RegisterSpi(&md);
    market->RegisterFront(md_address.data());
    market->Init();
    if (!market_only) {
        {
            std::unique_lock guard(mutex);
            if (!updated.wait_for(guard, 15s, [&] { return trader_front || lost; }))
                throw Error::timeout("CTP 交易前置连接超时");
            if (lost)
                throw Error("CTP 交易前置连接失败");
        }
        step("trader_connection", "passed");
        step("authenticate", "running");
        CThostFtdcReqAuthenticateField auth{};
        put(auth.BrokerID, config.at("broker_id"));
        put(auth.UserID, config.at("investor_id"));
        put(auth.AppID, config.at("app_id"));
        put(auth.AuthCode, config.at("auth_code"));
        ask(call, "authenticate", &Trader::ReqAuthenticate, auth);
        step("authenticate", "passed");
        step("trader_login", "running");
        CThostFtdcReqUserLoginField user{};
        login(user);
        if (config.contains("product_info") && !config.at("product_info").is_null())
            put(user.UserProductInfo, config.at("product_info"));
        ask(call, "trader_login", &Trader::ReqUserLogin, user);
        if (day.empty() || ref == 0)
            throw Error("CTP 登录缺少交易日或委托号");
        step("trader_login", "passed");
        step("settlement", "running");
        CThostFtdcQrySettlementInfoConfirmField status{};
        investor(status);
        auto confirmed = ask(call, "query_settlement_status", &Trader::ReqQrySettlementInfoConfirm, status);
        bool exists = std::any_of(confirmed.rows.begin(), confirmed.rows.end(),
                                  [this](auto &r) { return r.at("ConfirmDate") == day; });
        if (!exists) {
            CThostFtdcSettlementInfoConfirmField confirm{};
            investor(confirm);
            ask(call, "confirm_settlement", &Trader::ReqSettlementInfoConfirm, confirm);
        }
        step("settlement", "passed");
    }
    {
        std::unique_lock guard(mutex);
        if (!updated.wait_for(guard, 15s, [&] { return market_up || lost || market_error.ErrorID; }))
            throw Error::timeout("CTP 行情登录超时");
        if (market_error.ErrorID) {
            const auto error_msg = utf8(field(market_error.ErrorMsg));
            // @trace CTP 行情登录失败（{ErrorID}）{error_msg}
            AX_TRACE(market_error.ErrorID, error_msg);
            Error error("CTP 行情登录失败 " + std::to_string(market_error.ErrorID) + " " + error_msg);
            error.data["error_id"] = market_error.ErrorID;
            throw error;
        }
        if (lost)
            throw Error("CTP 行情登录时会话中断");
    }
    step("market_login", "passed");
    ready = true;
}

Json Broker::prices(const AxCall &call, const Json &q, bool stream) {
    std::map<string, Contract> items;
    for (const auto &key : q.at("symbols").get<std::vector<string>>()) {
        const auto spec = q.at("contracts").value(key, Json::object());
        items[code(key)] = {key, spec.value("exchange", ""), spec.value("tick", 0.), spec.value("multiplier", 0.)};
    }
    // 交易前置的快照一次只能查一个合约。批量取价共用一次行情订阅。
    if (!stream && items.size() == 1) {
        const auto &[local, item] = *items.begin();
        CThostFtdcQryDepthMarketDataField req{};
        put(req.InstrumentID, local);
        put(req.ExchangeID, item.exchange);
        auto reply = ask(call, "query_depth_market_data", &Trader::ReqQryDepthMarketData, req, local);
        for (const auto &row : reply.quotes) {
            if (field(row.InstrumentID) == local) {
                price_data(row, item, &call);
                break;
            }
        }
        return nullptr;
    }

    const auto deadline = std::chrono::steady_clock::now() + std::chrono::duration<double>(q.value("timeout", 3.0));
    std::unique_lock batch(price_requests, std::defer_lock);
    if (!batch.try_lock_until(deadline))
        throw Error::timeout("CTP 等待行情查询超时");

    update_subscriptions(items, stream, q.value("valuation", false));
    if (items.empty())
        return nullptr;
    std::unique_lock lock(mutex);
    updated.wait_until(lock, deadline, [&] {
        return !market_up || lost || std::all_of(items.begin(), items.end(), [&](const auto &item) {
            const auto &sub = subscriptions.at(item.first);
            return sub.book || !sub.error.empty();
        });
    });
    if (lost || !market_up)
        throw Error("CTP 行情已断开");
    std::vector<std::pair<const Contract *, Depth>> books;
    for (const auto &[symbol, item] : items) {
        const auto &sub = subscriptions.at(symbol);
        if (!sub.error.empty())
            throw Error("CTP " + item.key + " 行情订阅失败 " + sub.error);
        if (sub.book)
            books.emplace_back(&item, *sub.book);
    }
    lock.unlock();
    for (const auto &[item, row] : books) {
        price_data(row, *item, &call);
    }
    return nullptr;
}

static Json instrument(const CThostFtdcInstrumentField &r, const string &day) {
    const bool option = r.ProductClass == THOST_FTDC_PC_Options || r.ProductClass == THOST_FTDC_PC_SpotOption;
    if ((!option && r.ProductClass != THOST_FTDC_PC_Futures) || r.InstLifePhase == THOST_FTDC_IP_Expired)
        return nullptr;
    return {{"exchange", field(r.ExchangeID)},
            {"symbol", field(r.InstrumentID)},
            {"kind", option ? "OPTION" : "FUTURE"},
            {"product", field(r.ProductID)},
            {"multiplier", r.VolumeMultiple},
            {"tick", field(r.PriceTick)},
            {"expiry", field(r.ExpireDate)},
            {"underlying", code(field(r.UnderlyingInstrID))},
            {"strike", option ? field(r.StrikePrice) : Json(nullptr)},
            {"option_type", option ? field(r.OptionsType) : ""},
            {"min_limit", r.MinLimitOrderVolume},
            {"max_limit", r.MaxLimitOrderVolume},
            {"min_market", r.MinMarketOrderVolume},
            {"max_market", r.MaxMarketOrderVolume},
            {"limits_day", day}};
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

static Json documents(std::vector<CThostFtdcSettlementInfoField> rows) {
    std::stable_sort(rows.begin(), rows.end(),
                     [](const auto &a, const auto &b) { return a.SequenceNo < b.SequenceNo; });
    std::map<std::tuple<string, int, string, string>, string> groups;
    for (const auto &r : rows)
        groups[{field(r.TradingDay), r.SettlementID, field(r.CurrencyID), field(r.AccountID)}] += field(r.Content);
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
        if (v.is_null())
            throw Error("CTP 费率无效");
    if (r.contains("IsRelative")) {
        const int relative = r.at("IsRelative");
        if (relative != 0 && relative != 1)
            throw Error("CTP 保证金相对标记无效");
        result["is_relative"] = bool(relative);
    }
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
            CThostFtdcQryInstrumentField req{};
            if (ask(call, "query_instruments", &Trader::ReqQryInstrument, req).instruments.empty())
                throw Error("CTP 未返回合约信息");
            step("instruments", "passed");
        }
        step("broker_ready", "passed");
        return nullptr;
    }
    if (name == "subscribe" && args.at("symbols").empty() && !ready)
        return nullptr;
    if (!ready || lost)
        throw Error("CTP 尚未登录或交易会话已断开");
    if (name == "quotes" || name == "subscribe")
        return prices(call, args, name == "subscribe");
    if (name == "assets") {
        CThostFtdcQryTradingAccountField req{};
        investor(req);
        auto rows = ask(call, "query_account", &Trader::ReqQryTradingAccount, req).rows;
        for (auto &r : rows)
            if (r.at("currency") == "CNY" || r.at("currency") == "") {
                r["currency"] = "CNY";
                return {{"cash", std::move(r)}};
            }
        throw Error("CTP 未返回人民币资金账户");
    }
    if (name == "positions") {
        CThostFtdcQryInvestorPositionField req{};
        investor(req);
        return ask(call, "query_positions", &Trader::ReqQryInvestorPosition, req).rows;
    }
    if (name == "open_orders" || name == "order" || name == "recent_orders") {
        auto symbol = args.at("symbol").is_null() ? string{} : code(args.at("symbol"));
        auto target = name == "order" ? args.at("order_id").get<string>() : string{};
        CThostFtdcQryOrderField req{};
        investor(req);
        put(req.InstrumentID, symbol);
        auto reply = ask(call, "query_orders", &Trader::ReqQryOrder, req, symbol);
        for (auto &r : reply.orders)
            if (symbol.empty() || symbol == field(r.InstrumentID))
                report(r, &call, target, name == "open_orders");
        return nullptr;
    }
    if (name == "order_trades" || name == "recent_trades") {
        auto symbol = args.at("symbol").is_null() ? string{} : code(args.at("symbol"));
        CThostFtdcQryTradeField req{};
        investor(req);
        put(req.InstrumentID, symbol);
        auto reply = ask(call, "ctp_query_trades", &Trader::ReqQryTrade, req, symbol);
        for (auto &r : reply.trades)
            if (symbol.empty() || symbol == field(r.InstrumentID))
                report(r, &call);
        return nullptr;
    }
    if (name == "cash_flows") {
        CThostFtdcQryTransferSerialField req{};
        put(req.BrokerID, config.at("broker_id"));
        put(req.AccountID, config.at("investor_id"));
        put(req.CurrencyID, "CNY");
        return transfers(ask(call, "query_account", &Trader::ReqQryTransferSerial, req).rows);
    }
    if (name == "statement") {
        CThostFtdcQrySettlementInfoField req{};
        investor(req);
        put(req.TradingDay, args);
        return documents(ask(call, "query_settlement_info", &Trader::ReqQrySettlementInfo, req).documents);
    }
    if (name == "instruments") {
        const bool product = args.at("by_product");
        Json result = Json::array();
        for (auto &key : args.at("keys").get<std::vector<string>>()) {
            auto local = code(key), exchange = key == local ? "" : key.substr(0, key.find('.'));
            if (local.empty())
                throw Error("查询合约代码不能为空");
            CThostFtdcQryInstrumentField req{};
            put(req.ExchangeID, exchange);
            if (product)
                put(req.ProductID, local);
            else
                put(req.InstrumentID, local);
            auto rows = ask(call, "query_instruments", &Trader::ReqQryInstrument, req, field(req.InstrumentID));
            for (const auto &r : rows.instruments) {
                if (product && (!r.IsTrading || r.ProductClass != THOST_FTDC_PC_Futures ||
                                field(r.ProductID) != local || field(r.ExchangeID) != exchange))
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
        const string exchange = args.at("exchange");
        Json result = {{"instrument_id", symbol}};
        if (name != "commission_rates") {
            CThostFtdcQryInstrumentMarginRateField req{};
            investor(req);
            put(req.InstrumentID, symbol);
            put(req.ExchangeID, exchange);
            req.HedgeFlag = THOST_FTDC_HF_Speculation;
            auto reply = ask(call, "query_margin_rates", &Trader::ReqQryInstrumentMarginRate, req, symbol);
            auto margin = rates(reply.rows, symbol, false);
            const bool relative = margin.at("is_relative");
            if (name == "signal_rates") {
                margin.erase("is_relative");
                if (relative) {
                    CThostFtdcQryExchangeMarginRateField base{};
                    put(base.BrokerID, config.at("broker_id"));
                    put(base.InstrumentID, symbol);
                    base.HedgeFlag = THOST_FTDC_HF_Speculation;
                    auto reply = ask(call, "query_margin_rates", &Trader::ReqQryExchangeMarginRate, base, symbol);
                    auto exchange_rates = rates(reply.rows, symbol, false);
                    for (auto &[key, v] : margin.items())
                        v = v.get<double>() + exchange_rates.at(key).get<double>();
                }
            }
            result.update(margin);
        }
        if (name != "margin_rates") {
            CThostFtdcQryInstrumentCommissionRateField req{};
            investor(req);
            put(req.InstrumentID, symbol);
            put(req.ExchangeID, exchange);
            auto reply = ask(call, "query_commission_rates", &Trader::ReqQryInstrumentCommissionRate, req, symbol);
            result.update(rates(reply.rows, symbol, true));
        }
        return result;
    }
    if (name == "exercise") {
        const auto reference = next_ref();
        const string action = args.at("action");
        const auto qty = args.at("volume").get<uint64_t>();
        if (!qty || qty > INT32_MAX)
            throw Error("期权指令数量无效");
        auto send = [&](auto &req, auto submit, const char *method) {
            investor(req);
            put(req.ExchangeID, args.at("exchange"));
            put(req.InstrumentID, code(args.at("symbol")));
            req.Volume = int(qty);
            req.HedgeFlag = THOST_FTDC_HF_Speculation;
            req.RequestID = ++sequence;
            {
                std::lock_guard lock(mutex);
                options.emplace(reference, OptionRequest{action == "abandon"});
            }
            if (call.authorize(call.ctx, view(reference))) {
                std::lock_guard lock(mutex);
                options.erase(reference);
                throw Error("期权指令未获授权");
            }
            const auto rc = lost ? -1 : (trader->*submit)(&req, req.RequestID);
            if (rc) {
                {
                    std::lock_guard lock(mutex);
                    options.erase(reference);
                }
                throw rejected(rc, method);
            }
            return option_state(reference);
        };
        if (action == "self_close") {
            CThostFtdcInputOptionSelfCloseField r{};
            put(r.OptionSelfCloseRef, reference);
            r.OptSelfCloseFlag = THOST_FTDC_OSCF_CloseSelfOptionPosition;
            return send(r, &Trader::ReqOptionSelfCloseInsert, "ReqOptionSelfCloseInsert");
        }
        if (action != "exercise" && action != "abandon")
            throw Error("未知期权指令");
        CThostFtdcInputExecOrderField r{};
        put(r.ExecOrderRef, reference);
        r.ActionType = action == "exercise" ? THOST_FTDC_ACTP_Exec : THOST_FTDC_ACTP_Abandon;
        r.PosiDirection = THOST_FTDC_PD_Long;
        r.ReservePositionFlag = THOST_FTDC_EOPF_Reserve;
        r.CloseFlag = THOST_FTDC_EOCF_NotToClose;
        return send(r, &Trader::ReqExecOrderInsert, "ReqExecOrderInsert");
    }
    if (name == "query_exercise")
        return option_state(args.get<string>());
    throw Error("CTP 不支持该请求");
}
