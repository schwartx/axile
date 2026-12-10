"""从已启动的 GM 数据上下文读取竞价定价资料。"""

from __future__ import annotations

import importlib
from datetime import date, datetime
from decimal import ROUND_CEILING, ROUND_FLOOR, Decimal, InvalidOperation
from typing import Any
from zoneinfo import ZoneInfo

SHANGHAI = ZoneInfo("Asia/Shanghai")


class ReferenceUnavailable(ValueError):
    """数据不足以支持本轮竞价；不使用替代价格。"""


def positive_decimal(value: object, name: str) -> Decimal:
    """拒绝缺失、布尔值、非有限值及非正数。"""
    try:
        result = Decimal(str(value))
    except (InvalidOperation, ValueError) as exc:
        raise ReferenceUnavailable(f"{name}不是有效数值") from exc
    if isinstance(value, bool) or not result.is_finite() or result <= 0:
        raise ReferenceUnavailable(f"{name}必须是有限正数")
    return result


def _day(value: object) -> date:
    if isinstance(value, datetime):
        return value.astimezone(SHANGHAI).date() if value.tzinfo else value.date()
    if isinstance(value, date):
        return value
    if isinstance(value, str):
        try:
            parsed = datetime.fromisoformat(value)
            return _day(parsed)
        except ValueError:
            pass
    raise ReferenceUnavailable("交易日期缺失或无效")


def _gm_symbol(symbol: str) -> str:
    code, separator, exchange = symbol.partition(".")
    exchanges = {"SH": "SHSE", "SZ": "SZSE"}
    if not separator or exchange not in exchanges or len(code) != 6 or not code.isdigit():
        raise ReferenceUnavailable("仅支持统一格式的沪深股票或基金代码，例如 600000.SH")
    return f"{exchanges[exchange]}.{code}"


def _row(rows: object, symbol: str, day: date, date_field: str) -> dict[str, Any]:
    if not isinstance(rows, list):
        raise ReferenceUnavailable("GM 未返回完整的行情记录列表")
    matches = [dict(row) for row in rows if row.get("symbol") == symbol and _day(row.get(date_field)) == day]
    if len(matches) != 1:
        raise ReferenceUnavailable(f"{day.isoformat()} 行情缺失或重复")
    return matches[0]


def _round_limit(price: Decimal, tick: Decimal, *, buy: bool) -> Decimal:
    rounding = ROUND_FLOOR if buy else ROUND_CEILING
    return (price / tick).to_integral_value(rounding=rounding) * tick


def load_percent_limit(
    symbol: str, trading_day: date, offset_pct: float, *, buy: bool, api: Any = None
) -> tuple[Decimal, dict[str, object]]:
    """用 GM 当日昨收基准计算限价，并按报价单位和涨跌停价收紧。"""
    gm_symbol = _gm_symbol(symbol)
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
        raise ReferenceUnavailable(f"GM 当日证券资料查询失败（{type(exc).__name__}）") from exc
    today = _row(rows, gm_symbol, trading_day, "trade_date")
    if today.get("sec_type") not in (1, 2):
        raise ReferenceUnavailable("竞价仅支持沪深股票和基金")
    if today.get("is_suspended") not in (False, 0):
        raise ReferenceUnavailable("当日停牌或停牌状态未知")
    previous_close = positive_decimal(today.get("pre_close"), "当日昨收基准")
    tick = positive_decimal(today.get("price_tick"), "当日最小报价单位")
    lower = positive_decimal(today.get("lower_limit"), "跌停价")
    upper = positive_decimal(today.get("upper_limit"), "涨停价")
    if lower >= upper:
        raise ReferenceUnavailable("当日价格边界无效")
    offset = Decimal(str(offset_pct)) / 100
    multiplier = 1 + offset if buy else 1 - offset
    price = _round_limit(previous_close * multiplier, tick, buy=buy)
    return min(upper, max(lower, price)), {"previous_close": str(previous_close), "offset_pct": offset_pct}
