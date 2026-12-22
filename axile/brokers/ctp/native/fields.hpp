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
inline double field(double v) { return v; }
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
#define TXT(name) {#name, utf8(field(r.name))}
inline Json fields(const CThostFtdcRspInfoField &r) { return {F(ErrorID), TXT(ErrorMsg)}; }
inline Json fields(const CThostFtdcRspUserLoginField &r) {
    return {F(TradingDay),   F(LoginTime), F(BrokerID),  F(UserID),
            TXT(SystemName), F(FrontID),   F(SessionID), F(MaxOrderRef)};
}
inline Json fields(const CThostFtdcSettlementInfoConfirmField &r) {
    return {F(BrokerID),     F(InvestorID), F(ConfirmDate), F(ConfirmTime),
            F(SettlementID), F(AccountID),  F(CurrencyID)};
}
inline Json fields(const CThostFtdcSettlementInfoField &r) {
    const auto data = field(r.Content);
    return {F(TradingDay), F(SettlementID), F(CurrencyID),
            F(AccountID),  F(SequenceNo),   {"Content", std::vector<uint8_t>(data.begin(), data.end())}};
}
inline Json fields(const CThostFtdcInstrumentField &r) {
    return {F(InstrumentID),        F(ExchangeID),           TXT(InstrumentName),
            F(ProductID),           F(ProductClass),         F(VolumeMultiple),
            F(PriceTick),           F(ExpireDate),           F(UnderlyingInstrID),
            F(StrikePrice),         F(OptionsType),          F(InstLifePhase),
            F(IsTrading),           F(MaxMarketOrderVolume), F(MinMarketOrderVolume),
            F(MaxLimitOrderVolume), F(MinLimitOrderVolume),  F(DeliveryYear),
            F(DeliveryMonth),       F(LongMarginRatio),      F(ShortMarginRatio),
            F(PositionType),        F(PositionDateType),     F(OpenDate)};
}
inline Json fields(const CThostFtdcTradingAccountField &r) {
    return {F(BrokerID),       F(AccountID),    F(TradingDay), F(CurrencyID),       F(Balance),    F(Available),
            F(CurrMargin),     F(FrozenMargin), F(FrozenCash), F(FrozenCommission), F(Commission), F(CloseProfit),
            F(PositionProfit), F(Deposit),      F(Withdraw),   F(PreBalance)};
}
inline Json fields(const CThostFtdcTransferSerialField &r) {
    return {F(ErrorID),   F(AvailabilityFlag), F(TradeCode),   F(CurrencyID), F(TradeDate),
            F(TradeTime), F(PlateSerial),      F(TradeAmount), F(BankID),     F(FutureSerial)};
}
inline Json fields(const CThostFtdcInvestorPositionField &r) {
    return {F(InstrumentID),       F(ExchangeID),         F(TradingDay),         F(HedgeFlag),
            F(PositionDate),       F(PosiDirection),      F(TodayPosition),      F(YdPosition),
            F(Position),           F(PositionCost),       F(OpenCost),           F(PositionProfit),
            F(CloseProfit),        F(CloseProfitByDate),  F(CloseProfitByTrade), F(UseMargin),
            F(ExchangeMargin),     F(FrozenMargin),       F(FrozenCash),         F(FrozenCommission),
            F(Commission),         F(LongFrozen),         F(ShortFrozen),        F(StrikeFrozen),
            F(StrikeFrozenAmount), F(AbandonFrozen),      F(OpenVolume),         F(CloseVolume),
            F(OpenAmount),         F(CloseAmount),        F(TasPosition),        F(TasPositionCost),
            F(SettlementPrice),    F(PreSettlementPrice), F(MarginRateByMoney),  F(MarginRateByVolume)};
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
#undef TXT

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
struct Identity {
    string id, json;
    Identity(string day, int front, int session, string ref, string sys, string exchange = "")
        : id(day + ":" + std::to_string(front) + ":" + std::to_string(session) + ":" + ref),
          json(Json{{"front_id", std::to_string(front)},
                    {"session_id", std::to_string(session)},
                    {"order_ref", ref},
                    {"order_sys_id", sys},
                    {"exchange_id", exchange}}
                   .dump()) {}
};
} // namespace ctp
