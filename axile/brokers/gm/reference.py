"""掘金交易日证券资料。"""

import importlib
from datetime import date, datetime
from typing import Any

from axile.algorithms.utils.clock import SCHEDULER_TIMEZONE
from axile.shared._native._core import to_gm


def _day(value: object) -> date:
    if isinstance(value, datetime):
        return value.astimezone(SCHEDULER_TIMEZONE).date() if value.tzinfo else value.date()
    if isinstance(value, date):
        return value
    if isinstance(value, str):
        try:
            parsed = datetime.fromisoformat(value)
            return _day(parsed)
        except ValueError:
            pass
    raise ValueError("交易日期缺失或无效")


def daily_instrument(symbol: str, trading_day: date, api: Any = None) -> dict:
    """只返回代码及交易日均匹配的唯一一条资料。"""
    gm_symbol = to_gm(symbol)
    day = trading_day.isoformat()
    try:
        api = importlib.import_module("gm.api") if api is None else api
        rows = api.get_history_instruments(
            symbols=gm_symbol,
            start_date=day,
            end_date=day,
            fields="symbol,trade_date,pre_close,upper_limit,lower_limit,is_suspended,price_tick,sec_type",
            df=False,
        )
    except Exception as exc:
        raise ValueError(f"GM 当日证券资料查询失败（{type(exc).__name__}）") from exc
    if not isinstance(rows, list):
        raise ValueError("GM 未返回完整的行情记录列表")
    matches = [row for row in rows if row.get("symbol") == gm_symbol and _day(row.get("trade_date")) == trading_day]
    if len(matches) != 1:
        raise ValueError(f"{day} 行情缺失或重复")
    return dict(matches[0], symbol=symbol)
