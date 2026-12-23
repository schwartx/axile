#pragma once

#include "axile_broker.h"
#ifdef __APPLE__
#include <thosttraderapi_se/ThostFtdcTraderApi.h>
#include <thostmduserapi_se/ThostFtdcMdApi.h>
#else
#include <ThostFtdcTraderApi.h>
#include <ThostFtdcMdApi.h>
#endif
#include <nlohmann/json.hpp>
#include <atomic>
#include <cmath>
#include <cstring>
#include <limits>
#include <string_view>
#ifdef _WIN32
#include <windows.h>
#else
#include <iconv.h>
#endif

namespace ctp {
using Json = nlohmann::json;
using std::string;
using std::string_view;

inline AxStr view(string_view s) { return {reinterpret_cast<const uint8_t *>(s.data()), s.size()}; }
template <size_t N> AxStr view(const char (&s)[N]) {
    return {reinterpret_cast<const uint8_t *>(s), strnlen(s, N)};
}
inline string str(AxStr s) {
    if (!s.len)
        return {};
    if (!s.data)
        throw std::invalid_argument("invalid slice");
    return string(reinterpret_cast<const char *>(s.data), s.len);
}

template <size_t N> void put(char (&out)[N], const string &value) {
    if (value.size() >= N || value.find('\0') != string::npos)
        throw std::invalid_argument("invalid CTP field length");
    std::memcpy(out, value.c_str(), value.size() + 1);
}

template <size_t N> string field(const char (&s)[N]) { return string(s, strnlen(s, N)); }
inline string field(char c) { return c ? string(1, c) : ""; }
inline int field(int v) { return v; }
// CTP uses DBL_MAX for an unavailable value, including in monetary fields.
inline Json field(double v) {
    return std::abs(v) < std::numeric_limits<double>::max() ? Json(v) : Json(nullptr);
}
inline double price(double v) { return v > 0 && v < std::numeric_limits<double>::max() ? v : 0; }

// Decode GB18030 text only. Settlement fragments may split a multibyte character.
inline string utf8(string s) {
    if (s.empty())
        return {};
#ifdef _WIN32
    std::wstring w(s.size(), 0);
    int n = MultiByteToWideChar(54936, MB_ERR_INVALID_CHARS, s.data(), int(s.size()), w.data(), int(w.size()));
    string out(w.size() * 4, 0);
    int size = WideCharToMultiByte(CP_UTF8, 0, w.data(), n, out.data(), int(out.size()), nullptr, nullptr);
    return out.substr(0, size);
#else
    auto conv = iconv_open("UTF-8", "GB18030");
    if (conv == (iconv_t)-1)
        throw std::runtime_error("iconv");
    string out(s.size() * 4, 0);
    auto *in = s.data(), *dst = out.data();
    size_t left = s.size(), room = out.size();
    const auto rc = iconv(conv, &in, &left, &dst, &room);
    iconv_close(conv);
    return rc == size_t(-1) ? string{} : out.substr(0, out.size() - room);
#endif
}

#define F(name) {#name, field(r.name)}
inline Json fields(const CThostFtdcSettlementInfoConfirmField &r) { return {F(ConfirmDate)}; }
inline Json fields(const CThostFtdcTradingAccountField &r) {
    return {{"total", field(r.Balance)}, {"available", field(r.Available)}, {"currency", field(r.CurrencyID)},
            {"commission", field(r.Commission)}, {"trading_day", field(r.TradingDay)}};
}
inline Json fields(const CThostFtdcTransferSerialField &r) {
    return {F(ErrorID),   F(AvailabilityFlag), F(TradeCode),   F(CurrencyID), F(TradeDate),
            F(TradeTime), F(PlateSerial),      F(TradeAmount)};
}
inline Json fields(const CThostFtdcInvestorPositionField &r) {
    const bool is_long = r.PosiDirection == THOST_FTDC_PD_Long;
    if (!is_long && r.PosiDirection != THOST_FTDC_PD_Short)
        throw std::invalid_argument("未知 CTP 持仓方向");
    // CTP names frozen quantities by order side. A sell closes a long position.
    return {{"symbol", field(r.InstrumentID)},
            {"exchange_id", field(r.ExchangeID)},
            {"trading_day", field(r.TradingDay)},
            {"hedge_flag", field(r.HedgeFlag)},
            {"position_date", field(r.PositionDate)},
            {"long", is_long},
            {"volume", r.Position},
            {"today_volume", r.TodayPosition},
            {"previous_volume", r.YdPosition},
            {"frozen", is_long ? r.ShortFrozen : r.LongFrozen},
            {"long_frozen", r.LongFrozen},
            {"short_frozen", r.ShortFrozen},
            {"position_cost", field(r.PositionCost)},
            {"open_cost", field(r.OpenCost)},
            {"position_profit", field(r.PositionProfit)},
            {"close_profit", field(r.CloseProfit)},
            {"close_profit_by_date", field(r.CloseProfitByDate)},
            {"close_profit_by_trade", field(r.CloseProfitByTrade)},
            {"margin", field(r.UseMargin)},
            {"exchange_margin", field(r.ExchangeMargin)},
            {"frozen_margin", field(r.FrozenMargin)},
            {"frozen_cash", field(r.FrozenCash)},
            {"frozen_commission", field(r.FrozenCommission)},
            {"commission", field(r.Commission)},
            {"strike_frozen", r.StrikeFrozen},
            {"strike_frozen_amount", field(r.StrikeFrozenAmount)},
            {"abandon_frozen", r.AbandonFrozen},
            {"open_volume", r.OpenVolume},
            {"close_volume", r.CloseVolume},
            {"open_amount", field(r.OpenAmount)},
            {"close_amount", field(r.CloseAmount)},
            {"tas_volume", r.TasPosition},
            {"tas_cost", field(r.TasPositionCost)},
            {"settlement_price", field(r.SettlementPrice)},
            {"previous_settlement_price", field(r.PreSettlementPrice)},
            {"margin_rate_money", field(r.MarginRateByMoney)},
            {"margin_rate_volume", field(r.MarginRateByVolume)}};
}
template <class T> Json margin(const T &r) {
    return {F(InstrumentID),
            F(HedgeFlag),
            F(LongMarginRatioByMoney),
            F(LongMarginRatioByVolume),
            F(ShortMarginRatioByMoney),
            F(ShortMarginRatioByVolume)};
}
inline Json fields(const CThostFtdcInstrumentMarginRateField &r) {
    auto j = margin(r);
    j["IsRelative"] = r.IsRelative;
    return j;
}
inline Json fields(const CThostFtdcExchangeMarginRateField &r) { return margin(r); }
inline Json fields(const CThostFtdcInstrumentCommissionRateField &r) {
    return {F(InstrumentID),       F(OpenRatioByMoney),       F(OpenRatioByVolume),      F(CloseRatioByMoney),
            F(CloseRatioByVolume), F(CloseTodayRatioByMoney), F(CloseTodayRatioByVolume)};
}
#undef F

inline string iso(const string &day, const string &time) {
    if (day.size() != 8 || time.size() != 8)
        return {};
    return day.substr(0, 4) + "-" + day.substr(4, 2) + "-" + day.substr(6) + "T" + time + "+08:00";
}
inline string trimmed(string id) {
    const auto pos = id.find_first_not_of(' ');
    if (pos == string::npos)
        return {};
    return id.substr(pos, id.find_last_not_of(' ') - pos + 1);
}
inline AxStr direction(char side) {
    if (side == THOST_FTDC_D_Buy)
        return view("BUY");
    if (side == THOST_FTDC_D_Sell)
        return view("SELL");
    return {};
}
inline const char *offset(char flag) {
    switch (flag) {
    case THOST_FTDC_OF_Open:
        return "OPEN";
    case THOST_FTDC_OF_Close:
        return "CLOSE";
    case THOST_FTDC_OF_CloseToday:
        return "CLOSETODAY";
    case THOST_FTDC_OF_CloseYesterday:
        return "CLOSEYESTERDAY";
    default:
        return "";
    }
}
inline const char *status(const CThostFtdcOrderField &r) {
    if (r.OrderSubmitStatus == THOST_FTDC_OSS_InsertRejected)
        return "REJECTED";
    switch (r.OrderStatus) {
    case THOST_FTDC_OST_AllTraded:
        return "FILLED";
    case THOST_FTDC_OST_PartTradedQueueing:
        return "PARTIALLY_FILLED";
    case THOST_FTDC_OST_PartTradedNotQueueing:
    case THOST_FTDC_OST_NoTradeNotQueueing:
    case THOST_FTDC_OST_Canceled:
        return "CANCELED";
    case THOST_FTDC_OST_NoTradeQueueing:
        return "PENDING";
    case THOST_FTDC_OST_Unknown:
    case THOST_FTDC_OST_NotTouched:
    case THOST_FTDC_OST_Touched:
        return "SUBMITTED";
    default:
        return "UNKNOWN";
    }
}
} // namespace ctp
