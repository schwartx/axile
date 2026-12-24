"""无夜盘期货的收盘价。仅向持仓估值提供参考价，绝不写入交易行情。"""

from datetime import date, datetime, timedelta
from pathlib import Path
from tempfile import NamedTemporaryFile

from openctp_ctp import thosttraderapi as td

from axile.common.config import settings
from axile.executor.ctp.converters import _price, _value, quote_to_unified
from axile.executor.ctp.quote_time import _previous_open_day
from axile.executor.ctp_product_sessions import _is_night_session, get_ctp_product_sessions


def _day_sessions(instrument):
    if getattr(instrument, "ProductClass", None) != td.THOST_FTDC_PC_Futures:
        return ()
    sessions = get_ctp_product_sessions(getattr(instrument, "ExchangeID", ""), getattr(instrument, "ProductID", ""))
    return () if any(_is_night_session(s) for s in sessions) else sessions


def _path(exchange: str, symbol: str) -> Path:
    return settings.app_log_dir / "ctp-day-close" / f"{exchange}.{symbol}.txt"


def remember_close(instrument, quote, row) -> None:
    """只保存收盘时刻的成交价或收盘后柜台明确给出的收盘价。"""
    if not quote.update_time or not "14:59" <= quote.update_time[11:16] < "17:00":
        return
    sessions = _day_sessions(instrument)
    if not sessions or not quote.symbol.isalnum():
        return
    stamp = datetime.fromisoformat(quote.update_time)
    day = quote.extra["trading_day"]
    end = sessions[-1].time_end
    closing = datetime.combine(stamp.date(), end, stamp.tzinfo)
    if stamp.strftime("%Y%m%d") != day or stamp < closing - timedelta(seconds=1):
        return
    price = _price(row, "ClosePrice")
    if not price and stamp < closing + timedelta(seconds=1):
        price = quote.last_price
    if not price:
        return
    path = _path(instrument.ExchangeID, quote.symbol)
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        with NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as tmp:
            tmp.write(f"{day} {price}")
        Path(tmp.name).replace(path)
    except OSError:
        # 缓存不可写不影响行情回调。
        return


def previous_close(instrument, symbol, trading_day, now, is_open, row):
    """仅在新交易日首个日盘开盘前，允许使用上一个交易日的收盘价。"""
    sessions = _day_sessions(instrument)
    if not sessions or not symbol.isalnum() or not trading_day:
        return None
    try:
        day = date.fromisoformat(trading_day)
    except ValueError:
        return None
    opening = datetime.combine(day, sessions[0].time_begin, now.tzinfo)
    if now >= opening:
        return None
    previous = _previous_open_day(day, is_open)
    end = sessions[-1].time_end
    if not previous or now < datetime.combine(previous, end, now.tzinfo):
        return None
    expected = previous.strftime("%Y%m%d")
    price = 0
    if row is not None:
        row_day = _value(row, "TradingDay")
        if row_day == trading_day:
            price = _price(row, "PreClosePrice")
        elif row_day == expected:
            price = _price(row, "ClosePrice")
    if not price:
        try:
            saved, raw = _path(instrument.ExchangeID, symbol).read_text().split()
        except (OSError, ValueError):
            return None
        if saved != expected:
            return None
        price = _price({"LastPrice": raw}, "LastPrice")
    if not price:
        return None
    result = quote_to_unified(
        {
            "InstrumentID": symbol,
            "ExchangeID": instrument.ExchangeID,
            "TradingDay": expected,
            "ActionDay": expected,
            "UpdateTime": end.isoformat(),
            "LastPrice": price,
        }
    )
    result.extra.update(
        valuation_reference=True, valuation_source="ctp_day_close", valuation_expires_at=int(opening.timestamp() * 1000)
    )
    return result
