"""无夜盘期货的收盘价。仅向持仓估值提供参考价，绝不写入交易行情。"""

from datetime import date, datetime
from pathlib import Path
from tempfile import NamedTemporaryFile
from zoneinfo import ZoneInfo

from openctp_ctp import thosttraderapi as td

from axile.common.config import settings
from axile.executor.ctp.converters import _price, _value, quote_to_unified
from axile.executor.ctp.quote_time import _previous_open_day
from axile.executor.ctp_product_sessions import CtpProductSession, _is_night_session, get_ctp_product_sessions


def _day_sessions(instrument) -> tuple[CtpProductSession, ...]:
    if getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
        return ()
    sessions = get_ctp_product_sessions(getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", ""))
    return () if any(_is_night_session(s) for s in sessions) else sessions


def _path(exchange: str, symbol: str) -> Path:
    return settings.app_log_dir / "ctp-day-close" / f"{exchange}.{symbol}.txt"


def remember_close(instrument, quote, row) -> None:
    """只保存日盘结束后柜台明确给出的 ClosePrice。"""
    if not quote.update_time or not "15:00" <= quote.update_time[11:16] < "17:00":
        return
    sessions = _day_sessions(instrument)
    if not sessions or not quote.symbol.isalnum():
        return
    stamp = datetime.fromisoformat(quote.update_time)
    day = quote.extra["trading_day"]
    end = sessions[-1].time_end
    closing = datetime.combine(stamp.date(), end, stamp.tzinfo)
    if stamp.strftime("%Y%m%d") != day or stamp < closing:
        return
    price = _price(row, "ClosePrice")
    if not price:
        return
    path = _path(instrument.ExchangeID, quote.symbol)
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        with NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as tmp:
            tmp.write(f"ClosePrice {day} {price}")
        Path(tmp.name).replace(path)
    except OSError:
        # 缓存不可写不影响行情回调。
        return


def _settlement_price(positions, trading_day):
    """只认本交易日同一合约一致的昨结，组合拆腿不能继承组合的价格。"""
    prices = set()
    for position in positions:
        if _value(position, "combination_origin"):
            continue
        if _value(position, "TradingDay") not in ("", trading_day):
            return 0
        price = _price(position, "PreSettlementPrice")
        if price:
            prices.add(price)
    return prices.pop() if len(prices) == 1 else 0


def day_opening(instrument, trading_day):
    """无夜盘合约的日盘开市时间，包含周五晚至周一早的跨日情况。"""
    sessions = _day_sessions(instrument)
    if not sessions or not trading_day:
        return None
    try:
        day = date.fromisoformat(trading_day)
    except ValueError:
        return None
    return datetime.combine(day, sessions[0].time_begin, ZoneInfo("Asia/Shanghai"))


def previous_close(instrument, symbol, trading_day, now, is_open, row, *, positions=()):
    """仅在新交易日首个日盘开盘前，允许使用上一交易日的收盘价或持仓昨结。"""
    opening = day_opening(instrument, trading_day)
    if not symbol.isalnum() or opening is None or now >= opening:
        return None
    previous = _previous_open_day(opening.date(), is_open)
    end = _day_sessions(instrument)[-1].time_end
    if not previous or now < datetime.combine(previous, end, now.tzinfo):
        return None
    expected = previous.strftime("%Y%m%d")
    price = _close_price(instrument.ExchangeID, symbol, trading_day, expected, row)
    source = "ctp_day_close"
    fields = {"ActionDay": expected, "UpdateTime": end.isoformat()}
    if not price:
        price = _settlement_price(positions, trading_day)
        if not price:
            return None
        # 持仓字段没有行情时间，不能伪造收盘 tick 或写入收盘价缓存。
        source = "ctp_pre_settlement"
        fields = {}
    result = quote_to_unified(
        {
            "InstrumentID": symbol,
            "ExchangeID": instrument.ExchangeID,
            "TradingDay": expected,
            "LastPrice": price,
            **fields,
        }
    )
    result.extra.update(
        valuation_reference=True, valuation_source=source, valuation_expires_at=int(opening.timestamp() * 1000)
    )
    return result


def _close_price(exchange, symbol, trading_day, expected, row):
    if row is not None:
        row_day = _value(row, "TradingDay")
        if row_day == trading_day:
            return _price(row, "PreClosePrice")
        if row_day == expected:
            price = _price(row, "ClosePrice")
            if price:
                return price
    try:
        # 旧版两列缓存可能来自收盘前的 LastPrice，不能升级为正式收盘价。
        field, saved, raw = _path(exchange, symbol).read_text().split()
    except (OSError, ValueError):
        return 0
    return _price({"ClosePrice": raw}, "ClosePrice") if field == "ClosePrice" and saved == expected else 0
